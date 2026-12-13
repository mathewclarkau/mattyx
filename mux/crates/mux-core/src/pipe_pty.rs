//! PTY-free surface transport for structural tests (issue #215).
//!
//! mux-core's structural, layout and persistence tests only need a
//! `Surface` to exist in the tree, resize, remember its spawn provenance
//! (argv/env/cwd) and die on demand. Giving each of them a kernel PTY plus
//! a real child process buys nothing those tests assert on, and on a loaded
//! runner the extra `openpty` calls exhaust `/dev/pts` — the failure then
//! reads like a product bug ("opening local pty (check /dev/ptmx and
//! devpts mount)") rather than a test-infrastructure limit.
//!
//! [`PipeTransport`] is the alternative: an in-memory implementation of the
//! same `portable_pty` traits the surface already consumes
//! (`MasterPty`/`SlavePty`/`Child`/`ChildKiller` — the trick
//! `remote_pty.rs` uses for SSH-backed panes). A surface spawned on it runs
//! the *unchanged* `Surface::spawn` path — reader thread, VT, attach taps,
//! resize, the OSC notification/7501 watchers — with no kernel pty and no
//! child process:
//!
//! - child *output* is whatever the test feeds with [`PipePty::feed`];
//! - *input* the surface writes (`write_bytes`, VT query responses) is
//!   recorded for the test to read back ([`PipePty::written`]);
//! - the child *exits* when the test says so ([`PipePty::exit`]), driving
//!   the same EOF → `SurfaceExited` path a real child exit takes;
//! - a spawn that could not happen (`argv[0]` not found, cwd missing) is
//!   refused the way the kernel refuses it, so failure-path layout tests
//!   keep their meaning.
//!
//! Production code never sets [`SurfaceOptions::transport`], so none of
//! this is reachable outside tests. Use one [`PipeTransport`] per `Mux`:
//! surfaces are addressed by [`SurfaceId`], and every `Mux` numbers its
//! surfaces from 1.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use portable_pty::{
    Child, ChildKiller, CommandBuilder, ExitStatus, MasterPty, PtyPair, PtySize, SlavePty,
};

use crate::{PtyTransport, SurfaceId, SurfaceOptions};

/// A PTY-free [`PtyTransport`](crate::PtyTransport): every pty pair it
/// opens is a pair of in-memory channels with no child process behind it.
///
/// ```
/// use mux_core::{Mux, PipeTransport, SurfaceOptions};
///
/// let pipes = PipeTransport::new();
/// let mux = Mux::new("session", pipes.options(SurfaceOptions::default()));
/// let surface = mux.new_workspace(None, None).unwrap();
/// pipes.pipe(surface.id).unwrap().feed(b"hello\r\n");
/// ```
#[derive(Debug, Clone, Default)]
pub struct PipeTransport {
    /// Every pty pair handed to a spawn, by the surface id the spawn
    /// announced in its `MTYX_MUX_SURFACE` env entry.
    surfaces: Arc<Mutex<HashMap<SurfaceId, Arc<PipeShared>>>>,
}

impl PipeTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// `base`, with this transport plugged in: the `SurfaceOptions` for a
    /// `Mux` whose surfaces spawn without a kernel pty.
    pub fn options(&self, base: SurfaceOptions) -> SurfaceOptions {
        SurfaceOptions { transport: Some(Arc::new(self.clone())), ..base }
    }

    /// The pipe behind `surface`, once that surface has spawned (`None`
    /// for an id this transport never opened — or not yet, if the spawn is
    /// still in flight on another thread).
    pub fn pipe(&self, surface: SurfaceId) -> Option<PipePty> {
        self.surfaces.lock().unwrap().get(&surface).map(|shared| PipePty { shared: shared.clone() })
    }

    /// Every surface this transport has opened a pair for, ascending.
    pub fn surface_ids(&self) -> Vec<SurfaceId> {
        let mut ids: Vec<SurfaceId> = self.surfaces.lock().unwrap().keys().copied().collect();
        ids.sort_unstable();
        ids
    }
}

impl PtyTransport for PipeTransport {
    fn open(&self, size: PtySize) -> anyhow::Result<PtyPair> {
        let (output_tx, output_rx) = mpsc::channel();
        let (exit_tx, exit_rx) = mpsc::channel();
        let shared = Arc::new(PipeShared {
            size: Mutex::new(size),
            output_tx: Mutex::new(Some(output_tx)),
            output_rx: Mutex::new(Some(output_rx)),
            input: Mutex::new(Vec::new()),
            exit_tx: Mutex::new(Some(exit_tx)),
            exit_rx: Mutex::new(Some(exit_rx)),
            status: Mutex::new(None),
            spawn: Mutex::new(None),
        });
        Ok(PtyPair {
            slave: Box::new(PipeSlave { registry: self.surfaces.clone(), shared: shared.clone() }),
            master: Box::new(PipeMaster { shared }),
        })
    }
}

