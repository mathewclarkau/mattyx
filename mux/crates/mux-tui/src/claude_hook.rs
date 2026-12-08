//! `mtyx claude ...` — Claude Code hook integration.
//!
//! `install-hooks` points Claude Code's own hook config at `mtyx claude
//! hook`. Claude invokes that on every lifecycle event with a JSON payload
//! on stdin; `hook` reports agent state over the pane's own control socket
//! (found via `$MTYX_MUX_SOCKET`/`$MTYX_MUX_SURFACE`, set on every pty
//! child — see `Surface::spawn` in mux-core) and records the session in a
//! local store that `sessions`/`resume` read back. A hook must never block
//! or fail Claude Code's own turn, so every path here exits 0.
//!
//! `resume` relaunches a recorded session as `<claude> --resume <id>` in a
//! new pane in its recorded cwd. The pane is an argv spawn — the session id
//! never touches a shell string (SEC-05) — so `claude` is resolved *here*,
//! before the pane exists, the way the user's panes would find it rather
//! than the way the daemon's inherited environment does (issue #198: a
//! nvm/asdf/pyenv install is invisible to a daemon whose PATH never saw the
//! version manager). Order, first hit wins:
//!
//! 1. `$MTYX_CLAUDE_BIN` — an explicit path to the binary, used as given.
//! 2. The user's login shell: `$SHELL -lc` is asked for its `PATH`, then
//!    `$SHELL -ilc` if that PATH holds no `claude` (version-manager init
//!    living only in `.zshrc`/`.bashrc` is common). The absolute path found
//!    there is what gets spawned, and the login shell's `PATH` travels with
//!    it as the pane's `PATH`, so a node-shebang shim finds its interpreter
//!    the same way it would in a pane.
//! 3. Bare `claude` on the daemon's `PATH` — the pre-#198 behaviour, kept
//!    only for when no probe can run (no `$SHELL`, a shell that hangs past
//!    the probe timeout, non-unix).
//!
//! Two diagnostics replace the one #193 deleted: a `claude` that cannot be
//! resolved fails before any pane is opened, and the fresh pane is watched
//! for `MTYX_CLAUDE_RESUME_GRACE_MS` (default 1500) — `claude --resume` is
//! an interactive TUI, so a child that exits inside that window never
//! started a session, and the failure is reported — quoting the pane's
//! last output whenever a read landed in time — instead of a pane that
//! silently vanishes.

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mux_core::platform::transport;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const MAX_SESSIONS: usize = 100;

pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("hook") => run_hook(),
        Some("install-hooks") => {
            run_install_hooks(args.get(1).map(String::as_str) == Some("--uninstall"))
        }
        Some("install-skill") => {
            let uninstall = args.iter().any(|arg| arg == "--uninstall");
            let global = args.iter().any(|arg| arg == "--global");
            run_install_skill(uninstall, global)
        }
        Some("sessions") => run_sessions(),
        Some("resume") => run_resume(args.get(1).map(String::as_str)),
        _ => {
            eprintln!(
                "mtyx: usage: mtyx claude <hook|install-hooks [--uninstall]|install-skill [--uninstall] [--global]|sessions|resume [session-id]>"
            );
            2
        }
    }
}

// ---------- hook ----------

#[derive(Deserialize, Default)]
struct HookPayload {
    session_id: Option<String>,
    cwd: Option<String>,
    hook_event_name: Option<String>,
    #[serde(default)]
    notification_type: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

fn is_valid_session_id(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn run_hook() -> i32 {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let payload: HookPayload = match serde_json::from_str(&input) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("mtyx: malformed hook payload from stdin: {e}");
            return 1;
        }
    };
    let event = payload.hook_event_name.as_deref();
    let valid_session_id = payload.session_id.as_deref().filter(|id| is_valid_session_id(id));

    if let Some(session_id) = valid_session_id {
        record_session(session_id, payload.cwd.as_deref(), event);
    }

    if let (Some(state), Some(surface)) = (agent_state_for_event(&payload), surface_id()) {
        let mut params = json!({ "surface": surface, "state": state, "source": "hook" });
        if let Some(session_id) = valid_session_id {
            params["session"] = json!(session_id);
        }
        // Best-effort: a dead socket or unknown surface must not fail the hook.
        let _ = send_request("report-agent", params);
    }

    0
}

fn agent_state_for_event(payload: &HookPayload) -> Option<&'static str> {
    let event = payload.hook_event_name.as_deref()?;
    Some(match event {
        "SessionStart" | "UserPromptSubmit" | "PreToolUse" | "PostToolUse" => "working",
        "Notification" => {
            let ntype = payload.notification_type.as_deref().unwrap_or("").to_lowercase();
            let msg = payload.message.as_deref().unwrap_or("").to_lowercase();
            let title = payload.title.as_deref().unwrap_or("").to_lowercase();
            let combined = format!("{ntype} {msg} {title}");
            if combined.contains("permission")
                || combined.contains("elicitation")
                || combined.contains("approval")
                || combined.contains("approve")
                || combined.contains("confirm")
            {
                "blocked"
            } else if combined.contains("idle")
                || combined.contains("ready")
                || combined.contains("complete")
                || combined.contains("finished")
                || combined.contains("done")
                || combined.contains("waiting")
            {
                "idle"
            } else {
                // PR #127 review: default-deny. An unrecognized
                // Notification must not silently un-gate sends; only the
                // explicit idle keywords above may release the #93 gate.
                "blocked"
            }
        }
        "Stop" | "SubagentStop" => "idle",
        "SessionEnd" => "done",
        _ => return None,
    })
}

fn surface_id() -> Option<u64> {
    std::env::var("MTYX_MUX_SURFACE").ok()?.parse().ok()
}

// ---------- socket client ----------
// A minimal request/response round trip, independent of the `cli` module:
// `hook` needs to never fail loudly, and `resume` needs the response data
// (the new surface id) and, since issue #198, the daemon's own `error`
// text — which the `cli` module only ever prints.

fn socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("MTYX_MUX_SOCKET") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    mux_core::server::default_socket_path("main")
}

/// Why a request came back without data.
#[derive(Debug)]
enum RequestFailure {
    /// Nothing answered on the control socket.
    Unreachable(String),
    /// The daemon answered `ok: false`; this is its `error` text verbatim
    /// (e.g. `spawning pty child: …: No such file or directory (os error 2)`
    /// when the argv it was handed cannot start).
    Daemon(String),
}

impl std::fmt::Display for RequestFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestFailure::Unreachable(err) => {
                write!(f, "no mtyx daemon answered at {} ({err})", socket_path().display())
            }
            RequestFailure::Daemon(err) => write!(f, "{err}"),
        }
    }
}

