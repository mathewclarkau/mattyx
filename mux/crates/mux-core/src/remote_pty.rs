//! A PTY backed by `mtyxd-remote` (vendored at `daemon/remote/`) running on
//! a remote host over SSH, instead of a local child process.
//!
//! The trick: `portable_pty::{MasterPty, SlavePty, Child, ChildKiller}` have
//! no method that fundamentally requires a real local file descriptor (the
//! Unix-only fd/tty-name/process-group accessors are all `Option` and fine
//! to return `None` from). Implementing them here means [`Surface::spawn`]
//! and its reader thread, `write_bytes`, `resize`, and the OSC-notification
//! watcher all work completely unchanged for a remote surface — they just
//! see a `Box<dyn MasterPty>`/`Box<dyn SlavePty>` and don't know or care
//! that bytes are actually flowing over `mtyxd-remote`'s NDJSON RPC
//! protocol through an SSH-exec'd child process instead of a kernel pty.
//!
//! Protocol (from `daemon/remote/cmd/mtyxd-remote/{main,ws_pty}.go`):
//! newline-delimited JSON, `{"id":...,"method":...,"params":{...}}` /
//! `{"id":...,"ok":bool,"result"|"error":...}`, plus pushed
//! `{"event":...}` lines with no `id`. Only the `pty.*` methods matter
//! here (`session.*` is separate multi-attachment resize bookkeeping we
//! don't need for one attachment per surface): `pty.attach` (creates or
//! reattaches to `session_id`, returns an `attachment_id`/
//! `attachment_token`), `pty.write`, `pty.resize`, `pty.detach` (drops the
//! attachment, leaves the remote shell running — this is what
//! [`ChildKiller::kill`] sends, since the entire point of a remote surface
//! is that closing it locally doesn't kill the remote session), and
//! `pty.close` (actually kills it — not currently exposed by any verb; a
//! stale remote session needs manual cleanup, e.g. deleting
//! `~/.cache/mattyx/mtyxd-remote` and `~/.mattyx/daemon/` on the remote).
//!
//! `mtyxd-remote serve --stdio --persistent --slot <slot>` is what makes
//! the remote shell outlive both an SSH disconnect and this local process
//! restarting: it spawns (or reconnects to) a detached background daemon
//! under `~/.mattyx/daemon/dev/<slot>/` on the remote and becomes a thin
//! byte-proxy to it, so a fresh `ssh` invocation reattaching to the same
//! `session_id` later replays scrollback and continues the same shell.
//!
//! ## PTY input delivery (issue #216)
//!
//! Accepted input belongs to the persistent remote session, not to one
//! attachment: bytes the daemon's `pty.write` accepted are written even if
//! the attachment was superseded or detached in the meantime, and a full
//! daemon input queue is backpressure rather than a failed write. This
//! client side keeps that promise: writes are split into bounded pieces, a
//! full queue is waited out (bounded, so a wedged remote PTY cannot stall a
//! daemon-attached connection) and retried in order, and — when the daemon
//! advertises `pty.input.seq_ack` — each write carries a sequence number,
//! `pty.input_ack` is tracked cumulatively, and a reported sequence gap is
//! resynchronised to the daemon's sequence. Every full-queue wait is bounded by
//! a poll step, even in seq-ack mode: an ack only covers this attachment's own
//! queued writes, so a queue filled by another attachment has to be re-checked.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use portable_pty::{
    Child, ChildKiller, CommandBuilder, ExitStatus, MasterPty, PtyPair, PtySize, SlavePty,
};
use serde_json::{json, Value};

use crate::persist::shell_quote;

/// Everything needed to open (or reattach to) one remote pty session.
#[derive(Debug, Clone)]
pub struct RemoteSpec {
    /// SSH destination, e.g. `"host"` or `"user@host"` — passed to `ssh`
    /// verbatim, so `~/.ssh/config` aliases and options work.
    pub host: String,
    /// `mtyxd-remote`'s persistent-daemon slot name. Sessions under
    /// different slots are independent; reuse one slot per host to let
    /// its daemon multiplex several `session_id`s.
    pub slot: String,
    /// Which remote pty session to create-or-reattach. Callers that want
    /// reconnect-after-restart must persist this and pass it back
    /// unchanged (see `persist.rs`'s `TabSnapshot`).
    pub session_id: String,
    /// Local path to a `mtyxd-remote` binary built for the *remote*
    /// host's OS/arch. Uploaded (once, hash-checked) to
    /// `~/.cache/mattyx/mtyxd-remote` on the remote if missing or
    /// stale. Building this is deliberately not this module's job — it
    /// needs a Go toolchain and knowledge of where the vendored source
    /// lives, both of which belong to the frontend, not this library.
    pub local_binary_path: std::path::PathBuf,
}

pub fn generate_session_id() -> String {
    format!("mtyx-{}", random_token())
}

fn random_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}-{:x}-{:x}", std::process::id(), nanos, n)
}

/// Reject empty or leading-dash host strings that OpenSSH `ssh`/`scp` would
/// parse as command-line flags (option injection).
pub fn validate_remote_host(host: &str) -> anyhow::Result<()> {
    if host.is_empty() || host.starts_with('-') {
        anyhow::bail!("invalid remote host {host:?}: must not be empty or start with '-'");
    }
    Ok(())
}

/// Opens a `PtyPair` backed by a remote `mtyxd-remote` session. Uploads
/// the daemon binary first if the remote copy is missing or doesn't match
/// `spec.local_binary_path`'s hash.
pub fn open_remote_pty(spec: &RemoteSpec, size: PtySize) -> anyhow::Result<PtyPair> {
    validate_remote_host(&spec.host)?;
    let remote_bin = ensure_uploaded(&spec.host, &spec.local_binary_path)?;
    let conn = RemoteConn::spawn(&spec.host, &remote_bin, &spec.slot)?;
    Ok(remote_pty_pair(conn, &spec.session_id, size))
}