/// What a spawn on a [`PipeTransport`] asked for, recorded from the
/// `CommandBuilder` the surface built — the same argv/env/cwd a real child
/// would have run with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeSpawn {
    /// `argv[0..]`, or `None` for the default login shell.
    pub argv: Option<Vec<String>>,
    /// The env entries the surface set explicitly (TERM, `MTYX_MUX_SURFACE`,
    /// the options' `extra_env`, …), in `CommandBuilder` order.
    pub env: Vec<(String, String)>,
    /// The working directory the child would start in.
    pub cwd: Option<String>,
}

impl PipeSpawn {
    fn recorded(cmd: &CommandBuilder) -> Self {
        let argv = if cmd.is_default_prog() {
            None
        } else {
            Some(cmd.get_argv().iter().map(|a| a.to_string_lossy().into_owned()).collect())
        };
        PipeSpawn {
            argv,
            env: cmd.iter_extra_env_as_str().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            cwd: cmd.get_cwd().map(|c| c.to_string_lossy().into_owned()),
        }
    }

    /// The recorded value of `key`.
    pub fn env(&self, key: &str) -> Option<&str> {
        self.env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

/// Test-side handle on one surface's pipe: feed it output, read back what
/// the surface wrote, and end the "child" on demand.
#[derive(Debug, Clone)]
pub struct PipePty {
    shared: Arc<PipeShared>,
}

impl PipePty {
    /// Output the surface's reader thread will apply to the VT, exactly as
    /// if a child had written it. Ignored once the child has exited.
    pub fn feed(&self, bytes: &[u8]) {
        if let Some(tx) = self.shared.output_tx.lock().unwrap().as_ref() {
            let _ = tx.send(bytes.to_vec());
        }
    }

    /// Everything the surface has written toward the child (`write_bytes`,
    /// VT query responses), in write order.
    pub fn written(&self) -> Vec<u8> {
        self.shared.input.lock().unwrap().clone()
    }

    /// [`Self::written`], leaving the record empty for the next assertion.
    pub fn take_written(&self) -> Vec<u8> {
        std::mem::take(&mut *self.shared.input.lock().unwrap())
    }

    /// What this surface asked to spawn, once it has spawned.
    pub fn spawn(&self) -> Option<PipeSpawn> {
        self.shared.spawn.lock().unwrap().clone()
    }

    /// The cell geometry last applied to the pty, `(cols, rows)`.
    pub fn size(&self) -> (u16, u16) {
        let size = *self.shared.size.lock().unwrap();
        (size.cols, size.rows)
    }

    /// Whether the child has exited (by [`Self::exit`] or a surface kill).
    pub fn exited(&self) -> bool {
        self.shared.status.lock().unwrap().is_some()
    }

    /// The child exits with `code`: its output ends (the surface's reader
    /// sees EOF and marks it dead) and its reaper's `wait` returns, so the
    /// mux reaps the surface and emits `SurfaceExited` exactly as for a
    /// real child that exited.
    pub fn exit(&self, code: u32) {
        self.shared.terminate(ExitStatus::with_exit_code(code));
    }
}

/// State shared by the master, slave, child and killer of one pair.
#[derive(Debug)]
struct PipeShared {
    size: Mutex<PtySize>,
    /// Child → surface output. Dropped when the child exits, which the
    /// reader thread observes as EOF.
    output_tx: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    output_rx: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    /// Surface → child input, in write order.
    input: Mutex<Vec<u8>>,
    /// Released when the child exits; `Child::wait` blocks on the receiver.
    exit_tx: Mutex<Option<mpsc::Sender<()>>>,
    exit_rx: Mutex<Option<mpsc::Receiver<()>>>,
    status: Mutex<Option<ExitStatus>>,
    spawn: Mutex<Option<PipeSpawn>>,
}

impl PipeShared {
    fn terminate(&self, status: ExitStatus) {
        *self.status.lock().unwrap() = Some(status);
        self.output_tx.lock().unwrap().take();
        self.exit_tx.lock().unwrap().take();
    }
}

/// The surface id a spawn announces to its child (the hook-script
/// contract `Surface::spawn` always sets), which is how the transport
/// files each pair under the surface that opened it.
fn surface_id_of(cmd: &CommandBuilder) -> Option<SurfaceId> {
    cmd.get_env("MTYX_MUX_SURFACE").and_then(|v| v.to_str()).and_then(|s| s.parse().ok())
}

struct PipeSlave {
    registry: Arc<Mutex<HashMap<SurfaceId, Arc<PipeShared>>>>,
    shared: Arc<PipeShared>,
}

impl std::fmt::Debug for PipeSlave {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipeSlave").finish_non_exhaustive()
    }
}

impl SlavePty for PipeSlave {
    /// Records the spawn instead of running it. Refuses what a kernel
    /// spawn would refuse — a missing executable or cwd — so a layout
    /// `apply` failure is still a failure here.
    fn spawn_command(&self, cmd: CommandBuilder) -> anyhow::Result<Box<dyn Child + Send + Sync>> {
        check_spawnable(&cmd)?;
        let exit_rx = self
            .shared
            .exit_rx
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| anyhow::anyhow!("pipe pty already has a child"))?;
        *self.shared.spawn.lock().unwrap() = Some(PipeSpawn::recorded(&cmd));
        if let Some(id) = surface_id_of(&cmd) {
            self.registry.lock().unwrap().insert(id, self.shared.clone());
        }
        Ok(Box::new(PipeChild { shared: self.shared.clone(), exit_rx: Mutex::new(exit_rx) }))
    }
}