/// One request/response round trip: the reply's `data` on `ok: true`
/// (`None` if the reply carried none), else the failure that explains it.
fn request(cmd: &str, mut params: Value) -> Result<Option<Value>, RequestFailure> {
    use RequestFailure::Unreachable;
    let stream = transport::connect(&socket_path()).map_err(|err| Unreachable(err.to_string()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    params["cmd"] = json!(cmd);
    params["id"] = json!(1);
    let mut line = serde_json::to_vec(&params).map_err(|err| Unreachable(err.to_string()))?;
    line.push(b'\n');
    let mut writer = stream.try_clone_box().map_err(|err| Unreachable(err.to_string()))?;
    writer.write_all(&line).map_err(|err| Unreachable(err.to_string()))?;
    let mut reader = BufReader::new(stream);
    let mut response_line = String::new();
    reader.read_line(&mut response_line).map_err(|err| Unreachable(err.to_string()))?;
    let response: Value = serde_json::from_str(&response_line)
        .map_err(|err| Unreachable(format!("malformed daemon reply: {err}")))?;
    match (response.get("ok").and_then(Value::as_bool), response.get("error")) {
        (Some(true), _) => Ok(response.get("data").cloned()),
        (_, Some(Value::String(error))) => Err(RequestFailure::Daemon(error.clone())),
        _ => Err(Unreachable("daemon reply carried neither ok nor error".to_string())),
    }
}

/// The hook's view of [`request`]: best-effort, the data or nothing.
fn send_request(cmd: &str, params: Value) -> Option<Value> {
    request(cmd, params).ok().flatten()
}

// ---------- session store ----------
// `$XDG_STATE_HOME/mattyx/claude-sessions.json`, most-recent-first,
// deduplicated by session_id, capped at MAX_SESSIONS. Locked with flock
// for the read-modify-write since multiple panes' hooks can fire
// concurrently.

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionRecord {
    session_id: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    last_event: Option<String>,
    updated_at_ms: u64,
}

fn store_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| mux_core::platform::home_dir().map(|home| home.join(".local").join("state")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("mattyx").join("claude-sessions.json")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Locks the store file for the duration of `f`, which reads the current
/// records, mutates them, and returns whatever the caller wants back.
///
/// Returns `None` if the store file is corrupted JSON — the existing
/// records are left untouched on disk (no silent wipe, no schema-drift
/// data loss). Callers handle the None as "treat as no records".
fn with_locked_store<T>(f: impl FnOnce(&mut Vec<SessionRecord>) -> T) -> Option<T> {
    let path = store_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok()?;
    }
    let mut file =
        std::fs::OpenOptions::new().read(true).write(true).create(true).open(&path).ok()?;
    lock_store_exclusive(&file);
    let mut contents = String::new();
    let _ = file.read_to_string(&mut contents);
    // Fail loud on a corrupted sessions file: silently wiping it with
    // `unwrap_or_default()` would let a partial write (or a manual
    // user edit gone wrong, or a schema drift from a future version)
    // delete the user's recorded session history on the next write.
    // The file is left untouched on disk; the caller treats None as
    // "no records this run".
    if contents.trim().is_empty() {
        // Treat empty file as the no-records-yet case rather than an error.
    } else {
        let _: serde_json::Value = match serde_json::from_str(&contents) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("mtyx: {} is not valid JSON ({e}); leaving it untouched", path.display());
                unlock_store(&file);
                return None;
            }
        };
    }
    let mut records: Vec<SessionRecord> = serde_json::from_str(&contents).unwrap_or_default();

    let result = f(&mut records);
    records.truncate(MAX_SESSIONS);

    if let Ok(json) = serde_json::to_string_pretty(&records) {
        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = file.write_all(json.as_bytes());
    }
    unlock_store(&file);
    Some(result)
}

/// flock(2) the session store (LOCK_EX). Windows: LockFileEx over the
/// whole file, the documented flock analogue. Both are released by
/// [`unlock_store`] and, on any path, by handle close (process exit).
#[cfg(unix)]
fn lock_store_exclusive(file: &std::fs::File) {
    // SAFETY: fd is a valid, open file descriptor for the lifetime of
    // this call; flock is released explicitly below and also on exit.
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_EX);
    }
}

#[cfg(unix)]
fn unlock_store(file: &std::fs::File) {
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

#[cfg(windows)]
fn lock_store_exclusive(file: &std::fs::File) {
    use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK};
    use windows_sys::Win32::System::IO::OVERLAPPED;
    // SAFETY: handle is owned by `file` for the lifetime of this call;
    // the lock spans the whole file and is released by UnlockFileEx
    // below or handle close (process exit).
    unsafe {
        let mut overlapped: OVERLAPPED = std::mem::zeroed();
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        );
    }
}

#[cfg(windows)]
fn unlock_store(file: &std::fs::File) {
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    use windows_sys::Win32::System::IO::OVERLAPPED;
    unsafe {
        let mut overlapped: OVERLAPPED = std::mem::zeroed();
        UnlockFileEx(file.as_raw_handle(), 0, u32::MAX, u32::MAX, &mut overlapped);
    }
}

fn record_session(session_id: &str, cwd: Option<&str>, event: Option<&str>) {
    with_locked_store(|records| {
        records.retain(|r| r.session_id != session_id);
        records.insert(
            0,
            SessionRecord {
                session_id: session_id.to_string(),
                cwd: cwd.map(str::to_string),
                last_event: event.map(str::to_string),
                updated_at_ms: now_ms(),
            },
        );
    });
}

fn load_sessions() -> Vec<SessionRecord> {
    with_locked_store(|records| records.clone()).unwrap_or_default()
}

// ---------- sessions / resume ----------

fn run_sessions() -> i32 {
    let records = load_sessions();
    if records.is_empty() {
        println!("no recorded claude sessions");
        return 0;
    }
    for record in &records {
        println!(
            "{}  {}  {}",
            record.session_id,
            record.cwd.as_deref().unwrap_or("-"),
            record.last_event.as_deref().unwrap_or("-"),
        );
    }
    0
}

// ---------- resume ----------
// Finding `claude` the way the user's panes do (issue #198). The brief
// lives in the module docs; these are the knobs.

/// Explicit `claude` binary path, used as given.
const CLAUDE_BIN_ENV: &str = "MTYX_CLAUDE_BIN";
/// Grace window, in milliseconds, that a resumed pane is watched for an
/// immediate exit; `0` skips the watch.
const RESUME_GRACE_ENV: &str = "MTYX_CLAUDE_RESUME_GRACE_MS";
const DEFAULT_RESUME_GRACE: Duration = Duration::from_millis(1500);
const RESUME_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Login shells can be slow (nvm init) or hang (a profile that prompts);
/// neither may hang `resume`. The interactive probe sources `.zshrc`-style
/// rc files, so it gets more rope.
const LOGIN_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const INTERACTIVE_LOGIN_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Printed before the environment so profile noise above it is ignored.
const PATH_PROBE_MARKER: &str = "__MTYX_CLAUDE_PATH__";
/// Runs under every shell that has `-l`: `echo` is a builtin everywhere
/// and `env` reads the PATH straight from the environment, so no
/// shell-specific quoting rules apply (`"$PATH"` is a list in fish).
const PATH_PROBE_SCRIPT: &str = "echo __MTYX_CLAUDE_PATH__; env";

const DAEMON_PATH_SOURCE: &str = "daemon PATH";