/// Builds the local `PtyPair` halves around an already-open RPC connection.
/// Split out of [`open_remote_pty`] so tests can plug in an in-process fake
/// daemon instead of SSH.
fn remote_pty_pair(conn: Arc<RemoteConn>, session_id: &str, size: PtySize) -> PtyPair {
    let shared = Arc::new(RemoteShared {
        conn,
        session_id: session_id.to_string(),
        attachment_id: Mutex::new(None),
        attachment_token: Mutex::new(None),
        size: Mutex::new(size),
        reader_rx: Mutex::new(None),
        last_accepted_seq: AtomicU64::new(0),
    });
    PtyPair {
        slave: Box::new(RemoteSlavePty(shared.clone())),
        master: Box::new(RemoteMasterPty(shared)),
    }
}

/// Relative to `$HOME` — SSH's non-interactive exec, scp, and sftp all
/// resolve relative remote paths against the login directory by default,
/// so this needs no `~` at all. That matters: `~` only expands when
/// unquoted, and every use of this path in an exec'd command string goes
/// through [`shell_quote`] for safety against paths/slots with spaces or
/// quotes, which would otherwise silently defeat tilde expansion.
const REMOTE_BIN_PATH: &str = ".cache/mattyx/mtyxd-remote";

/// Uploads `local_binary_path` to `$HOME/.cache/mattyx/mtyxd-remote` on
/// `host` unless a copy with the same SHA-256 is already there. Returns
/// the remote path (relative to `$HOME`).
fn ensure_uploaded(host: &str, local_binary_path: &std::path::Path) -> anyhow::Result<String> {
    validate_remote_host(host)?;
    let local_hash = sha256_file(local_binary_path)?;
    let quoted_bin = shell_quote(REMOTE_BIN_PATH);
    let remote_hash = ssh_output(
        host,
        &format!(
            "(sha256sum {quoted_bin} || shasum -a 256 {quoted_bin}) 2>/dev/null | cut -d' ' -f1"
        ),
    )
    .unwrap_or_default()
    .trim()
    .to_string();
    if remote_hash != local_hash {
        let remote_dir = std::path::Path::new(REMOTE_BIN_PATH).parent().unwrap().to_str().unwrap();
        run_checked(
            Command::new("ssh")
                .arg("--")
                .arg(host)
                .arg(format!("mkdir -p {}", shell_quote(remote_dir))),
            "mkdir remote cache dir",
        )?;
        run_checked(
            Command::new("scp")
                .arg("--")
                .arg(local_binary_path)
                .arg(format!("{host}:{REMOTE_BIN_PATH}")),
            "upload mtyxd-remote",
        )?;
        run_checked(
            Command::new("ssh")
                .arg("--")
                .arg(host)
                .arg(format!("chmod +x {}", shell_quote(REMOTE_BIN_PATH))),
            "chmod remote mtyxd-remote",
        )?;
    }
    Ok(REMOTE_BIN_PATH.to_string())
}

fn run_checked(cmd: &mut Command, what: &str) -> anyhow::Result<()> {
    let status = cmd.status()?;
    if !status.success() {
        anyhow::bail!("{what} failed: {status}");
    }
    Ok(())
}