struct PipeMaster {
    shared: Arc<PipeShared>,
}

impl std::fmt::Debug for PipeMaster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipeMaster").finish_non_exhaustive()
    }
}

impl MasterPty for PipeMaster {
    fn resize(&self, size: PtySize) -> anyhow::Result<()> {
        *self.shared.size.lock().unwrap() = size;
        Ok(())
    }

    fn get_size(&self) -> anyhow::Result<PtySize> {
        Ok(*self.shared.size.lock().unwrap())
    }

    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn Read + Send>> {
        let rx = self
            .shared
            .output_rx
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| anyhow::anyhow!("pipe pty reader already taken"))?;
        Ok(Box::new(PipeReader { rx, buf: Vec::new(), pos: 0 }))
    }

    fn take_writer(&self) -> anyhow::Result<Box<dyn Write + Send>> {
        Ok(Box::new(PipeWriter { shared: self.shared.clone() }))
    }

    // No process group, fd or tty name: there is no kernel pty. Every
    // caller treats `None` as "not applicable" (same as a remote pty).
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

#[derive(Debug)]
struct PipeChild {
    shared: Arc<PipeShared>,
    /// Behind a mutex: `Receiver` is `Send` but not `Sync`, and a
    /// `Box<dyn Child + Send + Sync>` needs both.
    exit_rx: Mutex<mpsc::Receiver<()>>,
}

impl Child for PipeChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match self.exit_rx.lock().unwrap().try_recv() {
            Ok(()) | Err(mpsc::TryRecvError::Disconnected) => Ok(Some(self.exit_status())),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
        }
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        // `terminate` records the status before it releases this channel,
        // so the status is always set once `recv` returns.
        let _ = self.exit_rx.lock().unwrap().recv();
        Ok(self.exit_status())
    }

    // A pipe surface has no pid for /proc walks or tree kills.
    fn process_id(&self) -> Option<u32> {
        None
    }

    // Likewise no OS handle on Windows — the pipe child is not an OS process.
    #[cfg(windows)]
    fn as_raw_handle(&self) -> Option<*mut std::ffi::c_void> {
        None
    }
}

impl PipeChild {
    fn exit_status(&self) -> ExitStatus {
        self.shared.status.lock().unwrap().clone().unwrap_or_else(|| ExitStatus::with_exit_code(0))
    }
}

impl ChildKiller for PipeChild {
    fn kill(&mut self) -> io::Result<()> {
        self.shared.terminate(ExitStatus::with_signal("SIGKILL"));
        Ok(())
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(PipeKiller { shared: self.shared.clone() })
    }
}

#[derive(Debug)]
struct PipeKiller {
    shared: Arc<PipeShared>,
}

impl ChildKiller for PipeKiller {
    fn kill(&mut self) -> io::Result<()> {
        self.shared.terminate(ExitStatus::with_signal("SIGKILL"));
        Ok(())
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(PipeKiller { shared: self.shared.clone() })
    }
}