/// The `claude` a resume will spawn, and where it came from.
#[derive(Debug, PartialEq, Eq)]
struct ResolvedClaude {
    /// argv[0] of the pane command: an absolute path, or bare `claude` when
    /// only the daemon's PATH is left to find it.
    binary: String,
    /// The login shell's PATH, sent as the new pane's PATH so a
    /// version-manager shim's interpreter resolves as it would in a pane.
    /// `None` when no probe ran.
    path_env: Option<String>,
    /// How it was found — named in diagnostics.
    source: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
enum ResolveError {
    /// `$MTYX_CLAUDE_BIN` does not point at an executable file.
    NotExecutable(String),
    /// Every login-shell probe ran and none had a `claude` on its PATH.
    NotFound,
}

/// Resolve `claude` per the module docs: explicit override, then the login
/// shell `shell` non-interactively, then interactively, then — only when
/// the shell cannot be asked at all — the daemon's own PATH.
fn resolve_claude(
    shell: &str,
    override_path: Option<&Path>,
) -> Result<ResolvedClaude, ResolveError> {
    if let Some(path) = override_path {
        if !mux_core::platform::is_executable_file(path) {
            return Err(ResolveError::NotExecutable(path.display().to_string()));
        }
        // The explicit binary still gets the login shell's PATH when one
        // can be had, so its interpreter and tools resolve as in a pane.
        return Ok(ResolvedClaude {
            binary: path.display().to_string(),
            path_env: login_shell_path(shell, &["-l", "-c"], LOGIN_PROBE_TIMEOUT),
            source: CLAUDE_BIN_ENV,
        });
    }

    let probes: [(&[&str], &'static str, Duration); 2] = [
        (&["-l", "-c"], "$SHELL -lc", LOGIN_PROBE_TIMEOUT),
        (&["-i", "-l", "-c"], "$SHELL -ilc", INTERACTIVE_LOGIN_PROBE_TIMEOUT),
    ];
    for (args, source, timeout) in probes {
        let Some(path_env) = login_shell_path(shell, args, timeout) else {
            // The shell could not be asked: no wiser than before #198, so
            // hand the daemon a bare `claude` and let the spawn/exit
            // diagnostics report what becomes of it.
            return Ok(ResolvedClaude {
                binary: "claude".to_string(),
                path_env: None,
                source: DAEMON_PATH_SOURCE,
            });
        };
        if let Some(binary) = find_on_path(&path_env, "claude") {
            return Ok(ResolvedClaude {
                binary: binary.display().to_string(),
                path_env: Some(path_env),
                source,
            });
        }
    }
    Err(ResolveError::NotFound)
}

/// Ask the user's shell — run with `args` and the fixed
/// [`PATH_PROBE_SCRIPT`] — for its PATH. `None` when the shell cannot be
/// run, does not finish within `timeout`, or printed no `PATH=` after the
/// marker; the caller treats that as "could not ask".
fn login_shell_path(shell: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let stdout = run_bounded(Command::new(shell).args(args).arg(PATH_PROBE_SCRIPT), timeout)?;
    parse_probe_path(&stdout)
}

/// The `PATH=` line printed after [`PATH_PROBE_MARKER`], if any.
fn parse_probe_path(stdout: &str) -> Option<String> {
    let after_marker = stdout.rsplit_once(PATH_PROBE_MARKER)?.1;
    after_marker
        .lines()
        .filter_map(|line| line.trim_end().strip_prefix("PATH="))
        .map(str::to_string)
        .find(|path| !path.is_empty())
}

/// First executable `dir/name` across a colon-separated `PATH`.
fn find_on_path(path: &str, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|candidate| mux_core::platform::is_executable_file(candidate))
}

/// Run `command` with stdin closed and stderr discarded, and return what it
/// wrote to stdout; it is killed at `timeout`, and whatever arrived by then
/// is still returned. `None` only when the command could not be spawned.
fn run_bounded(command: &mut Command, timeout: Duration) -> Option<String> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let captured = Arc::new(Mutex::new(Vec::new()));
    let drained = Arc::new(AtomicBool::new(false));
    {
        let captured = Arc::clone(&captured);
        let drained = Arc::clone(&drained);
        std::thread::spawn(move || {
            let mut reader = stdout;
            let mut chunk = [0u8; 4096];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => captured.lock().unwrap().extend_from_slice(&chunk[..n]),
                }
            }
            drained.store(true, Ordering::Release);
        });
    }
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Err(_) => {
                let _ = child.kill();
                break;
            }
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = child.wait();
    // A profile that backgrounded a daemon (`foo &` in .zshrc) left it
    // holding the pipe: wait briefly for EOF, then take what arrived.
    let drain_deadline = Instant::now() + Duration::from_millis(250);
    while !drained.load(Ordering::Acquire) && Instant::now() < drain_deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let bytes = captured.lock().unwrap().clone();
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

struct ResumeOptions {
    /// How long the fresh pane is watched for an immediate exit; zero
    /// disables the watch.
    grace: Duration,
    poll: Duration,
}

impl ResumeOptions {
    fn from_env() -> Self {
        let grace = std::env::var(RESUME_GRACE_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map_or(DEFAULT_RESUME_GRACE, Duration::from_millis);
        Self { grace, poll: RESUME_POLL_INTERVAL }
    }
}

fn run_resume(session_id: Option<&str>) -> i32 {
    let records = load_sessions();
    let Some(session_id) = session_id else {
        eprintln!("mtyx: usage: mtyx claude resume <session-id>");
        if !records.is_empty() {
            eprintln!("recorded sessions:");
            for record in &records {
                eprintln!("  {}  {}", record.session_id, record.cwd.as_deref().unwrap_or("-"));
            }
        }
        return 2;
    };
    let Some(record) = records.iter().find(|r| r.session_id.starts_with(session_id)) else {
        eprintln!("mtyx: no recorded session matching {session_id:?}");
        return 1;
    };
    if !is_valid_session_id(&record.session_id) {
        eprintln!("mtyx: recorded session id {:?} contains invalid characters", record.session_id);
        return 1;
    }

    let shell = mux_core::platform::default_shell();
    let override_path = std::env::var_os(CLAUDE_BIN_ENV).filter(|value| !value.is_empty());
    let claude = match resolve_claude(&shell, override_path.as_deref().map(Path::new)) {
        Ok(claude) => claude,
        Err(ResolveError::NotExecutable(path)) => {
            eprintln!(
                "mtyx: cannot resume session {}: {CLAUDE_BIN_ENV}={path} is not an executable file; point it at the claude binary or unset it",
                record.session_id
            );
            return 1;
        }
        Err(ResolveError::NotFound) => {
            eprintln!(
                "mtyx: cannot resume session {}: claude is not on the login shell's PATH (probed {shell} -lc and {shell} -ilc); install Claude Code, or set {CLAUDE_BIN_ENV}=/absolute/path/to/claude",
                record.session_id
            );
            return 1;
        }
    };

    match resume(record, &claude, &ResumeOptions::from_env()) {
        Ok(surface) => {
            println!("{surface}");
            0
        }
        Err(message) => {
            eprintln!("mtyx: {message}");
            1
        }
    }
}

/// Spawn `<claude> --resume <session>` in a new pane in the recorded cwd,
/// confirm it took, and return the surface id — or an account of why it did
/// not. Nothing here types into a shell: the pane is an argv spawn (SEC-05).
fn resume(
    record: &SessionRecord,
    claude: &ResolvedClaude,
    options: &ResumeOptions,
) -> Result<u64, String> {
    let origin =
        format!("claude --resume {} ({} via {})", record.session_id, claude.binary, claude.source);
    let mut new_tab_params = json!({ "command": [&claude.binary, "--resume", &record.session_id] });
    if let Some(cwd) = &record.cwd {
        new_tab_params["cwd"] = json!(cwd);
    }
    if let Some(path) = &claude.path_env {
        new_tab_params["env"] = json!({ "PATH": path });
    }
    let data = request("new-tab", new_tab_params).map_err(|failure| match failure {
        RequestFailure::Unreachable(_) => {
            format!("failed to create a pane for {origin}: {failure} (is a session running?)")
        }
        RequestFailure::Daemon(_) => format!("the daemon could not start {origin}: {failure}"),
    })?;
    let Some(surface) = data.as_ref().and_then(|data| data.get("surface").and_then(Value::as_u64))
    else {
        return Err(format!("new-tab for {origin} returned no surface id"));
    };
    watch_pane(surface, &origin, options)?;
    Ok(surface)
}

/// Watch the fresh pane for `options.grace` (no watch at all for zero).
/// `read-screen` answering `unknown surface` means the daemon already
/// reaped it — the child exited inside the window. Any other failure is not
/// evidence of an exit and ends the watch with the success intact.
///
/// The screen is read along the way so a failure can quote what `claude`
/// printed, but that is best-effort: the daemon drops a surface the moment
/// its child's output ends, so a `claude` that prints and exits at once is
/// usually gone before any read lands (the error then says no output was
/// captured rather than inventing a cause).
fn watch_pane(surface: u64, origin: &str, options: &ResumeOptions) -> Result<(), String> {
    if options.grace.is_zero() {
        return Ok(());
    }
    let start = Instant::now();
    let mut last_output = String::new();
    loop {
        match request("read-screen", json!({ "surface": surface })) {
            Ok(Some(data)) => {
                if let Some(text) =
                    data.get("text").and_then(Value::as_str).filter(|text| !text.trim().is_empty())
                {
                    last_output = text.to_string();
                }
            }
            Ok(None) => {}
            Err(RequestFailure::Daemon(error)) if error.starts_with("unknown surface") => {
                let mut message = format!(
                    "{origin}: pane {surface} was closed {} ms after spawn — claude exited instead of starting a session",
                    start.elapsed().as_millis()
                );
                match last_output_tail(&last_output) {
                    Some(tail) => {
                        message.push_str(". Last output:\n");
                        message.push_str(&tail);
                    }
                    None => message.push_str(" (no output was captured)."),
                }
                return Err(message);
            }
            Err(_) => return Ok(()),
        }
        if start.elapsed() >= options.grace {
            return Ok(());
        }
        std::thread::sleep(options.poll);
    }
}

/// The last few non-blank, indented screen lines for an error message, or
/// `None` when the screen held nothing.
fn last_output_tail(screen: &str) -> Option<String> {
    const KEEP: usize = 4;
    const MAX_LINE: usize = 200;
    let mut lines: Vec<&str> =
        screen.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let surplus = lines.len().saturating_sub(KEEP);
    lines.drain(..surplus);
    if lines.is_empty() {
        return None;
    }
    Some(
        lines
            .into_iter()
            .map(|line| format!("  │ {}\n", line.chars().take(MAX_LINE).collect::<String>()))
            .collect(),
    )
}

// ---------- install-hooks ----------
// Claude Code hook settings live in `~/.claude/settings.json` under a
// "hooks" key, e.g.:
//   "hooks": { "Stop": [ { "hooks": [ { "type": "command", "command": "..." } ] } ] }
// Installing merges our command into every event we care about without
// touching any other hooks the user already configured for those events.
// Legacy cmux-era hook commands are swept from EVERY event key — tracked
// or not — on both install and uninstall (issue #165), so a stale
// `cmux claude hook` can never survive under an event we don't install
// into.

const HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "Notification",
    "Stop",
    "SubagentStop",
    "SessionEnd",
];