fn ssh_output(host: &str, remote_command: &str) -> anyhow::Result<String> {
    let output = Command::new("ssh").arg("--").arg(host).arg(remote_command).output()?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn sha256_file(path: &std::path::Path) -> anyhow::Result<String> {
    let bytes = std::fs::read(path)?;
    Ok(crate::platform::sha256_hex(&bytes))
}

// ---------- RPC connection ----------

/// Bound on how long one input piece may wait for a full daemon input queue
/// to drain. Deliberately under the control-socket client's 10 s request
/// timeout so a wedged remote PTY cannot stall a daemon-attached session's
/// connection.
const REMOTE_INPUT_BACKPRESSURE_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound on one wait while a full input queue drains. Seq-ack mode can
/// wake earlier on `pty.input_ack`, but that only covers this attachment's own
/// queued writes — a queue filled by another attachment drains without an ack,
/// so this poll bounds every wait.
const REMOTE_INPUT_DRAIN_POLL: Duration = Duration::from_millis(25);
/// Upper bound on one `pty.write` payload. The daemon caps a whole NDJSON
/// frame at 4 MiB, so a large paste has to arrive as several small, ordered
/// writes instead of one frame it would reject.
const MAX_REMOTE_WRITE_BYTES: usize = 256 * 1024;
const PTY_INPUT_SEQ_ACK_CAPABILITY: &str = "pty.input.seq_ack";
const PTY_INPUT_QUEUE_FULL_CODE: &str = "pty_input_queue_full";
const PTY_INPUT_SEQ_GAP_CODE: &str = "pty_input_seq_gap";

/// A daemon-reported RPC error, kept structured so the writer can branch on
/// the wire `code`. `Display` is still the daemon's message, unchanged. Private
/// to this module: callers only ever see `anyhow::Error` / `io::Error`.
#[derive(Debug, Clone)]
struct RemoteRpcError {
    code: String,
    message: String,
}

impl std::fmt::Display for RemoteRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RemoteRpcError {}

type PendingResult = Result<Value, RemoteRpcError>;

struct RemoteConn {
    child: Mutex<Option<std::process::Child>>,
    stdin: Mutex<Box<dyn Write + Send>>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<String, mpsc::Sender<PendingResult>>>,
    data_tx: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    exited: Arc<AtomicBool>,
    /// Set once, from the `hello` capabilities, before `start` returns.
    input_seq_ack: AtomicBool,
    /// Highest cumulative `pty.input_ack` seq seen; waits use `input_ack_cv`.
    input_ack: Mutex<u64>,
    input_ack_cv: Condvar,
}

impl RemoteConn {
    fn spawn(host: &str, remote_bin: &str, slot: &str) -> anyhow::Result<Arc<Self>> {
        validate_remote_host(host)?;
        let mut cmd = Command::new("ssh");
        cmd.args(["-o", "BatchMode=yes", "--"])
            .arg(host)
            .arg(format!(
                "{} serve --stdio --persistent --slot {}",
                shell_quote(remote_bin),
                shell_quote(slot)
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        Self::launch(cmd)
    }

    fn launch(mut cmd: Command) -> anyhow::Result<Arc<Self>> {
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        Self::start(Box::new(stdout), Box::new(stdin), Some(child))
    }

    #[cfg(test)]
    fn from_io(
        read_half: Box<dyn Read + Send>,
        write_half: Box<dyn Write + Send>,
    ) -> anyhow::Result<Arc<Self>> {
        Self::start(read_half, write_half, None)
    }

    fn start(
        read_half: Box<dyn Read + Send>,
        write_half: Box<dyn Write + Send>,
        child: Option<std::process::Child>,
    ) -> anyhow::Result<Arc<Self>> {
        let conn = Arc::new(RemoteConn {
            child: Mutex::new(child),
            stdin: Mutex::new(write_half),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            data_tx: Mutex::new(None),
            exited: Arc::new(AtomicBool::new(false)),
            input_seq_ack: AtomicBool::new(false),
            input_ack: Mutex::new(0),
            input_ack_cv: Condvar::new(),
        });

        let reader_conn = conn.clone();
        std::thread::Builder::new().name("remote-pty-rpc-reader".into()).spawn(move || {
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
                    reader_conn.handle_line(value);
                }
            }
            reader_conn.mark_exited();
        })?;

        // One best-effort capability probe per connection: an older daemon
        // answers with an error and simply stays in legacy (unsequenced) mode.
        let mut input_seq_ack = false;
        if let Ok(result) = conn.request("hello", json!({})) {
            if let Some(capabilities) = result.get("capabilities").and_then(Value::as_array) {
                input_seq_ack = capabilities
                    .iter()
                    .any(|capability| capability.as_str() == Some(PTY_INPUT_SEQ_ACK_CAPABILITY));
            }
        }
        conn.input_seq_ack.store(input_seq_ack, Ordering::Release);

        Ok(conn)
    }

    fn input_seq_ack_enabled(&self) -> bool {
        self.input_seq_ack.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn acked_input_seq(&self) -> u64 {
        *self.input_ack.lock().unwrap()
    }

    fn mark_exited(&self) {
        self.exited.store(true, Ordering::Release);
        if let Some(tx) = self.data_tx.lock().unwrap().take() {
            drop(tx);
        }
        for (_, tx) in self.pending.lock().unwrap().drain() {
            let _ = tx.send(Err(RemoteRpcError {
                code: "connection_closed".to_string(),
                message: "remote connection closed".to_string(),
            }));
        }
    }

    fn handle_line(&self, value: Value) {
        if let Some(id) = value.get("id").and_then(Value::as_str) {
            if let Some(tx) = self.pending.lock().unwrap().remove(id) {
                let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let sent = if ok {
                    tx.send(Ok(value.get("result").cloned().unwrap_or_else(|| json!({}))))
                } else {
                    let error = value.get("error");
                    let code = error
                        .and_then(|e| e.get("code"))
                        .and_then(Value::as_str)
                        .unwrap_or("remote_error")
                        .to_string();
                    let message = error
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("remote error")
                        .to_string();
                    tx.send(Err(RemoteRpcError { code, message }))
                };
                let _ = sent;
            }
            return;
        }
        match value.get("event").and_then(Value::as_str) {
            Some("pty.data") => {
                if let Some(bytes) = value
                    .get("data_base64")
                    .and_then(Value::as_str)
                    .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
                {
                    if let Some(tx) = self.data_tx.lock().unwrap().as_ref() {
                        let _ = tx.send(bytes);
                    }
                }
            }
            // Coalesced cumulative delivery watermark: the highest seq the
            // daemon has actually written to the remote PTY. Wakes a writer
            // that is waiting out a full input queue.
            Some("pty.input_ack") => {
                let seq = value.get("seq").and_then(Value::as_u64).unwrap_or(0);
                if seq > 0 {
                    let mut acked = self.input_ack.lock().unwrap();
                    if seq > *acked {
                        *acked = seq;
                    }
                    drop(acked);
                    self.input_ack_cv.notify_all();
                }
            }
            // Scoped to one attachment (detach or the remote command
            // genuinely exiting look identical on the wire) - either way
            // this attachment's stream is over, so close its data channel
            // to signal EOF to whoever is reading it.
            Some("pty.exit") => {
                if let Some(tx) = self.data_tx.lock().unwrap().take() {
                    drop(tx);
                }
            }
            _ => {}
        }
    }

    fn request(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        if self.exited.load(Ordering::Acquire) {
            anyhow::bail!("remote connection already closed");
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        let line = serde_json::to_string(&json!({"id": id, "method": method, "params": params}))?;
        {
            let mut stdin = self.stdin.lock().unwrap();
            stdin.write_all(line.as_bytes())?;
            stdin.write_all(b"\n")?;
            stdin.flush()?;
        }
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(Ok(result)) => Ok(result),
            // Keep the daemon's structured error (Display text unchanged) so
            // the writer can branch on `code`.
            Ok(Err(error)) => Err(anyhow::Error::new(error)),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                anyhow::bail!("remote request {method} timed out")
            }
        }
    }
}

impl Drop for RemoteConn {
    fn drop(&mut self) {
        if let Some(child) = self.child.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
    }
}

// ---------- portable_pty trait impls ----------

struct RemoteShared {
    conn: Arc<RemoteConn>,
    session_id: String,
    attachment_id: Mutex<Option<String>>,
    attachment_token: Mutex<Option<String>>,
    size: Mutex<PtySize>,
    reader_rx: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    /// Highest input seq the daemon accepted for the current attachment. The
    /// next piece is always `+1`; reset to 0 when a fresh attach succeeds.
    last_accepted_seq: AtomicU64,
}

impl RemoteShared {
    fn attachment(&self) -> (String, String) {
        (
            self.attachment_id.lock().unwrap().clone().unwrap_or_default(),
            self.attachment_token.lock().unwrap().clone().unwrap_or_default(),
        )
    }
}

pub struct RemoteMasterPty(Arc<RemoteShared>);

impl MasterPty for RemoteMasterPty {
    fn resize(&self, size: PtySize) -> anyhow::Result<()> {
        *self.0.size.lock().unwrap() = size;
        let (attachment_id, attachment_token) = self.0.attachment();
        // Best-effort: a resize that arrives before attach or after the
        // remote session ended shouldn't be a hard error for the caller.
        let _ = self.0.conn.request(
            "pty.resize",
            json!({
                "session_id": self.0.session_id,
                "attachment_id": attachment_id,
                "client_attachment_token": attachment_token,
                "cols": size.cols,
                "rows": size.rows,
            }),
        );
        Ok(())
    }

    fn get_size(&self) -> anyhow::Result<PtySize> {
        Ok(*self.0.size.lock().unwrap())
    }

    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn Read + Send>> {
        let rx = self.0.reader_rx.lock().unwrap().take().ok_or_else(|| {
            anyhow::anyhow!("remote pty reader already taken or not yet attached")
        })?;
        Ok(Box::new(RemotePtyReader { rx, buf: Vec::new(), pos: 0 }))
    }

    fn take_writer(&self) -> anyhow::Result<Box<dyn Write + Send>> {
        Ok(Box::new(RemotePtyWriter { shared: self.0.clone() }))
    }

    #[cfg(unix)]
    fn process_group_leader(&self) -> Option<libc::pid_t> {
        None
    }

    #[cfg(unix)]
    fn as_raw_fd(&self) -> Option<std::os::unix::io::RawFd> {
        None
    }

    #[cfg(unix)]
    fn tty_name(&self) -> Option<std::path::PathBuf> {
        None
    }
}

pub struct RemoteSlavePty(Arc<RemoteShared>);

impl SlavePty for RemoteSlavePty {
    fn spawn_command(&self, cmd: CommandBuilder) -> anyhow::Result<Box<dyn Child + Send + Sync>> {
        let command = remote_command_line(&cmd);
        let (cols, rows) = {
            let size = *self.0.size.lock().unwrap();
            (size.cols, size.rows)
        };
        let attachment_token = format!("tok-{}", random_token());
        let mut params = json!({
            "session_id": self.0.session_id,
            "client_attachment_token": attachment_token,
            "cols": cols,
            "rows": rows,
        });
        if self.0.conn.input_seq_ack_enabled() {
            params["input_seq_ack"] = json!(true);
        }
        if let Some(command) = command {
            params["command"] = json!(command);
        }
        let result = self.0.conn.request("pty.attach", params)?;
        let attachment_id =
            result.get("attachment_id").and_then(Value::as_str).unwrap_or_default().to_string();

        let (tx, rx) = mpsc::channel();
        *self.0.conn.data_tx.lock().unwrap() = Some(tx);
        self.0.last_accepted_seq.store(0, Ordering::Release);
        *self.0.attachment_id.lock().unwrap() = Some(attachment_id);
        *self.0.attachment_token.lock().unwrap() = Some(attachment_token);
        *self.0.reader_rx.lock().unwrap() = Some(rx);

        Ok(Box::new(RemoteChild { shared: self.0.clone() }))
    }
}

/// `mtyxd-remote`'s `pty.attach.command` replaces the whole shell
/// invocation (`/bin/sh -c <command>`) and, unlike a local
/// `CommandBuilder`, has no separate cwd concept — so a requested cwd is
/// folded into the command as a leading `cd`.
fn remote_command_line(cmd: &CommandBuilder) -> Option<String> {
    let cwd = cmd.get_cwd().map(|c| c.to_string_lossy().into_owned());
    let cd_prefix = cwd.map(|c| format!("cd {} 2>/dev/null; ", shell_quote(&c)));

    if cmd.is_default_prog() {
        return cd_prefix.map(|prefix| format!("{prefix}exec \"$SHELL\" -l"));
    }
    let argv: Vec<String> =
        cmd.get_argv().iter().map(|a| a.to_string_lossy().into_owned()).collect();
    if argv.is_empty() {
        return cd_prefix.map(|prefix| format!("{prefix}exec \"$SHELL\" -l"));
    }
    let joined = argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ");
    Some(format!("{}exec {joined}", cd_prefix.unwrap_or_default()))
}

pub struct RemoteChild {
    shared: Arc<RemoteShared>,
}

impl std::fmt::Debug for RemoteChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteChild").field("session_id", &self.shared.session_id).finish()
    }
}