/// Child → surface bytes, one channel message per `read`.
struct PipeReader {
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        // Nothing to fill: consume nothing (an empty message must never be
        // mistaken for, or turn into, EOF).
        if out.is_empty() {
            return Ok(0);
        }
        if self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(bytes) => {
                    self.buf = bytes;
                    self.pos = 0;
                }
                // The child exited (or was killed): EOF, exactly like a
                // closed pty master.
                Err(_) => return Ok(0),
            }
        }
        let n = (self.buf.len() - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

struct PipeWriter {
    shared: Arc<PipeShared>,
}

impl Write for PipeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut input = self.shared.input.lock().unwrap();
        if self.shared.status.lock().unwrap().is_some() {
            // A kernel master refuses writes once its child is gone (EIO).
            return Err(io::Error::new(io::ErrorKind::NotConnected, "pipe pty child has exited"));
        }
        input.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Mirror the two refusals a kernel spawn makes before `exec`: `argv[0]`
/// cannot be found (`ENOENT`) and the cwd does not exist (`chdir` →
/// `ENOENT`). Error text matches what portable-pty surfaces for the same
/// mistakes on Linux.
fn check_spawnable(cmd: &CommandBuilder) -> anyhow::Result<()> {
    const ENOENT: &str = "No such file or directory (os error 2)";
    if !cmd.is_default_prog() {
        if let Some(program) = cmd.get_argv().first() {
            if resolve_program(Path::new(program)).is_none() {
                anyhow::bail!("{ENOENT}");
            }
        }
    }
    if let Some(cwd) = cmd.get_cwd() {
        if !Path::new(cwd).is_dir() {
            anyhow::bail!("{ENOENT}");
        }
    }
    Ok(())
}

/// `execvp`-style lookup: a program with a path separator must be an
/// executable file; a bare name is searched for along `PATH`.
fn resolve_program(program: &Path) -> Option<PathBuf> {
    fn is_executable(path: &Path) -> bool {
        let Ok(metadata) = std::fs::metadata(path) else {
            return false;
        };
        if !metadata.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    }

    if program.components().count() > 1 {
        return is_executable(program).then(|| program.to_path_buf());
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).map(|dir| dir.join(program)).find(|path| is_executable(path))
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::{Mux, MuxEvent};

    fn wait_for(mut f: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        f()
    }

    /// The surface is addressable by id, remembers its spawn, streams fed
    /// output into the VT and records what was written to the child.
    #[test]
    fn pipe_surface_streams_output_input_and_records_spawn() {
        let pipes = PipeTransport::new();
        let mux = Mux::new(
            "pipe-stream",
            pipes.options(SurfaceOptions {
                cwd: Some("/tmp".to_string()),
                extra_env: vec![("MTYX_MUX_SOCKET".to_string(), "/tmp/x.sock".to_string())],
                ..Default::default()
            }),
        );
        let surface = mux.new_workspace(None, Some((90, 30))).unwrap();
        assert_eq!(pipes.surface_ids(), vec![surface.id]);
        let pipe = pipes.pipe(surface.id).expect("spawn registered its surface id");

        // Spawn provenance, as a real child would have seen it.
        let spawn = pipe.spawn().expect("spawn recorded");
        assert_eq!(spawn.argv, None, "no command = the default login shell");
        assert_eq!(spawn.cwd.as_deref(), Some("/tmp"));
        assert_eq!(spawn.env("MTYX_MUX_SOCKET"), Some("/tmp/x.sock"));
        assert_eq!(spawn.env("MTYX_MUX_SURFACE"), Some(surface.id.to_string().as_str()));
        assert_eq!(spawn.env("TERM"), Some("xterm-256color"));

        // Geometry is honoured at spawn and follows resizes.
        assert_eq!(pipe.size(), (90, 30));
        assert!(surface.resize(100, 40));
        assert_eq!(pipe.size(), (100, 40));
        assert_eq!(surface.size(), (100, 40));

        // Fed output lands on the screen; input is written back verbatim.
        assert!(surface.child_pid().is_none(), "a pipe surface owns no process");
        pipe.feed(b"hello-from-child\r\n");
        assert!(wait_for(
            || surface
                .with_terminal(|t| t.plain_text().unwrap().contains("hello-from-child"))
                .unwrap(),
            Duration::from_secs(5)
        ));
        surface.write_bytes(b"to-child\n").unwrap();
        assert_eq!(pipe.written(), b"to-child\n");
        assert_eq!(pipe.take_written(), b"to-child\n");
        assert!(pipe.written().is_empty());
    }

    /// A child exit is EOF for the reader and a return for the reaper, so
    /// the mux reaps the surface and emits `SurfaceExited` — the lifecycle
    /// a real exiting child drives.
    #[test]
    fn pipe_child_exit_reaps_surface_and_emits_event() {
        let pipes = PipeTransport::new();
        let mux = Mux::new("pipe-exit", pipes.options(SurfaceOptions::default()));
        let events = mux.subscribe();
        let surface = mux.new_workspace(None, None).unwrap();
        assert!(!surface.is_dead());

        pipes.pipe(surface.id).unwrap().exit(0);
        assert!(wait_for(|| surface.is_dead(), Duration::from_secs(5)), "surface never went dead");
        assert!(wait_for(|| mux.with_state(|s| s.workspaces.is_empty()), Duration::from_secs(5)));
        assert!(events
            .try_iter()
            .any(|e| matches!(e, MuxEvent::SurfaceExited(id) if id == surface.id)));
        assert!(pipes.pipe(surface.id).unwrap().exited());
        // Writes after exit fail, as they do on a master whose child is gone.
        assert!(surface.write_bytes(b"late\n").is_err());
    }

    /// Closing the surface kills the fake child: its reaper returns instead
    /// of blocking forever, and nothing is left to feed.
    #[test]
    fn closing_surface_terminates_pipe_child() {
        let pipes = PipeTransport::new();
        let mux = Mux::new("pipe-close", pipes.options(SurfaceOptions::default()));
        let surface = mux.new_workspace(None, None).unwrap();
        let pipe = pipes.pipe(surface.id).unwrap();
        assert!(!pipe.exited());
        mux.close_surface(surface.id);
        assert!(pipe.exited());
        assert!(wait_for(|| surface.is_dead(), Duration::from_secs(5)));
    }

    /// A spawn the kernel would refuse is refused here too, so layout
    /// failure paths stay failures without a pty.
    #[test]
    fn pipe_spawn_refuses_missing_executable_and_cwd() {
        let pipes = PipeTransport::new();
        let missing_exe = Mux::new(
            "pipe-missing-exe",
            pipes.options(SurfaceOptions {
                command: Some(vec!["/nonexistent/mtyx-pipe-test".to_string()]),
                ..Default::default()
            }),
        );
        // `{:#}` is anyhow's full-chain form: "spawning pty child: …: <cause>".
        let err = missing_exe.new_workspace(None, None).expect_err("missing executable");
        assert!(format!("{err:#}").contains("No such file or directory"), "{err:#}");

        let missing_cwd = Mux::new(
            "pipe-missing-cwd",
            pipes.options(SurfaceOptions {
                cwd: Some("/nonexistent/dir".to_string()),
                ..Default::default()
            }),
        );
        let err = missing_cwd.new_workspace(None, None).expect_err("missing cwd");
        assert!(format!("{err:#}").contains("No such file or directory"), "{err:#}");
        assert!(pipes.surface_ids().is_empty(), "a refused spawn registers nothing");
    }

    /// The point of the module (issue #215): spawning surfaces this way
    /// opens no `/dev/pts` entry at all.
    #[test]
    #[cfg(target_os = "linux")]
    fn pipe_surfaces_open_no_kernel_pty() {
        // Isolate `/proc/self/fd` from sibling tests opening/closing real PTYs
        // concurrently in the multi-threaded unit-test runner.
        if std::env::var_os("MTYX_ISOLATED_FD_CHECK").is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .env("MTYX_ISOLATED_FD_CHECK", "1")
                .args(["--exact", "pipe_pty::tests::pipe_surfaces_open_no_kernel_pty"])
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "isolated /proc/self/fd check failed");
            return;
        }

        fn kernel_ptys() -> usize {
            std::fs::read_dir("/proc/self/fd")
                .into_iter()
                .flatten()
                .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
                .filter(|target| target.to_string_lossy().starts_with("/dev/pts/"))
                .count()
        }

        let pipes = PipeTransport::new();
        let mux = Mux::new("pipe-no-pty", pipes.options(SurfaceOptions::default()));
        let before = kernel_ptys();
        let first = mux.new_workspace(None, None).unwrap();
        let pane = mux.with_state(|s| s.pane_of(first.id).unwrap());
        mux.split(pane, crate::SplitDir::Right, None).unwrap();
        mux.new_tab(Some(pane), None, None).unwrap();
        assert_eq!(pipes.surface_ids().len(), 3);
        assert_eq!(kernel_ptys(), before, "pipe surfaces must not hold /dev/pts fds");
    }
}