fn claude_settings_path() -> Option<PathBuf> {
    Some(mux_core::platform::home_dir()?.join(".claude").join("settings.json"))
}

fn hook_command() -> String {
    format!("{} claude hook", crate::hook_merge::hook_bin())
}

/// Strip every hook command mtyx — or its pre-rename `cmux` incarnation —
/// ever installed from one event's entry array, and prune the groups the
/// sweep emptied. Covers both group shapes `~/.claude/settings.json`
/// uses:
///
///   * nested — `{"hooks": [{"type": "command", "command": ...}]}` (the
///     documented form our installer writes): matching commands are
///     removed from the inner list, and a group whose list ends up empty
///     is dropped.
///   * flat — `{"type": "command", "command": ...}` sitting directly in
///     the event array (issue #165): the group *is* a single command
///     hook, so a matching one is removed wholesale. Non-matching flat
///     groups are left untouched.
///
/// Groups with neither a nested `hooks` array nor a top-level `command`
/// (user data in some other shape) are kept, matching the pre-widening
/// behavior of leaving alone anything with nothing of ours to strip.
fn sweep_our_hook_entries(entries: &mut Vec<Value>, is_our_hook: &impl Fn(&str) -> bool) {
    for group in entries.iter_mut() {
        if let Some(list) = group.get_mut("hooks").and_then(Value::as_array_mut) {
            list.retain(|h| !h.get("command").and_then(Value::as_str).is_some_and(is_our_hook));
        }
    }
    entries.retain(|group| {
        if group.get("command").and_then(Value::as_str).is_some_and(is_our_hook) {
            return false;
        }
        group.get("hooks").and_then(Value::as_array).map_or(true, |list| !list.is_empty())
    });
}

fn run_install_hooks(uninstall: bool) -> i32 {
    let Some(path) = claude_settings_path() else {
        eprintln!("mtyx: could not resolve $HOME to find ~/.claude/settings.json");
        return 1;
    };
    let mut settings: Value = if path.exists() {
        match std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()) {
            Some(value) => value,
            None => {
                eprintln!("mtyx: {} exists but is not valid JSON; not touching it", path.display());
                return 1;
            }
        }
    } else {
        json!({})
    };
    if !settings.is_object() {
        eprintln!("mtyx: {} does not contain a JSON object at the top level", path.display());
        return 1;
    }

    let command = hook_command();
    let hooks = settings.as_object_mut().unwrap().entry("hooks").or_insert_with(|| json!({}));
    if !hooks.is_object() {
        eprintln!("mtyx: {}'s \"hooks\" key is not an object; not touching it", path.display());
        return 1;
    }
    let hooks = hooks.as_object_mut().unwrap();

    // Match by this suffix, not the full `command` string, so a rebuilt or
    // renamed binary (different absolute path, same `claude hook` verb)
    // still recognizes and replaces its own previously-installed entry
    // instead of accumulating a duplicate that points at a since-deleted
    // path. `antigravity_hook.rs`/`codex_hook.rs`/`pi_hook.rs` already use
    // an equivalent substring match (`contains("mtyx report-agent")`) for
    // the same reason.
    const HOOK_MARKER: &str = "claude hook";
    let is_our_hook = |cmd: &str| cmd.ends_with(HOOK_MARKER) || cmd.contains("cmux claude");

    // Issue #165: the sweep visits EVERY key under "hooks", not just the
    // tracked events — a legacy cmux-era entry under an event we no longer
    // (or never did) install into (e.g. PreCompact) would otherwise
    // survive both install and uninstall. Untracked keys get strip-only
    // treatment: legacy/ours is removed but nothing of ours is appended
    // there, and a key left with no entries is dropped entirely.
    let event_names: Vec<String> = hooks.keys().cloned().collect();
    for event in &event_names {
        // Only touch keys the user already has an entry for; don't
        // manufacture new empty ones just to immediately prune them.
        let Some(entries) = hooks.get_mut(event.as_str()).and_then(Value::as_array_mut) else {
            continue;
        };
        // Drop any prior installation of this hook (however it got its
        // absolute path), so re-running install-hooks after a
        // rebuild/rename replaces in place instead of accumulating a
        // stale, now-broken duplicate.
        sweep_our_hook_entries(entries, &is_our_hook);
        if entries.is_empty() && (uninstall || !HOOK_EVENTS.contains(&event.as_str())) {
            // On install, a tracked event's key survives even when the
            // sweep emptied it — the pass below appends the fresh
            // canonical entry into that (now clean) array.
            hooks.remove(event.as_str());
        }
    }

    if !uninstall {
        for event in HOOK_EVENTS {
            let entries = hooks.entry(event.to_string()).or_insert_with(|| json!([]));
            let Some(entries) = entries.as_array_mut() else {
                eprintln!(
                    "mtyx: {}'s hooks.{event} is not an array; leaving it alone",
                    path.display()
                );
                continue;
            };
            entries.push(json!({ "hooks": [{ "type": "command", "command": command }] }));
        }
    }

    if let Some(dir) = path.parent() {
        if let Err(err) = std::fs::create_dir_all(dir) {
            eprintln!("mtyx: failed to create {}: {err}", dir.display());
            return 1;
        }
    }
    let Ok(pretty) = serde_json::to_string_pretty(&settings) else {
        eprintln!("mtyx: failed to serialize {}", path.display());
        return 1;
    };
    if let Err(err) = std::fs::write(&path, pretty + "\n") {
        eprintln!("mtyx: failed to write {}: {err}", path.display());
        return 1;
    }

    println!("{} hooks in {}", if uninstall { "removed" } else { "installed" }, path.display());
    0
}