impl Child for RemoteChild {
    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        if self.shared.conn.exited.load(Ordering::Acquire) {
            Ok(Some(ExitStatus::with_exit_code(0)))
        } else {
            Ok(None)
        }
    }

    fn wait(&mut self) -> std::io::Result<ExitStatus> {
        while !self.shared.conn.exited.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(ExitStatus::with_exit_code(0))
    }

    fn process_id(&self) -> Option<u32> {
        None
    }

    // portable-pty's Child trait requires this on Windows; a remote
    // surface owns no local process handle.
    #[cfg(windows)]
    fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
        None
    }
}

impl ChildKiller for RemoteChild {
    fn kill(&mut self) -> std::io::Result<()> {
        // Detach, not close: the whole point of a remote surface is that
        // the shell survives closing the local tab. A genuinely stale
        // remote session needs manual cleanup on the remote host today
        // (no `pty.close` verb is wired up - see the module doc).
        let (attachment_id, attachment_token) = self.shared.attachment();
        let _ = self.shared.conn.request(
            "pty.detach",
            json!({
                "session_id": self.shared.session_id,
                "attachment_id": attachment_id,
                "client_attachment_token": attachment_token,
            }),
        );
        Ok(())
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(RemoteChild { shared: self.shared.clone() })
    }
}