fn skill_path(global: bool) -> Option<PathBuf> {
    if global {
        mux_core::platform::home_dir()
            .map(|h| h.join(".claude").join("skills").join("mtyx-orchestration").join("SKILL.md"))
    } else {
        Some(PathBuf::from(".claude").join("skills").join("mtyx-orchestration").join("SKILL.md"))
    }
}

fn run_install_skill(uninstall: bool, global: bool) -> i32 {
    let Some(path) = skill_path(global) else {
        eprintln!("error: could not resolve home directory");
        return 1;
    };

    if uninstall {
        if path.exists() {
            if let Err(e) = std::fs::remove_file(&path) {
                eprintln!("error removing {}: {e}", path.display());
                return 1;
            }
            if let Some(parent) = path.parent() {
                let _ = std::fs::remove_dir(parent);
                if let Some(grandparent) = parent.parent() {
                    let _ = std::fs::remove_dir(grandparent);
                }
            }
            println!("Successfully removed mtyx skill from {}", path.display());
        } else {
            println!("No mtyx skill found at {}", path.display());
        }
        0
    } else {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Refuse to overwrite a symlink: same rationale as aider_hook.rs
        // (PR #3 hardening) — fs::write on a symlink path overwrites the
        // symlink target, not the symlink itself. An attacker-placed symlink
        // in a user-writable target path could redirect the write to an
        // arbitrary file.
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() {
                eprintln!(
                    "error: refusing to overwrite symlink at {}.                      Remove it manually if you want to install the skill.",
                    path.display()
                );
                return 1;
            }
        }
        if let Err(e) = std::fs::write(&path, crate::skill_content::ORCHESTRATION_SKILL) {
            eprintln!("error writing {}: {e}", path.display());
            return 1;
        }
        println!("Successfully installed mtyx skill into {}", path.display());
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// HOME/XDG_STATE_HOME are process-global; tests that set them must
    /// not run concurrently with each other — including the equivalent
    /// tests in the *other* hook modules, which is why the lock lives in
    /// `hook_merge::test_support` rather than here.
    use crate::hook_merge::test_support::ENV_LOCK;

    #[test]
    fn agent_state_maps_known_events_and_ignores_unknown() {
        let make_payload = |event: &str, ntype: Option<&str>, msg: Option<&str>| HookPayload {
            hook_event_name: Some(event.to_string()),
            notification_type: ntype.map(str::to_string),
            message: msg.map(str::to_string),
            ..Default::default()
        };
        assert_eq!(agent_state_for_event(&make_payload("SessionStart", None, None)), Some("working"));
        assert_eq!(agent_state_for_event(&make_payload("UserPromptSubmit", None, None)), Some("working"));
        assert_eq!(agent_state_for_event(&make_payload("PreToolUse", None, None)), Some("working"));
        assert_eq!(agent_state_for_event(&make_payload("PostToolUse", None, None)), Some("working"));
        assert_eq!(agent_state_for_event(&make_payload("Notification", Some("permission_prompt"), None)), Some("blocked"));
        assert_eq!(agent_state_for_event(&make_payload("Notification", Some("idle_prompt"), None)), Some("idle"));
        // PR #127 review: default-deny — an unrecognized Notification type
        // must map to "blocked", never silently release the #93 gate.
        assert_eq!(
            agent_state_for_event(&make_payload("Notification", Some("something_unrecognized"), None)),
            Some("blocked")
        );
        assert_eq!(
            agent_state_for_event(&make_payload("Notification", None, Some("unrecognized message text"))),
            Some("blocked")
        );
        assert_eq!(agent_state_for_event(&make_payload("Stop", None, None)), Some("idle"));
        assert_eq!(agent_state_for_event(&make_payload("SubagentStop", None, None)), Some("idle"));
        assert_eq!(agent_state_for_event(&make_payload("SessionEnd", None, None)), Some("done"));
        assert_eq!(agent_state_for_event(&make_payload("SomethingFuture", None, None)), None);
    }

    fn temp_state_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("claude-hook-test-{name}-{}", std::process::id()))
    }

    #[test]
    fn record_session_dedups_and_orders_most_recent_first() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = temp_state_dir("sessions");
        std::env::set_var("XDG_STATE_HOME", &dir);

        record_session("sess-a", Some("/proj/a"), Some("SessionStart"));
        record_session("sess-b", Some("/proj/b"), Some("SessionStart"));
        // Re-reporting an existing session updates it in place and moves
        // it to the front, rather than duplicating it.
        record_session("sess-a", Some("/proj/a"), Some("Stop"));

        let sessions = load_sessions();
        std::env::remove_var("XDG_STATE_HOME");
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(sessions.len(), 2, "re-reporting sess-a must not duplicate it");
        assert_eq!(sessions[0].session_id, "sess-a");
        assert_eq!(sessions[0].last_event.as_deref(), Some("Stop"));
        assert_eq!(sessions[1].session_id, "sess-b");
    }

    #[test]
    fn install_hooks_preserves_existing_hooks_and_is_idempotent() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = temp_state_dir("install");
        let claude_dir = dir.join(".claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join("settings.json"),
            r#"{"model":"sonnet","hooks":{"Stop":[{"hooks":[{"type":"command","command":"echo existing"}]}]}}"#,
        )
        .unwrap();
        std::env::set_var("HOME", &dir);

        assert_eq!(run_install_hooks(false), 0);
        assert_eq!(run_install_hooks(false), 0, "installing twice must not duplicate entries");

        let settings: Value = serde_json::from_str(
            &std::fs::read_to_string(claude_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        let stop_entries = settings["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop_entries.len(), 2, "existing hook preserved, ours appended, not duplicated");
        assert_eq!(settings["model"], "sonnet", "unrelated settings must survive untouched");
        for event in HOOK_EVENTS {
            if *event == "Stop" {
                continue;
            }
            assert_eq!(settings["hooks"][event].as_array().unwrap().len(), 1);
        }

        assert_eq!(run_install_hooks(true), 0);
        let settings: Value = serde_json::from_str(
            &std::fs::read_to_string(claude_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        let stop_entries = settings["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop_entries.len(), 1, "uninstall removes ours, keeps the pre-existing hook");
        assert!(
            settings["hooks"].get("Notification").is_none(),
            "events left with no hooks after uninstall should be pruned, not left as []"
        );

        std::env::remove_var("HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_hooks_replaces_a_stale_entry_from_a_different_binary_path() {
        // Regression test: reinstalling after the binary moved/was renamed
        // (a different absolute path, same `claude hook` command) must
        // replace the stale entry, not add a second one alongside it - this
        // is exactly what happened live when the binary was renamed to mtyx
        // and the old absolute path stopped existing.
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = temp_state_dir("install-stale-path");
        let claude_dir = dir.join(".claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join("settings.json"),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"/old/deleted/path/mtyx claude hook"}]}]}}"#,
        )
        .unwrap();
        std::env::set_var("HOME", &dir);

        assert_eq!(run_install_hooks(false), 0);

        let settings: Value = serde_json::from_str(
            &std::fs::read_to_string(claude_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        let stop_entries = settings["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(
            stop_entries.len(),
            1,
            "the stale entry must be replaced in place, not left alongside a new one"
        );
        let command = stop_entries[0]["hooks"][0]["command"].as_str().unwrap();
        assert!(
            !command.contains("/old/deleted/path/"),
            "the surviving command must be the current binary's path, not the stale one: {command}"
        );

        std::env::remove_var("HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_claude_agent_state_for_event() {
        let p_blocked = HookPayload {
            hook_event_name: Some("Notification".into()),
            notification_type: Some("PermissionPrompt".into()),
            message: Some("Claude needs permission".into()),
            ..Default::default()
        };
        assert_eq!(agent_state_for_event(&p_blocked), Some("blocked"));

        let p_idle = HookPayload {
            hook_event_name: Some("Notification".into()),
            notification_type: Some("IdlePrompt".into()),
            message: Some("Claude is waiting for input".into()),
            ..Default::default()
        };
        assert_eq!(agent_state_for_event(&p_idle), Some("idle"));

        let p_done = HookPayload {
            hook_event_name: Some("Notification".into()),
            notification_type: Some("TaskCompleted".into()),
            message: Some("Finished processing".into()),
            ..Default::default()
        };
        assert_eq!(agent_state_for_event(&p_done), Some("idle"));
    }

    #[test]
    fn install_hooks_replaces_cmux_claude_hook() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = temp_state_dir("install-cmux-cleanup");
        let claude_dir = dir.join(".claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join("settings.json"),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"/home/matt/Code/cmux-linux/mux/target/release/cmux claude hook"}]}]}}"#,
        )
        .unwrap();
        std::env::set_var("HOME", &dir);

        assert_eq!(run_install_hooks(false), 0);

        let settings: Value = serde_json::from_str(
            &std::fs::read_to_string(claude_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        let stop_entries = settings["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop_entries.len(), 1);
        let command = stop_entries[0]["hooks"][0]["command"].as_str().unwrap();
        assert!(!command.contains("cmux-linux"), "cmux hook must be replaced: {command}");

        std::env::remove_var("HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Walk every event key under "hooks" and collect every command
    /// string, in both group shapes Claude Code settings use (nested
    /// `{"hooks":[{"command":...}]}` and flat `{"command":...}` directly
    /// in the event array). Lets a test assert "no cmux-era command
    /// survives anywhere", not just under the events we track.
    fn all_hook_commands(settings: &Value) -> Vec<String> {
        let mut commands = Vec::new();
        let Some(events) = settings.get("hooks").and_then(Value::as_object) else {
            return commands;
        };
        for entries in events.values() {
            let Some(groups) = entries.as_array() else { continue };
            for group in groups {
                if let Some(cmd) = group.get("command").and_then(Value::as_str) {
                    commands.push(cmd.to_string());
                }
                if let Some(list) = group.get("hooks").and_then(Value::as_array) {
                    for hook in list {
                        if let Some(cmd) = hook.get("command").and_then(Value::as_str) {
                            commands.push(cmd.to_string());
                        }
                    }
                }
            }
        }
        commands
    }

    #[test]
    fn install_hooks_sweeps_legacy_cmux_entries_under_all_events_and_flat_groups() {
        // Issue #165: the sweep must reach (a) event keys we don't track
        // (PreCompact here) and (b) flat groups carrying a top-level
        // "command" instead of a nested "hooks" array — before the
        // widening, a legacy `cmux claude hook` under either shape
        // survived install AND uninstall (only the 8 tracked events were
        // visited, and only their nested `hooks` arrays were swept).
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = temp_state_dir("install-cmux-sweep-widening");
        let claude_dir = dir.join(".claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        let fixture = r#"{"hooks":{"PreCompact":[{"hooks":[{"type":"command","command":"/home/x/Code/cmux/mux/target/release/cmux claude hook"}]}],"SessionStart":[{"type":"command","command":"/home/x/.local/bin/cmux claude hook"}],"Stop":[{"hooks":[{"type":"command","command":"echo keep me"}]}]}}"#;
        std::fs::write(claude_dir.join("settings.json"), fixture).unwrap();
        std::env::set_var("HOME", &dir);

        let read_settings = || -> Value {
            serde_json::from_str(
                &std::fs::read_to_string(claude_dir.join("settings.json")).unwrap(),
            )
            .unwrap()
        };

        assert_eq!(run_install_hooks(false), 0);

        let settings = read_settings();
        let commands = all_hook_commands(&settings);
        assert!(
            commands.iter().all(|c| !c.contains("cmux claude")),
            "no cmux-era command may survive anywhere under hooks (untracked or flat): {commands:?}"
        );
        // The untracked event held ONLY a legacy entry, so its key must be
        // gone entirely — not left behind as an empty array.
        assert!(
            settings["hooks"].get("PreCompact").is_none(),
            "an untracked event left with no entries must be pruned"
        );
        // The flat legacy group was replaced by exactly one canonical
        // entry (nested shape), and the user's own Stop hook survived.
        let session_start = settings["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(session_start.len(), 1, "flat legacy must be replaced, not appended to");
        assert!(session_start[0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .ends_with("claude hook"));
        assert!(commands.contains(&"echo keep me".to_string()));

        // Double-install idempotency: the second run strips the first
        // run's entries and re-appends identical ones, leaving the file
        // semantically unchanged.
        assert_eq!(run_install_hooks(false), 0, "installing twice must succeed");
        assert_eq!(read_settings(), settings, "second install must be a semantic no-op");

        // Uninstall runs the same widened sweep: re-seed the fixture and
        // every cmux-era entry — including the one under the untracked
        // PreCompact key and the flat SessionStart group — must go.
        std::fs::write(claude_dir.join("settings.json"), fixture).unwrap();
        assert_eq!(run_install_hooks(true), 0);

        let settings = read_settings();
        let commands = all_hook_commands(&settings);
        assert!(
            commands.iter().all(|c| !c.contains("cmux claude") && !c.ends_with("claude hook")),
            "uninstall must remove both cmux-era and canonical entries everywhere: {commands:?}"
        );
        assert!(
            settings["hooks"].get("PreCompact").is_none(),
            "legacy entries under an untracked key must be removed by uninstall"
        );
        assert!(
            settings["hooks"].get("SessionStart").is_none(),
            "the flat-legacy-only event must be pruned by uninstall"
        );
        assert_eq!(commands, vec!["echo keep me".to_string()]);

        std::env::remove_var("HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_id_validation_rejects_shell_metacharacters() {
        assert!(is_valid_session_id("abc-123_XYZ"));
        assert!(!is_valid_session_id(""));
        assert!(!is_valid_session_id("id; rm -rf /"));
        assert!(!is_valid_session_id("id\necho pwned"));
        assert!(!is_valid_session_id("$(whoami)"));
    }

    // ---- issue #198: resolving `claude` like the login shell, and the
    // ---- resume diagnostics. The shell and daemon below are fakes: no
    // ---- test depends on a real `claude`, on the host's login shell, or
    // ---- on a running daemon.

    /// A temp dir removed on drop.
    #[cfg(unix)]
    struct TempDir(PathBuf);

    #[cfg(unix)]
    impl TempDir {
        fn new(name: &str) -> Self {
            let path = temp_state_dir(name);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    #[cfg(unix)]
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn executable(path: &Path, contents: &str) {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A stand-in for the user's shell. Its PATH is `login_dir` (plus
    /// /usr/bin and /bin for `env`) — `interactive_dir` in front of that
    /// when invoked with `-i`, standing in for rc files only interactive
    /// shells read — and never the host's, so a `claude` installed on the
    /// machine running the tests cannot leak into a probe. `-c` scripts run
    /// under /bin/sh, like every real login shell would.
    #[cfg(unix)]
    fn fake_shell(name: &str, login_dir: Option<&Path>, interactive_dir: Option<&Path>) -> TempDir {
        const NO_SUCH_DIR: &str = "/nonexistent-mtyx-claude-dir";
        let dir = TempDir::new(name);
        let login =
            login_dir.map_or_else(|| NO_SUCH_DIR.to_string(), |dir| dir.display().to_string());
        let interactive = interactive_dir
            .map_or_else(|| NO_SUCH_DIR.to_string(), |dir| dir.display().to_string());
        let script = format!(
            "#!/bin/sh\nfor arg in \"$@\"; do [ \"$arg\" = \"-i\" ] && interactive=1; done\nPATH=\"{login}:/usr/bin:/bin\"\n[ \"$interactive\" = 1 ] && PATH=\"{interactive}:$PATH\"\nexport PATH\nwhile [ $# -gt 0 ]; do\n[ \"$1\" = \"-c\" ] && exec /bin/sh -c \"$2\"\nshift\ndone\nexit 2\n"
        );
        executable(&dir.path().join("shell"), &script);
        dir
    }

    /// A stand-in daemon on a unix socket: one request per connection, each
    /// answered by `answer` from a background thread until the guard drops.
    /// Point `$MTYX_MUX_SOCKET` at [`FakeDaemon::socket`] (under `ENV_LOCK`).
    #[cfg(unix)]
    struct FakeDaemon {
        /// Held, not read: the socket must stay bound until drop.
        _listener: std::os::unix::net::UnixListener,
        dir: PathBuf,
        socket: PathBuf,
        stop: Arc<AtomicBool>,
    }

    #[cfg(unix)]
    fn fake_daemon(
        answer: impl Fn(&str, &Value) -> Result<Value, String> + Send + 'static,
    ) -> FakeDaemon {
        use std::os::unix::net::UnixListener;
        let dir = temp_state_dir("daemon");
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread_listener = listener.try_clone().unwrap();
        std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Acquire) {
                let stream = match thread_listener.accept() {
                    Ok((stream, _)) => {
                        // BSD/macOS: an accepted socket inherits the
                        // listener's O_NONBLOCK (Linux does not), so the
                        // read_line below would return WouldBlock before the
                        // client's request arrives and the dropped stream
                        // would surface as EPIPE at the client's write_all —
                        // deterministic on macOS runners, impossible on Linux
                        // (PR #233 CI, 2/2). Restore blocking, as
                        // mux-core/src/browser.rs does after its accept.
                        let _ = stream.set_nonblocking(false);
                        stream
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let request: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                let id = request.get("id").cloned().unwrap_or(Value::Null);
                let reply = match request.get("cmd").and_then(Value::as_str) {
                    Some(cmd) => match answer(cmd, &request) {
                        Ok(data) => json!({ "id": id, "ok": true, "data": data }),
                        Err(error) => json!({ "id": id, "ok": false, "error": error }),
                    },
                    None => json!({ "id": id, "ok": false, "error": "bad request" }),
                };
                let _ = reader.into_inner().write_all(format!("{reply}\n").as_bytes());
            }
        });
        FakeDaemon { _listener: listener, dir, socket, stop }
    }

    #[cfg(unix)]
    impl Drop for FakeDaemon {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn resume_record() -> SessionRecord {
        SessionRecord {
            session_id: "sess-198".to_string(),
            cwd: Some("/tmp".to_string()),
            last_event: Some("Stop".to_string()),
            updated_at_ms: 0,
        }
    }

    fn resolved_via_login_shell() -> ResolvedClaude {
        ResolvedClaude {
            binary: "/opt/login/bin/claude".to_string(),
            path_env: Some("/opt/login/bin:/usr/bin".to_string()),
            source: "$SHELL -lc",
        }
    }

    /// A watch short enough to keep the suite quick.
    fn fast_resume_options() -> ResumeOptions {
        ResumeOptions { grace: Duration::from_millis(120), poll: Duration::from_millis(20) }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_claude_uses_an_executable_mtyx_claude_bin_override() {
        let dir = TempDir::new("override");
        executable(&dir.path().join("claude"), "#!/bin/sh\nexit 0\n");

        let claude =
            resolve_claude("/nonexistent/shell", Some(&dir.path().join("claude"))).unwrap();

        assert_eq!(claude.binary, dir.path().join("claude").display().to_string());
        assert_eq!(claude.source, "MTYX_CLAUDE_BIN");
        assert_eq!(claude.path_env, None, "a shell that cannot run leaves the daemon's PATH alone");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_claude_rejects_an_override_that_is_not_an_executable_file() {
        let dir = TempDir::new("override-bad");
        std::fs::write(dir.path().join("claude"), "#!/bin/sh\n").unwrap();
        let not_executable = dir.path().join("claude");
        let missing = dir.path().join("missing");

        assert_eq!(
            resolve_claude("/bin/sh", Some(&not_executable)),
            Err(ResolveError::NotExecutable(not_executable.display().to_string()))
        );
        assert_eq!(
            resolve_claude("/bin/sh", Some(&missing)),
            Err(ResolveError::NotExecutable(missing.display().to_string()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_claude_finds_claude_on_the_login_shell_path() {
        let login = TempDir::new("login-bin");
        executable(&login.path().join("claude"), "#!/bin/sh\nexit 0\n");
        std::fs::write(login.path().join("claude.txt"), "not executable\n").unwrap();
        let shell = fake_shell("login-shell", Some(login.path()), None);

        let claude =
            resolve_claude(&shell.path().join("shell").display().to_string(), None).unwrap();

        assert_eq!(claude.binary, login.path().join("claude").display().to_string());
        assert_eq!(
            claude.source, "$SHELL -lc",
            "the first probe found it; the interactive one never ran"
        );
        let path_env = claude.path_env.unwrap();
        assert!(path_env.starts_with(&login.path().display().to_string()), "{path_env}");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_claude_falls_back_to_the_interactive_login_shell() {
        // Version-manager init often lives only in .zshrc/.bashrc, which
        // `-lc` never reads: the interactive probe has to find it.
        let rc = TempDir::new("rc-bin");
        executable(&rc.path().join("claude"), "#!/bin/sh\nexit 0\n");
        let shell = fake_shell("rc-shell", None, Some(rc.path()));

        let claude =
            resolve_claude(&shell.path().join("shell").display().to_string(), None).unwrap();

        assert_eq!(claude.binary, rc.path().join("claude").display().to_string());
        assert_eq!(claude.source, "$SHELL -ilc");
        assert!(claude.path_env.unwrap().starts_with(&rc.path().display().to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_claude_reports_not_found_when_no_login_path_has_claude() {
        let shell = fake_shell("empty-shell", None, None);
        assert_eq!(
            resolve_claude(&shell.path().join("shell").display().to_string(), None),
            Err(ResolveError::NotFound)
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_claude_leaves_a_bare_claude_to_the_daemon_when_the_shell_cannot_run() {
        assert_eq!(
            resolve_claude("/nonexistent/shell", None).unwrap(),
            ResolvedClaude { binary: "claude".to_string(), path_env: None, source: "daemon PATH" }
        );
    }

    #[cfg(unix)]
    #[test]
    fn login_shell_probe_gives_up_on_a_shell_that_hangs() {
        let dir = TempDir::new("hanging-shell");
        executable(&dir.path().join("shell"), "#!/bin/sh\nexec sleep 30\n");

        let started = Instant::now();
        let path = login_shell_path(
            &dir.path().join("shell").display().to_string(),
            &["-l", "-c"],
            Duration::from_millis(300),
        );

        assert_eq!(path, None);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the probe must give up at its timeout, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn parse_probe_path_takes_the_path_after_the_marker_and_skips_profile_noise() {
        let stdout = "Welcome!\nPATH=/not/the/one\n__MTYX_CLAUDE_PATH__\nHOME=/home/u\nPATH=/a/bin:/usr/bin\nSHELL=/bin/zsh\n";
        assert_eq!(parse_probe_path(stdout).as_deref(), Some("/a/bin:/usr/bin"));
        assert_eq!(
            parse_probe_path("__MTYX_CLAUDE_PATH__\nHOME=/home/u\n"),
            None,
            "no PATH line is no answer"
        );
        assert_eq!(parse_probe_path("PATH=/a/bin\n"), None, "no marker: the script never ran");
        assert_eq!(
            parse_probe_path("__MTYX_CLAUDE_PATH__\nPATH=\n"),
            None,
            "an empty PATH is no answer"
        );
    }

    #[test]
    fn last_output_tail_keeps_the_last_few_non_blank_lines() {
        let screen = "line 1   \n\n   line 2   \nline 3\nline 4\nline 5\n   \n";
        assert_eq!(
            last_output_tail(screen).unwrap(),
            "  │ line 2\n  │ line 3\n  │ line 4\n  │ line 5\n",
            "only the last KEEP lines, trimmed, blanks dropped"
        );
        assert_eq!(last_output_tail("   \n\n"), None);
    }

    #[cfg(unix)]
    #[test]
    fn resume_spawns_the_resolved_claude_with_the_login_path_and_returns_the_surface() {
        let _guard = ENV_LOCK.lock().unwrap();
        let new_tab_params = Arc::new(Mutex::new(None::<Value>));
        let seen = Arc::clone(&new_tab_params);
        let daemon = fake_daemon(move |cmd, params| match cmd {
            "new-tab" => {
                *seen.lock().unwrap() = Some(params.clone());
                Ok(json!({ "surface": 7 }))
            }
            "read-screen" => Ok(json!({ "text": "Claude Code v2  resuming sess-198" })),
            other => Err(format!("unexpected command {other}")),
        });
        std::env::set_var("MTYX_MUX_SOCKET", &daemon.socket);

        let surface =
            resume(&resume_record(), &resolved_via_login_shell(), &fast_resume_options()).unwrap();

        std::env::remove_var("MTYX_MUX_SOCKET");
        assert_eq!(surface, 7);
        let params = new_tab_params.lock().unwrap().clone().unwrap();
        assert_eq!(params["command"], json!(["/opt/login/bin/claude", "--resume", "sess-198"]));
        assert_eq!(params["cwd"], json!("/tmp"));
        assert_eq!(
            params["env"]["PATH"],
            json!("/opt/login/bin:/usr/bin"),
            "the login shell's PATH must travel with the spawn"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resume_reports_a_pane_whose_claude_exits_inside_the_grace_window() {
        let _guard = ENV_LOCK.lock().unwrap();
        let screens = std::sync::atomic::AtomicUsize::new(0);
        let daemon = fake_daemon(move |cmd, _| match cmd {
            "new-tab" => Ok(json!({ "surface": 7 })),
            "read-screen" if screens.fetch_add(1, Ordering::SeqCst) == 0 => Ok(json!({
                "text": "\n   Error: No conversation found with session ID sess-198.\n\n"
            })),
            "read-screen" => Err("unknown surface 7".to_string()),
            other => Err(format!("unexpected command {other}")),
        });
        std::env::set_var("MTYX_MUX_SOCKET", &daemon.socket);

        let message = resume(&resume_record(), &resolved_via_login_shell(), &fast_resume_options())
            .unwrap_err();

        std::env::remove_var("MTYX_MUX_SOCKET");
        assert!(message.contains("pane 7 was closed"), "{message}");
        assert!(message.contains("claude exited instead of starting a session"), "{message}");
        assert!(
            message.contains("(/opt/login/bin/claude via $SHELL -lc)"),
            "the diagnostic must name the binary it ran and how it was found: {message}"
        );
        assert!(
            message.ends_with("  │ Error: No conversation found with session ID sess-198.\n"),
            "the pane's last output must be quoted: {message}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resume_says_so_when_the_exited_pane_left_no_output() {
        let _guard = ENV_LOCK.lock().unwrap();
        let daemon = fake_daemon(|cmd, _| match cmd {
            "new-tab" => Ok(json!({ "surface": 7 })),
            _ => Err("unknown surface 7".to_string()),
        });
        std::env::set_var("MTYX_MUX_SOCKET", &daemon.socket);

        let message = resume(&resume_record(), &resolved_via_login_shell(), &fast_resume_options())
            .unwrap_err();

        std::env::remove_var("MTYX_MUX_SOCKET");
        assert!(message.ends_with(" (no output was captured)."), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn resume_reports_the_daemon_error_when_the_spawn_fails() {
        let _guard = ENV_LOCK.lock().unwrap();
        let daemon = fake_daemon(|_, _| {
            Err("spawning pty child: claude --resume sess-198: No such file or directory (os error 2)".to_string())
        });
        std::env::set_var("MTYX_MUX_SOCKET", &daemon.socket);
        let claude =
            ResolvedClaude { binary: "claude".to_string(), path_env: None, source: "daemon PATH" };

        let message = resume(&resume_record(), &claude, &fast_resume_options()).unwrap_err();

        std::env::remove_var("MTYX_MUX_SOCKET");
        assert!(
            message.starts_with("the daemon could not start claude --resume sess-198 (claude via daemon PATH): spawning pty child:"),
            "{message}"
        );
        assert!(
            message.ends_with("No such file or directory (os error 2)"),
            "the daemon's own cause must survive: {message}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resume_reports_an_unreachable_daemon() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::set_var("MTYX_MUX_SOCKET", temp_state_dir("no-daemon").join("missing.sock"));
        let claude =
            ResolvedClaude { binary: "claude".to_string(), path_env: None, source: "daemon PATH" };

        let message = resume(&resume_record(), &claude, &fast_resume_options()).unwrap_err();

        std::env::remove_var("MTYX_MUX_SOCKET");
        assert!(
            message.starts_with("failed to create a pane for claude --resume sess-198"),
            "{message}"
        );
        assert!(message.contains("no mtyx daemon answered at"), "{message}");
        assert!(message.ends_with("(is a session running?)"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn resume_watch_ignores_failures_that_are_not_an_exit() {
        // `read-screen` failing for a reason other than a reaped surface is
        // no evidence of an exit: the resume stays a success.
        let _guard = ENV_LOCK.lock().unwrap();
        let daemon = fake_daemon(|cmd, _| match cmd {
            "new-tab" => Ok(json!({ "surface": 9 })),
            _ => Err("not a pty surface".to_string()),
        });
        std::env::set_var("MTYX_MUX_SOCKET", &daemon.socket);

        let surface =
            resume(&resume_record(), &resolved_via_login_shell(), &fast_resume_options()).unwrap();

        std::env::remove_var("MTYX_MUX_SOCKET");
        assert_eq!(surface, 9);
    }
}