struct RemotePtyReader {
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for RemotePtyReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(bytes) => {
                    self.buf = bytes;
                    self.pos = 0;
                }
                // Attachment ended (detach, remote exit, or connection
                // drop) - report EOF, exactly like a local pty closing.
                Err(_) => return Ok(0),
            }
        }
        let n = (self.buf.len() - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

struct RemotePtyWriter {
    shared: Arc<RemoteShared>,
}

impl RemotePtyWriter {
    /// Sends one bounded piece. A full daemon input queue is backpressure, not
    /// loss: wait for the daemon to drain and retry the SAME seq, in order, until
    /// [`REMOTE_INPUT_BACKPRESSURE_TIMEOUT`] elapses. Seq-ack mode wakes early on
    /// `pty.input_ack`, but each wait is still bounded by a poll step because an
    /// ack only covers this attachment's own queued writes.
    fn write_piece(&mut self, piece: &[u8]) -> std::io::Result<()> {
        let conn = &self.shared.conn;
        let deadline = Instant::now() + REMOTE_INPUT_BACKPRESSURE_TIMEOUT;
        let (attachment_id, attachment_token) = self.shared.attachment();
        let data_base64 = base64::engine::general_purpose::STANDARD.encode(piece);
        let mut gap_retried = false;
        loop {
            let acked_before = *conn.input_ack.lock().unwrap();
            let seq = if conn.input_seq_ack_enabled() {
                Some(self.shared.last_accepted_seq.load(Ordering::Acquire) + 1)
            } else {
                None
            };
            let mut params = json!({
                "session_id": self.shared.session_id,
                "attachment_id": attachment_id,
                "client_attachment_token": attachment_token,
                "data_base64": data_base64,
            });
            if let Some(seq) = seq {
                params["seq"] = json!(seq);
            }
            match conn.request("pty.write", params) {
                Ok(_) => {
                    if let Some(seq) = seq {
                        self.shared.last_accepted_seq.store(seq, Ordering::Release);
                    }
                    return Ok(());
                }
                Err(err) => {
                    let rpc_error = err.downcast_ref::<RemoteRpcError>();
                    let code = rpc_error.map(|e| e.code.as_str()).unwrap_or_default();
                    if code == PTY_INPUT_QUEUE_FULL_CODE {
                        let now = Instant::now();
                        if now >= deadline {
                            return Err(std::io::Error::other(format!(
                                "remote PTY input queue did not drain within {}s; \
                                 bytes were not sent",
                                REMOTE_INPUT_BACKPRESSURE_TIMEOUT.as_secs()
                            )));
                        }
                        if seq.is_some() {
                            let acked = conn.input_ack.lock().unwrap();
                            if *acked == acked_before {
                                // An ack only covers this attachment's own queued
                                // writes: a queue filled by another attachment drains
                                // without one, so never wait longer than a poll step
                                // before re-checking.
                                let remaining = deadline.saturating_duration_since(now);
                                let wait = remaining.min(REMOTE_INPUT_DRAIN_POLL);
                                let _ = conn.input_ack_cv.wait_timeout(acked, wait).unwrap();
                            }
                        } else {
                            std::thread::sleep(REMOTE_INPUT_DRAIN_POLL);
                        }
                        continue;
                    }
                    if code == PTY_INPUT_SEQ_GAP_CODE {
                        if gap_retried {
                            return Err(std::io::Error::other(err.to_string()));
                        }
                        gap_retried = true;
                        // A request we timed out on may have been accepted
                        // late: resync to the daemon's sequence and retry once.
                        if let Some(want) = rpc_error
                            .and_then(|e| parse_seq_gap_want(&e.message))
                        {
                            self.shared
                                .last_accepted_seq
                                .store(want.saturating_sub(1), Ordering::Release);
                        }
                        continue;
                    }
                    return Err(std::io::Error::other(err.to_string()));
                }
            }
        }
    }
}

/// Parses the `want` out of the daemon's
/// `"PTY input sequence gap: got %d, want %d"` message.
fn parse_seq_gap_want(message: &str) -> Option<u64> {
    let start = message.rfind("want ")? + "want ".len();
    let digits: String =
        message[start..].chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

impl Write for RemotePtyWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        for piece in buf.chunks(MAX_REMOTE_WRITE_BYTES) {
            self.write_piece(piece)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builder(argv: &[&str]) -> CommandBuilder {
        if argv.is_empty() {
            CommandBuilder::new_default_prog()
        } else {
            let mut b = CommandBuilder::new(argv[0]);
            b.args(&argv[1..]);
            b
        }
    }

    #[test]
    fn default_shell_with_no_cwd_has_no_command_override() {
        let cmd = builder(&[]);
        assert_eq!(remote_command_line(&cmd), None);
    }

    #[test]
    fn default_shell_with_cwd_cds_then_execs_login_shell() {
        let mut cmd = builder(&[]);
        cmd.cwd("/tmp/my project");
        assert_eq!(
            remote_command_line(&cmd),
            Some("cd '/tmp/my project' 2>/dev/null; exec \"$SHELL\" -l".to_string())
        );
    }

    #[test]
    fn custom_command_is_shell_quoted_and_execed() {
        let cmd = builder(&["claude", "--resume", "abc"]);
        assert_eq!(remote_command_line(&cmd), Some("exec 'claude' '--resume' 'abc'".to_string()));
    }

    #[test]
    fn custom_command_with_cwd_and_special_chars() {
        let mut cmd = builder(&["echo", "it's fine"]);
        cmd.cwd("/tmp/a b");
        assert_eq!(
            remote_command_line(&cmd),
            Some("cd '/tmp/a b' 2>/dev/null; exec 'echo' 'it'\\''s fine'".to_string())
        );
    }

    #[test]
    fn validate_remote_host_rejects_empty_and_leading_dash() {
        assert!(validate_remote_host("").is_err());
        assert!(validate_remote_host("-oProxyCommand=evil").is_err());
        assert!(validate_remote_host("--help").is_err());
        assert!(validate_remote_host("user@host").is_ok());
        assert!(validate_remote_host("dev-box.internal").is_ok());
    }

    #[test]
    fn sha256_file_computes_hex_digest() {
        let dir = std::env::temp_dir()
            .join(format!("mtyx-remote-pty-sha256-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.bin");
        std::fs::write(&file, b"abc").unwrap();
        let digest = sha256_file(&file).unwrap();
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, unix))]
mod fake_daemon {
    use super::*;
    use std::io::BufRead;
    use std::os::unix::net::UnixStream;
    use std::time::Instant;

    // Wire literals the real daemon uses; kept local so this test module can
    // be compiled against a client that has none of the issue #216 plumbing.
    const SEQ_ACK_CAPABILITY: &str = "pty.input.seq_ack";
    const QUEUE_FULL_CODE: &str = "pty_input_queue_full";
    const SEQ_GAP_CODE: &str = "pty_input_seq_gap";
    const MAX_WRITE_BYTES: usize = 256 * 1024;

    /// One `pty.write` the fake daemon accepted but has not "written" yet.
    #[derive(Debug, Clone)]
    struct WireWrite {
        seq: Option<u64>,
        data: Vec<u8>,
    }

    struct DaemonState {
        capabilities: Vec<String>,
        queue_cap: usize,
        seq_ack_capable: bool,
        queue: Vec<WireWrite>,
        delivered: Vec<WireWrite>,
        attach_params: Vec<Value>,
        writes: Vec<(Option<u64>, usize)>,
        rejections: usize,
        next_write_error: Option<(String, String)>,
        attachment_token: String,
        session_id: String,
    }

    /// An in-process stand-in for `mtyxd-remote serve --stdio` speaking the
    /// real NDJSON protocol, so the client can be tested without SSH, a PTY,
    /// or the Go daemon.
    struct FakeDaemon {
        state: Arc<Mutex<DaemonState>>,
        out: Mutex<UnixStream>,
    }

    fn spawn(capabilities: &[&str], queue_cap: usize) -> (Arc<FakeDaemon>, Arc<RemoteConn>) {
        let (client_end, daemon_end) = UnixStream::pair().expect("create socket pair");
        let seq_ack_capable =
            capabilities.iter().any(|capability| *capability == SEQ_ACK_CAPABILITY);
        let daemon = Arc::new(FakeDaemon {
            state: Arc::new(Mutex::new(DaemonState {
                capabilities: capabilities
                    .iter()
                    .map(|capability| capability.to_string())
                    .collect(),
                queue_cap,
                seq_ack_capable,
                queue: Vec::new(),
                delivered: Vec::new(),
                attach_params: Vec::new(),
                writes: Vec::new(),
                rejections: 0,
                next_write_error: None,
                attachment_token: String::new(),
                session_id: String::new(),
            })),
            out: Mutex::new(daemon_end.try_clone().expect("clone daemon socket")),
        });
        let reader = daemon.clone();
        std::thread::Builder::new()
            .name("fake-mtyxd-remote".into())
            .spawn(move || {
                let mut stream = BufReader::new(daemon_end);
                let mut line = String::new();
                loop {
                    line.clear();
                    match stream.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(request) = serde_json::from_str::<Value>(trimmed) {
                        reader.handle_request(request);
                    }
                }
            })
            .expect("spawn fake daemon reader");

        let conn = RemoteConn::from_io(
            Box::new(client_end.try_clone().expect("clone client read half")),
            Box::new(client_end),
        )
        .expect("connect to fake daemon");
        (daemon, conn)
    }

    /// Spawns the fake daemon and attaches to it through the real client path
    /// (`RemoteSlavePty::spawn_command`), returning the pair so the test can
    /// take the writer.
    fn attach(
        capability: Option<&str>,
        queue_cap: usize,
        session_id: &str,
    ) -> (Arc<FakeDaemon>, Arc<RemoteConn>, PtyPair) {
        let capabilities: Vec<&str> = capability.into_iter().collect();
        let (daemon, conn) = spawn(&capabilities, queue_cap);
        let pair = remote_pty_pair(conn.clone(), session_id, pty_size());
        let _child = pair
            .slave
            .spawn_command(CommandBuilder::new_default_prog())
            .expect("attach through the fake daemon");
        (daemon, conn, pair)
    }

    fn pty_size() -> PtySize {
        PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 }
    }

    impl FakeDaemon {
        fn handle_request(&self, request: Value) {
            let id = request.get("id").cloned().unwrap_or(Value::Null);
            let method =
                request.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
            let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
            match method.as_str() {
                "hello" => {
                    let capabilities = self.state.lock().unwrap().capabilities.clone();
                    self.respond_ok(
                        id,
                        json!({
                            "name": "mtyxd-remote",
                            "version": "test",
                            "capabilities": capabilities,
                        }),
                    );
                }
                "pty.attach" => {
                    let session_id = params
                        .get("session_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let attachment_token = params
                        .get("client_attachment_token")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    {
                        let mut state = self.state.lock().unwrap();
                        state.attach_params.push(params);
                        state.attachment_token = attachment_token.clone();
                        state.session_id = session_id.clone();
                    }
                    self.respond_ok(
                        id,
                        json!({
                            "attachment_id": "att-1",
                            "attachment_token": attachment_token,
                            "attached": true,
                            "session_id": session_id,
                        }),
                    );
                }
                "pty.write" => self.handle_write(id, &params),
                "pty.resize" | "pty.detach" => self.respond_ok(id, json!({})),
                _ => self.respond_error(id, "not_found", "unknown method"),
            }
        }

        fn handle_write(&self, id: Value, params: &Value) {
            let data = params
                .get("data_base64")
                .and_then(Value::as_str)
                .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
                .unwrap_or_default();
            let seq = params.get("seq").and_then(Value::as_u64);
            let len = data.len();
            let mut state = self.state.lock().unwrap();
            state.writes.push((seq, len));
            if let Some((code, message)) = state.next_write_error.take() {
                drop(state);
                self.respond_error(id, &code, &message);
                return;
            }
            if state.queue.len() >= state.queue_cap {
                state.rejections += 1;
                drop(state);
                self.respond_error(id, QUEUE_FULL_CODE, "PTY input queue is full");
                return;
            }
            state.queue.push(WireWrite { seq, data });
            drop(state);
            self.respond_ok(id, json!({"written": len}));
        }

        /// Delivers every queued write; when the daemon advertised
        /// `pty.input.seq_ack`, emits one `pty.input_ack` per delivered write,
        /// like the real daemon's coalesced watermark.
        fn drain(&self) {
            let (drained, seq_ack_capable) = {
                let mut state = self.state.lock().unwrap();
                let drained: Vec<WireWrite> = state.queue.drain(..).collect();
                state.delivered.extend(drained.iter().cloned());
                (drained, state.seq_ack_capable)
            };
            if !seq_ack_capable {
                return;
            }
            let (session_id, attachment_token) = {
                let state = self.state.lock().unwrap();
                (state.session_id.clone(), state.attachment_token.clone())
            };
            for write in drained {
                if let Some(seq) = write.seq {
                    self.emit(json!({
                        "event": "pty.input_ack",
                        "session_id": session_id,
                        "attachment_id": "att-1",
                        "attachment_token": attachment_token,
                        "seq": seq,
                    }));
                }
            }
        }

        /// Pushes `count` unsequenced writes (as if another attachment on the
        /// same session filled the queue) straight into the accepted queue.
        fn prefill_foreign(&self, count: usize) {
            let mut state = self.state.lock().unwrap();
            for _ in 0..count {
                state.queue.push(WireWrite { seq: None, data: b"F".to_vec() });
            }
        }

        fn fail_next_write(&self, code: &str, message: &str) {
            self.state.lock().unwrap().next_write_error =
                Some((code.to_string(), message.to_string()));
        }

        fn attach_params(&self) -> Vec<Value> {
            self.state.lock().unwrap().attach_params.clone()
        }

        fn write_requests(&self) -> Vec<(Option<u64>, usize)> {
            self.state.lock().unwrap().writes.clone()
        }

        fn rejections(&self) -> usize {
            self.state.lock().unwrap().rejections
        }

        fn delivered(&self) -> Vec<(Option<u64>, Vec<u8>)> {
            self.state
                .lock()
                .unwrap()
                .delivered
                .iter()
                .map(|write| (write.seq, write.data.clone()))
                .collect()
        }

        fn delivered_data(&self) -> Vec<Vec<u8>> {
            self.delivered().into_iter().map(|(_, data)| data).collect()
        }

        fn delivered_seqs(&self) -> Vec<Option<u64>> {
            self.delivered().into_iter().map(|(seq, _)| seq).collect()
        }

        fn wait_until<F: Fn() -> bool>(&self, predicate: F, timeout: Duration) -> bool {
            let start = Instant::now();
            while start.elapsed() < timeout {
                if predicate() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            predicate()
        }

        fn respond_ok(&self, id: Value, result: Value) {
            self.send_line(json!({"id": id, "ok": true, "result": result}));
        }

        fn respond_error(&self, id: Value, code: &str, message: &str) {
            self.send_line(json!({
                "id": id,
                "ok": false,
                "error": {"code": code, "message": message},
            }));
        }

        fn emit(&self, event: Value) {
            self.send_line(event);
        }

        fn send_line(&self, value: Value) {
            let mut line = value.to_string();
            line.push('\n');
            let mut out = self.out.lock().unwrap();
            let _ = out.write_all(line.as_bytes());
            let _ = out.flush();
        }
    }

    fn run_full_queue(capability: Option<&str>) {
        let (daemon, _conn, pair) = attach(capability, 2, "sess-full-queue");
        let mut writer = pair.master.take_writer().expect("writer");
        writer.write_all(b"A").expect("write A");
        writer.write_all(b"B").expect("write B");

        // Fails (Err) on the unfixed client: a full remote queue must be
        // backpressure, never a dropped write.
        let handle = std::thread::spawn(move || {
            let mut writer = writer;
            writer.write_all(b"C")
        });
        assert!(
            daemon.wait_until(|| daemon.rejections() >= 1, Duration::from_secs(5)),
            "the daemon never reported a full input queue"
        );
        // Free the queue only after the rejection: the client has to wait.
        daemon.drain();
        let result = handle.join().expect("writer thread panicked");
        assert!(result.is_ok(), "write failed instead of waiting out the queue: {result:?}");
        daemon.drain();
        assert_eq!(
            daemon.delivered_data(),
            vec![b"A".to_vec(), b"B".to_vec(), b"C".to_vec()],
            "accepted input must reach the daemon in order"
        );
        if capability.is_some() {
            assert_eq!(daemon.delivered_seqs(), vec![Some(1), Some(2), Some(3)]);
        }
    }

    #[test]
    fn remote_input_survives_a_full_remote_queue_in_order() {
        run_full_queue(None);
    }

    #[test]
    fn remote_input_survives_a_full_remote_queue_in_order_with_seq_ack() {
        run_full_queue(Some(SEQ_ACK_CAPABILITY));
    }

    #[test]
    fn remote_attach_opts_into_seq_ack_only_when_advertised() {
        let (daemon, _conn, pair) = attach(Some(SEQ_ACK_CAPABILITY), 8, "sess-opt-in");
        let mut writer = pair.master.take_writer().expect("writer");
        writer.write_all(b"A").expect("write A");
        writer.write_all(b"B").expect("write B");
        writer.write_all(b"C").expect("write C");
        assert!(
            daemon.wait_until(|| daemon.write_requests().len() >= 3, Duration::from_secs(5)),
            "expected three sequenced pty.write requests"
        );
        let attaches = daemon.attach_params();
        assert_eq!(attaches.len(), 1);
        assert_eq!(attaches[0]["input_seq_ack"], json!(true));
        let seqs: Vec<Option<u64>> = daemon.write_requests().iter().map(|(seq, _)| *seq).collect();
        assert_eq!(seqs, vec![Some(1), Some(2), Some(3)]);
    }

    #[test]
    fn remote_oversized_write_is_split_into_bounded_ordered_pieces() {
        let (daemon, _conn, pair) = attach(None, 64, "sess-big-write");
        let mut writer = pair.master.take_writer().expect("writer");
        let input = vec![b'x'; 1024 * 1024];
        writer.write_all(&input).expect("write 1 MiB");
        daemon.drain();
        let sizes: Vec<usize> = daemon.write_requests().iter().map(|(_, len)| *len).collect();
        assert_eq!(sizes, vec![MAX_WRITE_BYTES; 4], "1 MiB must be four bounded writes");
        let mut concatenated = Vec::new();
        for (_, data) in daemon.delivered() {
            concatenated.extend(data);
        }
        assert_eq!(concatenated, input);
    }

    #[test]
    fn remote_seq_gap_resyncs_to_the_daemon_sequence() {
        let (daemon, _conn, pair) = attach(Some(SEQ_ACK_CAPABILITY), 8, "sess-seq-gap");
        daemon.fail_next_write(SEQ_GAP_CODE, "PTY input sequence gap: got 1, want 2");
        let mut writer = pair.master.take_writer().expect("writer");
        writer.write_all(b"x").expect("a reported gap must resync, not fail the write");
        assert!(
            daemon.wait_until(|| daemon.write_requests().len() >= 2, Duration::from_secs(5)),
            "the resynchronised retry never reached the daemon"
        );
        daemon.drain();
        let delivered = daemon.delivered();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].0, Some(2), "the accepted retry must carry seq 2");
        assert_eq!(delivered[0].1, b"x".to_vec());
    }

    #[test]
    fn remote_legacy_daemon_gets_no_seq_ack_opt_in() {
        let (daemon, _conn, pair) = attach(None, 8, "sess-legacy");
        let mut writer = pair.master.take_writer().expect("writer");
        writer.write_all(b"a").expect("write a");
        assert!(
            daemon.wait_until(|| daemon.write_requests().len() >= 1, Duration::from_secs(5)),
            "expected one pty.write request"
        );
        let attaches = daemon.attach_params();
        assert_eq!(attaches.len(), 1);
        assert_eq!(attaches[0].get("input_seq_ack"), None);
        assert_eq!(daemon.write_requests()[0].0, None);
    }

    #[test]
    fn remote_input_acks_are_consumed() {
        let (daemon, conn, pair) = attach(Some(SEQ_ACK_CAPABILITY), 8, "sess-acks");
        let mut writer = pair.master.take_writer().expect("writer");
        writer.write_all(b"a").expect("write a");
        writer.write_all(b"b").expect("write b");
        writer.write_all(b"c").expect("write c");
        assert!(
            daemon.wait_until(|| daemon.write_requests().len() >= 3, Duration::from_secs(5)),
            "expected three pty.write requests"
        );
        daemon.drain();
        assert!(
            daemon.wait_until(|| conn.acked_input_seq() == 3, Duration::from_secs(5)),
            "client did not consume the cumulative pty.input_ack"
        );
        assert_eq!(conn.acked_input_seq(), 3);
    }

    #[test]
    fn remote_full_queue_filled_by_another_attachment_is_still_retried() {
        let (daemon, _conn, pair) = attach(Some(SEQ_ACK_CAPABILITY), 1, "sess-foreign-queue");
        daemon.prefill_foreign(1);
        let writer = pair.master.take_writer().expect("writer");
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            let mut writer = writer;
            writer.write_all(b"C")
        });
        assert!(
            daemon.wait_until(|| daemon.rejections() >= 1, Duration::from_secs(5)),
            "the daemon never reported a full input queue"
        );
        // The foreign write carries no seq, so draining it emits no ack for
        // this attachment: the retry must not wait for an ack that can never
        // come. Bounding one wait by a poll step, not by the whole backpressure
        // budget, is the difference between ~25 ms and ~5 s here.
        daemon.drain();
        let result = handle.join().expect("writer thread panicked");
        let waited = started.elapsed();
        assert!(
            result.is_ok(),
            "write failed instead of retrying after a foreign drain: {result:?}"
        );
        assert!(
            waited < Duration::from_secs(2),
            "retry waited {waited:?} for an ack that can never arrive (budget is \
             {REMOTE_INPUT_BACKPRESSURE_TIMEOUT:?})"
        );
        daemon.drain();
        assert_eq!(
            daemon.delivered_data(),
            vec![b"F".to_vec(), b"C".to_vec()],
            "the foreign write and our accepted write must both be delivered, in order"
        );
    }
}
