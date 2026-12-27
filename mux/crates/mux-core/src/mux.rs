//! The multiplexer: owns the session [`State`] and every surface runtime,
//! and broadcasts [`MuxEvent`]s to subscribed frontends.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

/// Per-subscriber bounded queue capacity for [`Mux::subscribe`] so a stalled
/// frontend or socket client cannot cause unbounded heap growth in [`Mux::emit`].
pub const SUBSCRIBER_QUEUE_CAPACITY: usize = 4096;

use crate::agent_detect::{AgentPattern, Detection, DetectionSettings};
use crate::browser::{self, BrowserBootstrap, BrowserRuntime};
use crate::model::{IconName, Node, Pane, Screen, State, Workspace};
use crate::surface::{
    AgentReport, AgentState, AgentStateSource, DefaultColors, SpawnOverrides, Surface,
    SurfaceOptions,
};
use crate::{PaneId, Rgb, ScreenId, SplitDir, SurfaceId, WorkspaceId};

/// Events pushed to subscribed frontends.
#[derive(Debug, Clone)]
pub enum MuxEvent {
    /// New output arrived in a surface (coalesced; cleared when rendered).
    SurfaceOutput(SurfaceId),
    /// A surface's runtime changed size.
    SurfaceResized {
        surface: SurfaceId,
        cols: u16,
        rows: u16,
    },
    /// A surface's child exited. The mux has already reaped it from the
    /// tree (a tree-changed follows) by the time this arrives.
    SurfaceExited(SurfaceId),
    TitleChanged(SurfaceId),
    Bell(SurfaceId),
    Status(String),
    /// A frontend should reload its local mux configuration and redraw.
    ConfigReloadRequested,
    /// A frontend should set its host terminal window title. Empty clears it.
    WindowTitleRequested(String),
    /// A PTY surface viewport moved within its scrollback.
    ScrollChanged {
        surface: SurfaceId,
        offset: u64,
        at_bottom: bool,
    },
    /// The workspace/screen/pane/tab tree changed (from any frontend or
    /// the control socket).
    TreeChanged,
    /// Every workspace is gone.
    Empty,
    /// A surface's reported agent state changed (see `report-agent`).
    AgentStateChanged {
        surface: SurfaceId,
        previous: Option<AgentState>,
        report: AgentReport,
    },
    /// A surface's pty output contained an OSC 9 / OSC 777 / kitty desktop
    /// notification. Distinct from the mux's own (unimplemented) notify
    /// inbox in `spec/commands.md`/`events.md` - this is a raw, ephemeral
    /// signal from the pane's own output, not a stored, dismissible
    /// notification record.
    OscNotification {
        surface: SurfaceId,
        title: String,
        body: String,
    },
    /// A manual flash was triggered for a workspace (e.g. via the
    /// `trigger-flash` command), for frontends to render a transient
    /// visual pulse. `surface` is advisory context about which surface
    /// triggered it, if any — not validated.
    Flash {
        workspace: WorkspaceId,
        surface: Option<SurfaceId>,
    },
    /// A child PTY wrote text to the host clipboard via OSC 52 (`\x1b]52;c;<b64>...`).
    ClipboardStore {
        surface: SurfaceId,
        text: String,
    },
}

/// A subscriber's running count of the [`MuxEvent`]s [`Mux::emit`] could not
/// queue for it (issue #195). The queue stays bounded — a full queue still
/// drops the event rather than block the emitter (issue #95) — but the loss
/// is no longer silent: it is counted here, summed into [`Mux::dropped_events`]
/// (the `identify` reply's `dropped_events`), and the subscriber itself is
/// told with a one-shot [`MuxEvent::Status`] as soon as it drains.
#[derive(Clone, Debug, Default)]
pub struct DropCounter(Arc<AtomicU64>);

impl DropCounter {
    /// Events dropped for this subscriber since it subscribed (never reset).
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// One subscribed frontend: its bounded sender plus what [`Mux::emit`] could
/// not deliver to it (issue #195). Guarded by `Mux::subscribers`.
struct Subscriber {
    tx: SyncSender<MuxEvent>,
    /// Lifetime drop count, shared with the subscriber's [`DropCounter`].
    dropped: Arc<AtomicU64>,
    /// Drops recorded since the subscriber was last told — the number the
    /// next warning carries. Non-zero means a warning is still owed.
    unreported: u64,
    /// The current stall has been logged (to stderr) and no event has been
    /// delivered since: one log line per stall, however long it runs or
    /// however many times a one-slot recovery is immediately refilled.
    stalled: bool,
}

/// What one [`Mux::emit`] did for one [`Subscriber`].
enum Delivery {
    /// Queued (after any warning the subscriber was owed).
    Queued,
    /// Queue full: counted as a drop. The subscriber is kept (issue #95).
    Dropped,
    /// Receiver gone: the subscriber is removed.
    Gone,
}

impl Subscriber {
    fn deliver(&mut self, event: &MuxEvent) -> Delivery {
        // A subscriber that overflowed is told at the first send with room
        // to spare: the warning could not be queued when the drop happened,
        // because the queue was full by definition. It goes ahead of this
        // event, so the subscriber learns of the gap before anything that
        // came after it.
        if self.unreported > 0 {
            match self.tx.try_send(MuxEvent::Status(self.warning())) {
                Ok(()) => self.unreported = 0,
                // Still full: the warning stays owed and this event is
                // counted below like any other drop.
                Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Disconnected(_)) => return Delivery::Gone,
            }
        }
        match self.tx.try_send(event.clone()) {
            Ok(()) => {
                // Told and receiving again: the next drop is a new stall.
                if self.unreported == 0 {
                    self.stalled = false;
                }
                Delivery::Queued
            }
            Err(TrySendError::Full(_)) => {
                let total = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                self.unreported += 1;
                if !self.stalled {
                    self.stalled = true;
                    // A stalled subscriber only hears about this once it
                    // drains; stderr is where a headless daemon shows it now.
                    eprintln!(
                        "mtyx: subscriber queue full ({SUBSCRIBER_QUEUE_CAPACITY} events pending); \
                         dropping events for a stalled subscriber ({total} dropped so far)"
                    );
                }
                Delivery::Dropped
            }
            Err(TrySendError::Disconnected(_)) => Delivery::Gone,
        }
    }

    /// The one-shot warning a drained subscriber receives ahead of the next
    /// event (see [`Subscriber::deliver`]).
    fn warning(&self) -> String {
        format!(
            "subscriber queue overflow: {} events dropped; state may be stale, re-sync (list-workspaces)",
            self.unreported
        )
    }
}

/// One surviving worktree child of a workspace close (issue #100): a
/// workspace whose panes live under a worktree the closed workspace's
/// panes created/own (see [`Mux::worktree_children`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeChild {
    pub workspace: WorkspaceId,
    pub name: String,
    /// Path of the parent-pane worktree the child lives under.
    pub worktree_path: String,
    /// Branch of that worktree (from the owning pane's record).
    pub worktree_branch: Option<String>,
    /// Some pane in the child workspace has a live agent report
    /// (`working`/`blocked`). Best-effort, purely informational - agent
    /// state is whatever hooks/sockets last reported (issue #100).
    pub running_agent: bool,
}

/// What a guarded workspace close did (issue #100).
#[derive(Debug, Clone, Default)]
pub struct CloseWorkspaceReport {
    /// Workspaces closed by the call: the target first, then any
    /// worktree children a `--group` close took with it.
    pub closed: Vec<(WorkspaceId, String)>,
    /// Worktree children that survived because `group` was not set.
    pub survivors: Vec<WorktreeChild>,
}

/// A pane PTY's running process-tree child (issue #85).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadinessChild {
    pub pid: u32,
    /// `/proc/<pid>/comm` (argv0 basename, 15-char kernel limit).
    pub comm: String,
}

/// Issue #85: read-only post-spawn health of one surface. `ready` is
/// derived by the caller as `prompt_seen && child.is_some()` so the
/// two halves stay separately inspectable in the JSON response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SurfaceReadiness {
    /// The pane's visible screen shows a recognised prompt, or an agent
    /// was detected in it.
    pub prompt_seen: bool,
    /// The running process-tree child (shell, or the spawned command).
    pub child: Option<ReadinessChild>,
}

impl SurfaceReadiness {
    /// Both halves observed: the shell/agent prompt is up AND a child
    /// process is actually running.
    pub fn is_ready(&self) -> bool {
        self.prompt_seen && self.child.is_some()
    }
}

/// Issue #85 shell-prompt fallback for [`Mux::surface_readiness`].
///
/// [`crate::agent_state_classify`]'s generic idle markers are `"$ "`,
/// `"# "`, `"% "`, `"❯ "`, `"λ "` — all ending in a space. The VT
/// plain formatter runs with `trim: true` (`Terminal::plain_text`), so a
/// real prompt sitting at the end of its line (`"$ "` with the cursor
/// after it) reads back as `"$"` and every marker misses. This checks
/// the last non-blank line's right-trimmed form for a trailing prompt
/// token instead, which survives the trim. Deliberately conservative:
/// only well-known prompt terminators count, so ordinary output (e.g. a
/// line ending in `"3"`) is not mistaken for a prompt.
///
/// A trailing `>` is also accepted: it is the prompt terminator for
/// cmd.exe, PowerShell and pwsh (`PS C:\>`, `cmd> `), and bash's PS2
/// continuation prompt. Applied unconditionally (not cfg-gated) so a
/// Windows-pane screen read on any host and a bash continuation both
/// resolve to `prompt_seen`. Trade-off: a command whose last output
/// line happens to end in `>` (e.g. `echo a->b`) reads as a prompt.
/// Accepted, same conservative single-line rule as today — the only
/// fully-robust fix would be a PTY-level prompt marker, out of scope here.
fn screen_shows_shell_prompt(text: &str) -> bool {
    let Some(last) = text.lines().rev().find(|line| !line.trim().is_empty()) else {
        return false;
    };
    let line = last.trim_end();
    // Single-glyph shell/user prompts at end of line.
    if line.ends_with('$') || line.ends_with('#') || line.ends_with('%') {
        return true;
    }
    if line.ends_with('❯') || line.ends_with('λ') {
        return true;
    }
    // A trailing `>` covers agent REPL prompts (`pi> `, `codex>`, which
    // lose their trailing space to the trim), cmd/powershell/pwsh prompts
    // (`PS C:\>`, `cmd> `), and bash's PS2 continuation `> `. All resolve
    // to `prompt_seen` after the trim drops the trailing space.
    line.ends_with('>')
}

/// The multiplexer. Shared by frontends and the control socket server.
pub struct Mux {
    state: Mutex<State>,
    subscribers: Mutex<Vec<Subscriber>>,
    /// Issue #195: lifetime drop counts of subscribers since removed
    /// (receiver disconnected), folded in so [`Mux::dropped_events`] never
    /// goes backwards. Live subscribers' counts stay in their `Subscriber`.
    retired_dropped: AtomicU64,
    next_id: AtomicU64,
    next_active_at: AtomicU64,
    surface_options: Mutex<SurfaceOptions>,
    browser_runtime: Mutex<Option<Arc<BrowserRuntime>>>,
    cell_pixels: Mutex<(u16, u16)>,
    default_colors: Mutex<DefaultColors>,
    /// Resolved presentation chrome (theme/tabs/sidebar/keys) the server
    /// process loaded, exposed to thin-client attaches via the
    /// `get-resolved-config` verb so a local `Overlay` can layer on top
    /// of the *server* config rather than the laptop's own config. Set
    /// from `mux-tui`'s `run_server` after `config::load()`. `None` until
    /// the server registers it (e.g. a `mux-core`-only host with no TUI).
    resolved_chrome: Mutex<Option<serde_json::Value>>,
    /// Set only by `enable_persistence()`. Gates every snapshot write,
    /// including the one on `shutdown()` — without this, every ephemeral
    /// `Mux` a test or one-shot CLI invocation creates would write a
    /// session file to the real `$XDG_STATE_HOME`.
    persistence_enabled: std::sync::atomic::AtomicBool,
    /// Logical session name. Interior-mutable because a running daemon is
    /// shared across the accept/conn/persist threads (`Arc<Mux>`) and can
    /// be renamed in place by the `rename-session` command (issue #63).
    /// Use [`session_name`](Self::session_name) to read it.
    session: Mutex<String>,
    /// The daemon's currently-bound control-socket path: the single source
    /// of truth read at shutdown (`cleanup`) and at every surface spawn
    /// (so panes spawned after a rename inherit the new `MTYX_MUX_SOCKET`).
    /// `None` until `server::serve` calls [`set_socket_path`](Self::set_socket_path).
    socket_path: Mutex<Option<PathBuf>>,
    /// Ambient agent-detection settings (issue #78 AC7), pushed from the
    /// TUI host after `config::load()`.
    agent_detection: Mutex<DetectionSettings>,
    /// User-added agent patterns layered on top of the bundled registry
    /// (issue #78 AC4). Session-lifetime only in v1 — not persisted
    /// across daemon restarts.
    custom_agent_patterns: Mutex<Vec<AgentPattern>>,
    /// Operator-configured worktree path pattern (issue #77 AC6), set
    /// from `mux-tui`'s `run_server` after `config::load()`.
    /// `None` means the default `<repo>/../<repo>.<branch>/`.
    worktree_pattern: Mutex<Option<String>>,
    /// Issue #95: did a client ever attach this run? Set by `subscribe`
    /// and `attach-surface` on the control socket (the two attach
    /// handshakes a frontend uses). Together with `workspace_opened` this
    /// defines a session that is safe to treat as *intentionally* empty at
    /// shutdown — see [`Self::never_attached`].
    client_attached: AtomicBool,
    /// Issue #95: was a workspace ever created this run (including by
    /// restore)? A daemon that started, restored/created nothing, and
    /// never saw a client must not let its empty state delete a
    /// pre-existing non-empty snapshot.
    workspace_opened: AtomicBool,
    /// Issue #92: daemon-global monotonic notification id sequence. One
    /// counter shared by every pane, so a per-client last-read id is a
    /// single high-water mark (see [`crate::notify::NotificationRecord`]).
    next_notification_id: AtomicU64,
    /// Issue #92: per-pane durable notification ring, fed from the same
    /// place desktop emission happens (the `Surface` OSC watcher) and
    /// bounded per pane by [`crate::notify::NOTIFICATION_RING_CAPACITY`].
    notifications: Mutex<HashMap<SurfaceId, crate::notify::NotificationRing>>,
    /// Issue #92: per-client read state — client id -> surface -> highest
    /// notification id that client has read. Clients identify on the
    /// control socket (`subscribe`'s optional `client` field, generated and
    /// persisted per attach session by the CLI) or via an explicit
    /// `notify-ack` client value. A request with no client uses the
    /// empty-string key, so client-less `notify-ack` stays consistent.
    /// Read state is in-memory only (session lifetime), matching the rings.
    notification_reads: Mutex<HashMap<String, HashMap<SurfaceId, u64>>>,
}

impl Mux {
    pub fn new(session: impl Into<String>, surface_options: SurfaceOptions) -> Arc<Self> {
        let session = session.into();
        let mut surface_options = surface_options;
        surface_options.browser_session_name = session.clone();
        Arc::new(Mux {
            state: Mutex::new(State {
                workspaces: Vec::new(),
                active_workspace: 0,
                panes: HashMap::new(),
                surfaces: HashMap::new(),
            }),
            subscribers: Mutex::new(Vec::new()),
            retired_dropped: AtomicU64::new(0),
            next_id: AtomicU64::new(1),
            next_active_at: AtomicU64::new(1),
            surface_options: Mutex::new(surface_options),
            browser_runtime: Mutex::new(None),
            cell_pixels: Mutex::new((8, 16)),
            default_colors: Mutex::new(DefaultColors::default()),
            resolved_chrome: Mutex::new(None),
            persistence_enabled: std::sync::atomic::AtomicBool::new(false),
            session: Mutex::new(session),
            socket_path: Mutex::new(None),
            agent_detection: Mutex::new(DetectionSettings::default()),
            custom_agent_patterns: Mutex::new(Vec::new()),
            worktree_pattern: Mutex::new(None),
            client_attached: AtomicBool::new(false),
            workspace_opened: AtomicBool::new(false),
            next_notification_id: AtomicU64::new(1),
            notifications: Mutex::new(HashMap::new()),
            notification_reads: Mutex::new(HashMap::new()),
        })
    }

    /// The logical session name (cloned; cheap vs. a JSON encode). Renamed
    /// in place by `rename-session` (issue #63).
    pub fn session_name(&self) -> String {
        self.session.lock().unwrap().clone()
    }

    /// The daemon's currently-bound control-socket path, or `None` before
    /// `server::serve` has bound. The single source of truth for the live
    /// socket location (moves on rename).
    pub fn socket_path(&self) -> Option<PathBuf> {
        self.socket_path.lock().unwrap().clone()
    }

    /// Record the bound socket path. Called by `server::serve` immediately
    /// after a successful `transport::listen` (before the accept thread
    /// spawns, so the value is set before any client can connect).
    pub(crate) fn set_socket_path(&self, path: PathBuf) {
        *self.socket_path.lock().unwrap() = Some(path);
    }

    /// Update the logical session name. Called by the `rename-session`
    /// handler after the socket/pid files have moved (issue #63).
    pub(crate) fn set_session_name(&self, name: String) {
        *self.session.lock().unwrap() = name;
    }

    /// Update the `MTYX_MUX_SOCKET` entry in a cloned `SurfaceOptions` so a
    /// newly-spawned pane inherits the daemon's *current* live socket path
    /// (not the stale startup path). Existing panes keep whatever they
    /// inherited at spawn — this is the AC4 lifetime guarantee (issue #63).
    fn refresh_socket_env(&self, opts: &mut SurfaceOptions) {
        if let Some(p) = self.socket_path() {
            opts.extra_env.retain(|(k, _)| k != "MTYX_MUX_SOCKET");
            opts.extra_env.push(("MTYX_MUX_SOCKET".into(), p.display().to_string()));
        }
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn next_active_at(&self) -> u64 {
        self.next_active_at.fetch_add(1, Ordering::Relaxed)
    }

    pub fn subscribe(&self) -> Receiver<MuxEvent> {
        self.subscribe_counted().0
    }

    /// [`Self::subscribe`], plus a [`DropCounter`] the subscriber can read
    /// to see what [`Self::emit`] could not queue for it (issue #195).
    pub fn subscribe_counted(&self) -> (Receiver<MuxEvent>, DropCounter) {
        let (tx, rx) = sync_channel(SUBSCRIBER_QUEUE_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        self.subscribers.lock().unwrap().push(Subscriber {
            tx,
            dropped: dropped.clone(),
            unreported: 0,
            stalled: false,
        });
        (rx, DropCounter(dropped))
    }

    /// Issue #195: events [`Self::emit`] has dropped for every subscriber
    /// this mux has ever had — live ones plus the counts of those that
    /// disconnected since (so the total is monotonic). `0` means no
    /// subscriber has ever overflowed. Surfaced as `dropped_events` in the
    /// control socket's `identify` reply.
    pub fn dropped_events(&self) -> u64 {
        self.subscribers
            .lock()
            .unwrap()
            .iter()
            .map(|sub| sub.dropped.load(Ordering::Relaxed))
            .sum::<u64>()
            + self.retired_dropped.load(Ordering::Relaxed)
    }

    pub fn emit(&self, event: MuxEvent) {
        let mut subs = self.subscribers.lock().unwrap();
        // Bounded and non-blocking by design (issue #95): a full queue drops
        // the event for that subscriber only; a disconnected one is removed.
        // Issue #195: the drop is counted and the subscriber told — see
        // `Subscriber::deliver`.
        subs.retain_mut(|sub| match sub.deliver(&event) {
            Delivery::Queued | Delivery::Dropped => true,
            Delivery::Gone => {
                self.retired_dropped
                    .fetch_add(sub.dropped.load(Ordering::Relaxed), Ordering::Relaxed);
                false
            }
        });
    }

    fn spawn_surface(
        self: &Arc<Self>,
        cwd: Option<String>,
        size: Option<(u16, u16)>,
        overrides: Option<&SpawnOverrides>,
    ) -> anyhow::Result<Arc<Surface>> {
        let id = self.next_id();
        let mut opts = self.surface_options.lock().unwrap().clone();
        // New panes inherit the daemon's *current* live socket path (issue #63
        // AC4): existing panes keep what they got at spawn; panes spawned
        // after a rename get the new path.
        self.refresh_socket_env(&mut opts);
        // Issue #76: layer explicit spawn overrides (recorded agent argv /
        // env / cwd from a layout apply or `new-tab --exec`) on top of the
        // refreshed template. Precedence: override > cwd param > template.
        if let Some(overrides) = overrides {
            if let Some(command) = &overrides.command {
                opts.command = Some(command.clone());
            }
            for (key, value) in &overrides.extra_env {
                opts.extra_env.retain(|(k, _)| k != key);
                opts.extra_env.push((key.clone(), value.clone()));
            }
            if overrides.cwd.is_some() {
                opts.cwd = overrides.cwd.clone();
            }
        }
        if cwd.is_some() && opts.cwd.is_none() {
            opts.cwd = cwd;
        }
        // Spawn at the final size when the frontend knows it: starting at
        // the headless default 120x40 (issue #99) and resizing a frame
        // later makes shells emit artifacts (e.g. zsh's reverse-video %%
        // partial-line marker).
        if let Some((cols, rows)) = size {
            opts.cols = cols.max(1);
            opts.rows = rows.max(1);
        }
        let surface = Surface::spawn(id, opts, Arc::downgrade(self))?;
        self.state.lock().unwrap().surfaces.insert(id, surface.clone());
        Ok(surface)
    }

    fn spawn_remote_surface(
        self: &Arc<Self>,
        remote: crate::remote_pty::RemoteSpec,
        size: Option<(u16, u16)>,
    ) -> anyhow::Result<Arc<Surface>> {
        let id = self.next_id();
        let mut opts = self.surface_options.lock().unwrap().clone();
        self.refresh_socket_env(&mut opts);
        opts.remote = Some(remote);
        if let Some((cols, rows)) = size {
            opts.cols = cols.max(1);
            opts.rows = rows.max(1);
        }
        let surface = Surface::spawn(id, opts, Arc::downgrade(self))?;
        self.state.lock().unwrap().surfaces.insert(id, surface.clone());
        Ok(surface)
    }

    fn spawn_browser_surface(
        self: &Arc<Self>,
        url: String,
        size: Option<(u16, u16)>,
    ) -> Arc<Surface> {
        let id = self.next_id();
        let mut opts = self.surface_options.lock().unwrap().clone();
        self.refresh_socket_env(&mut opts);
        let size = size.unwrap_or((opts.cols, opts.rows));
        let cell_pixels = *self.cell_pixels.lock().unwrap();
        let surface = browser::new_surface(id, url.clone(), size, cell_pixels, &opts);
        self.state.lock().unwrap().surfaces.insert(id, surface.clone());
        self.start_browser_bootstrap(surface.clone(), BrowserBootstrap::Create { url }, None);
        surface
    }

    fn browser_runtime(&self) -> anyhow::Result<Arc<BrowserRuntime>> {
        let mut runtime = self.browser_runtime.lock().unwrap();
        if let Some(existing) = runtime.as_ref().filter(|existing| !existing.is_closed()) {
            return Ok(existing.clone());
        }
        let opts = self.surface_options.lock().unwrap().clone();
        let created = BrowserRuntime::connect(&opts)?;
        *runtime = Some(created.clone());
        Ok(created)
    }

    fn start_browser_bootstrap(
        self: &Arc<Self>,
        surface: Arc<Surface>,
        bootstrap: BrowserBootstrap,
        runtime: Option<Arc<BrowserRuntime>>,
    ) {
        let mux = self.clone();
        let id = surface.id;
        let _ = std::thread::Builder::new().name(format!("browser-surface-{id}-bootstrap")).spawn(
            move || {
                let result = (|| -> anyhow::Result<()> {
                    let runtime = match runtime {
                        Some(runtime) => runtime,
                        None => mux.browser_runtime()?,
                    };
                    runtime.bootstrap_surface_sync(surface.clone(), bootstrap, Arc::downgrade(&mux))
                })();
                if let Err(err) = result {
                    if let Surface::Browser(browser) = surface.as_ref() {
                        browser.mark_failed(err.to_string());
                    }
                    mux.emit(MuxEvent::Status(format!("browser failed: {err}")));
                    mux.emit(MuxEvent::TitleChanged(id));
                    mux.emit(MuxEvent::SurfaceOutput(id));
                }
            },
        );
    }

    /// A fresh single-tab pane wrapping `surface`.
    fn make_pane(&self, surface: SurfaceId) -> (PaneId, Pane) {
        let id = self.next_id();
        (
            id,
            Pane {
                id,
                name: None,
                tabs: vec![surface],
                active_tab: 0,
                active_at: self.next_active_at(),
                worktrees: Vec::new(),
            },
        )
    }

    pub fn surface(&self, id: SurfaceId) -> Option<Arc<Surface>> {
        self.state.lock().unwrap().surfaces.get(&id).cloned()
    }

    /// Run `f` with the session state.
    ///
    /// The state lock is held for the duration of `f`; do not call back
    /// into `Mux` methods that take it (`surface()`, `close_pane()`, ...).
    pub fn with_state<R>(&self, f: impl FnOnce(&State) -> R) -> R {
        f(&self.state.lock().unwrap())
    }

    pub fn surface_count(&self) -> usize {
        self.state.lock().unwrap().surfaces.len()
    }

    /// Tear the session down: snapshot (if persistence is on), retire
    /// every surface, and stop the browser runtime. Retiring runs the same
    /// per-surface purge the close paths run (issue #217,
    /// [`Self::purge_surface_rows`]) before the kill, so the session's
    /// agent registrations and durable notification rows, including every
    /// client's read marks, do not outlive it.
    pub fn shutdown(&self) {
        if self.persistence_enabled.swap(false, Ordering::AcqRel) {
            self.write_snapshot();
        }
        let surfaces = self.state.lock().unwrap().surfaces.values().cloned().collect::<Vec<_>>();
        for surface in &surfaces {
            self.purge_surface_rows(surface);
            surface.kill();
        }
        if let Some(runtime) = self.browser_runtime.lock().unwrap().take() {
            runtime.shutdown();
        }
        // Note: do NOT call process::kill_remaining_children() here.
        // Mux is also constructed in-process by tests that run in parallel;
        // a global child sweep would kill sibling tests' PTY children.
        // The daemon path in mux-tui calls kill_remaining_children after
        // shutdown so subreaper-reparented orphans are still cleaned up
        // in production (issue #28).
    }

    fn snapshot_path(&self) -> std::path::PathBuf {
        crate::platform::session_snapshot_path(&self.session_name())
    }

    /// Issue #95: a session that never saw a client AND never opened a
    /// workspace this run is *not* an intentionally-emptied session — it is
    /// a daemon that started and stopped, perhaps having restored nothing,
    /// or restored and then been torn down before anyone attached. Its
    /// empty in-memory tree says nothing about the saved snapshot, so the
    /// shutdown guard must leave that file alone rather than delete it.
    ///
    /// By contrast a session that WAS attached (subscribe/attach-surface)
    /// or had a workspace opened (including by restore) is live: if its
    /// tree is empty at shutdown, the user/agent really did close
    /// everything, and the snapshot should be removed so old panes do not
    /// resurrect.
    fn never_attached(&self) -> bool {
        !self.client_attached.load(Ordering::Acquire)
            && !self.workspace_opened.load(Ordering::Acquire)
    }

    /// Issue #95: record that a client attached to this session over the
    /// control socket (`subscribe`/`attach-surface`). Once true it stays
    /// true for the process lifetime.
    pub(crate) fn mark_client_attached(&self) {
        self.client_attached.store(true, Ordering::Release);
    }

    fn write_snapshot(&self) {
        self.write_snapshot_to(&self.snapshot_path());
    }

    /// Issue #95: [`Self::write_snapshot`] against an explicit path, so the
    /// empty-session shutdown guard is testable without touching the real
    /// per-user state dir.
    fn write_snapshot_to(&self, path: &Path) {
        let snapshot = self.with_state(crate::persist::capture);
        let result = if snapshot.is_empty() {
            if self.never_attached() {
                // Do NOT delete a pre-existing snapshot: nothing this run
                // gives us the right to. A daemon that started, restored
                // nothing (or had no config), and shut down before any
                // client attached leaves the saved session intact.
                return;
            }
            // An intentionally-emptied LIVE session shouldn't resurrect
            // old panes next time it starts.
            match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        } else {
            snapshot.save(path)
        };
        if let Err(e) = result {
            self.emit(MuxEvent::Status(format!("session snapshot write failed: {e}")));
        }
    }

    /// Restores workspace/screen/pane layout and each tab's cwd from a
    /// prior [`Self::enable_persistence`] snapshot for this session, if
    /// one exists. Every restored tab is the default shell, `cd`'d into
    /// its recorded cwd (see `persist.rs` for why commands aren't
    /// restored). Call once, right after [`Self::new`], before any other
    /// mutation — it assumes an empty tree.
    ///
    /// Issue #87: this is a trust boundary. Before anything is launched,
    /// the snapshot is `stat`ed and the pure
    /// [`crate::platform::snapshot_trust_decision`] rules on it. A
    /// missing file is the ordinary first-run case (silent no-op); a
    /// foreign owner, a lookup error, or group/other-readable mode is a
    /// refusal that logs a structured error and launches *nothing*.
    pub fn restore_session(self: &Arc<Self>) {
        let path = self.snapshot_path();
        let decision = crate::platform::snapshot_trust_decision(
            std::fs::metadata(&path),
            crate::platform::euid(),
        );
        self.restore_session_decided(decision, &path);
    }

    /// Executes an already-computed [`crate::platform::SnapshotTrustDecision`].
    /// Split out from [`Self::restore_session`] so the refusal paths —
    /// and their zero-launch guarantee — are testable without needing a
    /// second uid or a real foreign-owned file.
    fn restore_session_decided(
        self: &Arc<Self>,
        decision: crate::platform::SnapshotTrustDecision,
        path: &std::path::Path,
    ) {
        use crate::platform::SnapshotTrustDecision as D;
        match decision {
            D::Accept => {}
            D::Absent => return,
            refused => {
                let message = match &refused {
                    D::RejectForeignOwner { uid } => format!(
                        "refusing to restore session snapshot {}: owned by uid {uid}, not this process",
                        path.display()
                    ),
                    D::RejectWorldReadable { mode } => format!(
                        "refusing to restore session snapshot {}: permissions {:o} are more permissive than 0600",
                        path.display(),
                        mode & 0o7777
                    ),
                    D::RejectLookupError => format!(
                        "refusing to restore session snapshot {}: ownership lookup failed",
                        path.display()
                    ),
                    D::Accept | D::Absent => unreachable!("handled above"),
                };
                // Same reasoning as the per-workspace error below:
                // restore_session runs before the control socket is even
                // listening, so eprintln! is the only way a headless
                // daemon's refusal is visible anywhere.
                eprintln!("mtyx: {message}");
                self.emit(MuxEvent::Status(message));
                return;
            }
        }
        let Some(snapshot) = crate::persist::SessionSnapshot::load(path) else {
            return;
        };
        let (workspaces, active_workspace) = crate::persist::workspaces(&snapshot);
        for ws in &workspaces {
            if let Err(e) = self.restore_workspace(ws) {
                let message = format!("failed to restore workspace {:?}: {e}", ws.name);
                // restore_session runs before the control socket is even
                // listening, so no subscriber could possibly see this
                // Status event live - eprintln! is the only way a headless
                // daemon's restore failures are visible anywhere.
                eprintln!("mtyx: {message}");
                self.emit(MuxEvent::Status(message));
            }
        }
        self.select_workspace(Some(active_workspace), None);
    }

    fn restore_workspace(
        self: &Arc<Self>,
        ws: &crate::persist::RestoreWorkspace<'_>,
    ) -> anyhow::Result<()> {
        // A workspace's very first tab is the one case restore can
        // recreate as a genuine remote reattach (via new_remote_workspace)
        // rather than a local shell - see the persist module doc for why
        // that's the only one.
        let first_idx = leftmost_restore_index(&ws.screens[0].layout);
        let first_tab = ws.screens[0].panes.get(first_idx).and_then(|p| p.tabs.first());
        let first_tab_remote = first_tab.and_then(|t| t.remote.clone());
        let first_surface = match first_tab_remote {
            Some(spec) => self.new_remote_workspace(spec, Some(ws.name.to_string()), None)?,
            None => {
                let overrides = first_tab.and_then(restore_tab_overrides);
                self.new_workspace_with_overrides(
                    Some(ws.name.to_string()),
                    None,
                    overrides.as_ref(),
                )?
            }
        };
        let ws_id = self.with_state(|s| s.workspaces.last().unwrap().id);
        if let Some(color) = ws.color {
            self.set_workspace_color(ws_id, Some(color));
        }
        if let Some(icon) = ws.icon.clone() {
            self.set_workspace_icon(ws_id, Some(icon));
        }
        let (screen_id, pane_id) = self.with_state(|s| {
            let pane_id = s.pane_of(first_surface.id).unwrap();
            let (wi, si) = s.screen_of(pane_id).unwrap();
            (s.workspaces[wi].screens[si].id, pane_id)
        });
        self.restore_screen(&ws.screens[0], screen_id, pane_id)?;

        for screen in &ws.screens[1..] {
            let first_idx = leftmost_restore_index(&screen.layout);
            let first_tab = screen.panes.get(first_idx).and_then(|p| p.tabs.first());
            let overrides = first_tab.and_then(restore_tab_overrides);
            let surface = self.new_screen_with_overrides(Some(ws_id), None, overrides.as_ref())?;
            let (screen_id, pane_id) = self.with_state(|s| {
                let pane_id = s.pane_of(surface.id).unwrap();
                let (wi, si) = s.screen_of(pane_id).unwrap();
                (s.workspaces[wi].screens[si].id, pane_id)
            });
            self.restore_screen(screen, screen_id, pane_id)?;
        }

        self.select_screen(Some(ws.active_screen), None);
        Ok(())
    }

    fn restore_screen(
        self: &Arc<Self>,
        screen: &crate::persist::RestoreScreen<'_>,
        screen_id: ScreenId,
        initial_pane: PaneId,
    ) -> anyhow::Result<()> {
        // `initial_pane` always ends up mapped to snapshot index 0: both
        // capture (`Node::pane_ids`) and `replay_layout` walk the tree
        // "a" before "b", and `initial_pane` is `replay_layout`'s root,
        // which only ever recurses down the "a" side of itself.
        let pane_ids = self.replay_layout(&screen.layout, screen, initial_pane)?;

        for (index, pane) in screen.panes.iter().enumerate() {
            // Issue #196: a recorded pane no leaf claims (a malformed or
            // hand-edited snapshot) is skipped with a Status, never a
            // `HashMap` panic in the daemon's restore path.
            let Some(&pane_id) = pane_ids.get(&index) else {
                let message = format!(
                    "restored screen has no pane for snapshot index {index}; its name and tabs were not restored"
                );
                eprintln!("mtyx: {message}");
                self.emit(MuxEvent::Status(message));
                continue;
            };
            if let Some(name) = pane.name {
                self.rename_pane(pane_id, name.to_string());
            }
            match &pane.tabs[0].remote {
                // pane_id == initial_pane: restore_workspace already
                // recreated this exact tab via new_remote_workspace;
                // nothing left to do. Any other pane can't be remote -
                // split()/new_tab always spawn a local shell - so it's
                // already a (wrong) local shell; say so instead of
                // silently pretending the reconnect worked.
                Some(remote) if pane_id != initial_pane => {
                    self.emit(MuxEvent::Status(format!(
                        "restored a local shell instead of reattaching to remote session {} on {} (only a workspace's first pane can do that)",
                        remote.session_id, remote.host
                    )));
                }
                Some(_) => {}
                None => {
                    // Tab 0 already received its recorded `cwd` via
                    // `SpawnOverrides` during workspace/screen/split spawn;
                    // only its surface name needs to be applied here.
                    let tab0_surface = self.with_state(|s| s.panes[&pane_id].tabs[0]);
                    if let Some(surface) = self.surface(tab0_surface) {
                        self.apply_tab(&surface, &pane.tabs[0]);
                    }
                }
            }
            for tab in &pane.tabs[1..] {
                if let Some(remote) = &tab.remote {
                    self.emit(MuxEvent::Status(format!(
                        "restored a local shell instead of reattaching to remote session {} on {} (only a workspace's first pane can do that)",
                        remote.session_id, remote.host
                    )));
                }
                let surface = self.new_tab(Some(pane_id), tab.cwd.map(str::to_string), None)?;
                if let Some(name) = tab.name {
                    self.rename_surface(surface.id, name.to_string());
                }
            }
            self.select_tab(Some(pane_id), Some(pane.active_tab_index), None);
        }

        if let Some(name) = screen.name {
            self.rename_screen(screen_id, name.to_string());
        }
        // Issue #196: the recorded active pane must be one of the restored
        // leaves. An index that is not (malformed snapshot) falls back to
        // the lowest-numbered restored pane, so focus still lands inside
        // the screen.
        if let Some(pane) = restored_pane(&pane_ids, screen.active_pane_index) {
            self.focus_pane(pane);
        }
        Ok(())
    }

    /// Replays a [`crate::persist::RestoreLayout`] tree as `split_with_overrides()`
    /// calls starting from `root`, which represents the whole screen (a single
    /// unsplit pane) going in. Returns every leaf's pane id, keyed by its
    /// snapshot index.
    ///
    /// Issue #196: a correct snapshot holds one leaf per index. A layout
    /// that claims an index twice is the shape the old capture aliasing
    /// wrote; merging it would silently overwrite the first pane (which
    /// then restores as a stranger), so that is refused instead.
    fn replay_layout(
        self: &Arc<Self>,
        layout: &crate::persist::RestoreLayout,
        screen: &crate::persist::RestoreScreen<'_>,
        root: PaneId,
    ) -> anyhow::Result<HashMap<usize, PaneId>> {
        match layout {
            crate::persist::RestoreLayout::Leaf(index) => Ok(HashMap::from([(*index, root)])),
            crate::persist::RestoreLayout::Split { dir, ratio, a, b } => {
                // `split()` keeps `root` as the "a" side and puts a new
                // pane on the "b" side - see `Node::split_leaf`.
                let new_index = leftmost_restore_index(b);
                let overrides = screen
                    .panes
                    .get(new_index)
                    .and_then(|p| p.tabs.first())
                    .and_then(restore_tab_overrides);
                let new_surface =
                    self.split_with_overrides(root, *dir, None, overrides.as_ref(), None)?;
                let new_pane = self.with_state(|s| s.pane_of(new_surface.id).unwrap());
                self.set_ratio(root, *dir, *ratio);
                let mut map = self.replay_layout(a, screen, root)?;
                for (index, pane_id) in self.replay_layout(b, screen, new_pane)? {
                    if map.insert(index, pane_id).is_some() {
                        anyhow::bail!(
                            "layout leaf index {index} appears more than once in the screen layout"
                        );
                    }
                }
                Ok(map)
            }
        }
    }

    /// Replay a validated layout document into this session under
    /// workspace name `name`, creating the workspace if it doesn't exist
    /// (issue #76 AC2). `name` — not the document's embedded name — is
    /// the workspace identity, so one fleet file can be booted under many
    /// names.
    ///
    /// Fails loudly (AC7): a pane whose tabs can't be recreated aborts
    /// the apply with `pane <index> (pane-id <id>): <error>`; a pane that
    /// couldn't even be created names its index. Already-created panes
    /// are left in place — fail-loud, not transactional (a `--replace`
    /// rollback is follow-up scope).
    pub fn apply_layout(
        self: &Arc<Self>,
        name: &str,
        doc: &crate::layout_doc::LayoutDocument,
    ) -> anyhow::Result<crate::layout_doc::ApplySummary> {
        doc.validate()?;
        if let Some(existing) =
            self.with_state(|s| s.workspaces.iter().find(|ws| ws.name == name).map(|ws| ws.id))
        {
            anyhow::bail!(
                "workspace {name:?} already exists (id {existing}); \
close it first or apply under a new name"
            );
        }
        let ws = &doc.workspace;
        // The workspace's very first tab is the only one apply can
        // recreate as a genuine remote reattach (via new_remote_workspace)
        // — the same inherited limitation as restore_session; every other
        // remote tab downgrades to a local shell with a loud Status.
        let first_tab = &ws.screens[0].panes[0].tabs[0];
        let first_surface = match first_tab {
            crate::layout_doc::LayoutTab::Remote {
                host,
                slot,
                session_id,
                local_binary_path,
                ..
            } => {
                let spec = crate::remote_pty::RemoteSpec {
                    host: host.clone(),
                    slot: slot.clone(),
                    session_id: session_id.clone(),
                    local_binary_path: local_binary_path.clone().into(),
                };
                self.new_remote_workspace(spec, Some(name.to_string()), None)?
            }
            tab => {
                let overrides = layout_tab_overrides(tab);
                self.new_workspace_with_overrides(Some(name.to_string()), None, overrides.as_ref())?
            }
        };
        let ws_id = self.with_state(|s| s.workspaces.last().unwrap().id);
        if let Some(color) = &ws.color {
            let rgb = crate::server::parse_workspace_color(color)
                .map_err(|e| anyhow::anyhow!("workspace {name:?}: {e}"))?;
            self.set_workspace_color(ws_id, Some(rgb));
        }
        if let Some(icon) = &ws.icon {
            let icon = crate::server::parse_workspace_icon(icon)
                .map_err(|e| anyhow::anyhow!("workspace {name:?}: {e}"))?;
            self.set_workspace_icon(ws_id, Some(icon));
        }

        // Screen 0 already exists around `first_surface`.
        let bootstrap_pane = self.with_state(|s| s.pane_of(first_surface.id).unwrap());
        let screen0_id = self.with_state(|s| {
            s.screen_of(bootstrap_pane).map(|(wi, si)| s.workspaces[wi].screens[si].id).unwrap()
        });
        self.apply_layout_screen(&ws.screens[0], screen0_id, bootstrap_pane, Some(bootstrap_pane))?;

        for screen in &ws.screens[1..] {
            // The new screen's first pane auto-spawns its tab 0: replay
            // the recorded argv/env when that tab is a pty.
            let first = &screen.panes[leftmost_layout_index(&screen.layout)].tabs[0];
            let overrides = layout_tab_overrides(first);
            let surface = self.new_screen_with_overrides(Some(ws_id), None, overrides.as_ref())?;
            let (screen_id, pane_id) = self.with_state(|s| {
                let pane_id = s.pane_of(surface.id).unwrap();
                let (wi, si) = s.screen_of(pane_id).unwrap();
                (s.workspaces[wi].screens[si].id, pane_id)
            });
            self.apply_layout_screen(screen, screen_id, pane_id, None)?;
        }
        self.select_screen(Some(ws.active_screen.min(ws.screens.len() - 1)), None);

        let (panes, surfaces) = self.with_state(|s| {
            let ws = s.workspaces.iter().find(|w| w.id == ws_id).unwrap();
            let panes: usize = ws
                .screens
                .iter()
                .map(|sc| {
                    let mut ids = Vec::new();
                    sc.root.pane_ids(&mut ids);
                    ids.len()
                })
                .sum();
            let surfaces = ws.screens.iter().map(|sc| screen_tabs(s, sc).len()).sum();
            (panes, surfaces)
        });
        Ok(crate::layout_doc::ApplySummary { workspace_id: ws_id, panes, surfaces })
    }

    /// Replay one screen of a layout document. `initial_pane` is the
    /// pane the screen is built around (the workspace bootstrap pane for
    /// screen 0, the new screen's first pane otherwise); `bootstrap_pane`
    /// marks the one pane whose tab 0 was created by `apply_layout`'s
    /// remote-first-tab handling.
    fn apply_layout_screen(
        self: &Arc<Self>,
        screen: &crate::layout_doc::LayoutScreen,
        screen_id: ScreenId,
        initial_pane: PaneId,
        bootstrap_pane: Option<PaneId>,
    ) -> anyhow::Result<()> {
        let pane_ids = self.replay_layout_doc(&screen.layout, screen, initial_pane)?;
        for (index, pane) in screen.panes.iter().enumerate() {
            // `validate()` guarantees every pane index has a leaf; the
            // lookup stays non-panicking anyway (issue #196).
            let pane_id = pane_ids
                .get(&index)
                .copied()
                .ok_or_else(|| anyhow::anyhow!("pane {index}: no leaf in the layout tree"))?;
            if let Some(name) = &pane.name {
                self.rename_pane(pane_id, name.clone());
            }
            // Tab 0 was auto-spawned while the tree structure was built:
            // pty tabs already run the recorded argv/env/cwd; a browser
            // tab replaces its placeholder shell; remote tabs downgrade
            // loudly everywhere except the workspace bootstrap pane.
            match &pane.tabs[0] {
                crate::layout_doc::LayoutTab::Pty { name, .. } => {
                    let tab0 = self.with_state(|s| s.panes[&pane_id].tabs[0]);
                    if let Some(surface) = self.surface(tab0) {
                        if let Some(name) = name {
                            self.rename_surface(surface.id, name.clone());
                        }
                    }
                }
                crate::layout_doc::LayoutTab::Browser { name, url } => {
                    let shell = self.with_state(|s| s.panes[&pane_id].tabs[0]);
                    let surface = self
                        .new_browser_tab(url.clone(), Some(pane_id), None)
                        .map_err(|e| anyhow::anyhow!("pane {index} (pane-id {pane_id}): {e}"))?;
                    if let Some(name) = name {
                        self.rename_surface(surface.id, name.clone());
                    }
                    self.close_surface(shell);
                }
                crate::layout_doc::LayoutTab::Remote { host, session_id, name, .. } => {
                    if Some(pane_id) != bootstrap_pane {
                        self.emit(MuxEvent::Status(format!(
                            "layout apply restored a local shell instead of \
reattaching to remote session {session_id} on {host} \
(only a workspace's first pane can do that)"
                        )));
                    }
                    let tab0 = self.with_state(|s| s.panes[&pane_id].tabs[0]);
                    if let Some(surface) = self.surface(tab0) {
                        if let Some(name) = name {
                            self.rename_surface(surface.id, name.clone());
                        }
                    }
                }
            }
            for tab in &pane.tabs[1..] {
                match tab {
                    tab @ crate::layout_doc::LayoutTab::Pty { name, .. } => {
                        let overrides = layout_tab_overrides(tab)
                            .expect("a pty layout tab always maps to spawn overrides");
                        let surface = self
                            .new_tab_with_overrides(
                                Some(pane_id),
                                None,
                                None,
                                Some(&overrides),
                                None,
                            )
                            .map_err(|e| {
                                anyhow::anyhow!("pane {index} (pane-id {pane_id}): {e}")
                            })?;
                        if let Some(name) = name {
                            self.rename_surface(surface.id, name.clone());
                        }
                    }
                    crate::layout_doc::LayoutTab::Browser { name, url } => {
                        let surface =
                            self.new_browser_tab(url.clone(), Some(pane_id), None).map_err(
                                |e| anyhow::anyhow!("pane {index} (pane-id {pane_id}): {e}"),
                            )?;
                        if let Some(name) = name {
                            self.rename_surface(surface.id, name.clone());
                        }
                    }
                    crate::layout_doc::LayoutTab::Remote { host, session_id, name, .. } => {
                        self.emit(MuxEvent::Status(format!(
                            "layout apply restored a local shell instead of \
reattaching to remote session {session_id} on {host} \
(only a workspace's first pane can do that)"
                        )));
                        let surface = self.new_tab(Some(pane_id), None, None).map_err(|e| {
                            anyhow::anyhow!("pane {index} (pane-id {pane_id}): {e}")
                        })?;
                        if let Some(name) = name {
                            self.rename_surface(surface.id, name.clone());
                        }
                    }
                }
            }
            self.select_tab(Some(pane_id), Some(pane.active_tab), None);
        }
        if let Some(name) = &screen.name {
            self.rename_screen(screen_id, name.clone());
        }
        if let Some(pane) = restored_pane(&pane_ids, screen.active_pane) {
            self.focus_pane(pane);
        }
        Ok(())
    }

    /// The layout-doc counterpart of [`Self::replay_layout`]: replays the
    /// pane-index BSP as `split()` calls, spawning each new pane's tab 0
    /// with the recorded argv/env/cwd when it's a pty tab. Returns every
    /// leaf's pane id keyed by its document index.
    fn replay_layout_doc(
        self: &Arc<Self>,
        node: &crate::layout_doc::LayoutNode,
        screen: &crate::layout_doc::LayoutScreen,
        root: PaneId,
    ) -> anyhow::Result<HashMap<usize, PaneId>> {
        match node {
            crate::layout_doc::LayoutNode::Leaf { pane } => Ok(HashMap::from([(*pane, root)])),
            crate::layout_doc::LayoutNode::Split { dir, ratio, a, b } => {
                // `split()` keeps `root` on the "a" side and auto-spawns
                // the new pane's tab 0 (the agent-start primitive when
                // the recorded tab is a pty).
                let new_index = leftmost_layout_index(b);
                let tab0 = &screen.panes[new_index].tabs[0];
                let overrides = layout_tab_overrides(tab0);
                let new_surface = self
                    .split_with_overrides(root, (*dir).into(), None, overrides.as_ref(), None)
                    .map_err(|e| anyhow::anyhow!("pane {new_index}: {e} (pane not created)"))?;
                let new_pane = self.with_state(|s| s.pane_of(new_surface.id).unwrap());
                self.set_ratio(root, (*dir).into(), *ratio);
                let mut map = self.replay_layout_doc(a, screen, root)?;
                map.extend(self.replay_layout_doc(b, screen, new_pane)?);
                Ok(map)
            }
        }
    }

    /// Applies a restored tab's name to an already-spawned surface
    /// (its `cwd` is applied at spawn time via [`SpawnOverrides`]).
    fn apply_tab(&self, surface: &Arc<Surface>, tab: &crate::persist::RestoreTab<'_>) {
        if let Some(name) = tab.name {
            self.rename_surface(surface.id, name.to_string());
        }
    }

    /// Enables background session persistence: an internal subscriber
    /// debounces `TreeChanged` bursts and writes a snapshot to
    /// `platform::session_snapshot_path(session)`, which
    /// [`Self::restore_session`] reads back on next start. Opt-in (tests
    /// and one-shot CLI invocations should not write session files).
    pub fn enable_persistence(self: &Arc<Self>) {
        self.persistence_enabled.store(true, Ordering::Release);
        let events = self.subscribe();
        let mux = Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("mux-persist".into()).spawn(move || loop {
            match events.recv() {
                Ok(MuxEvent::TreeChanged) => {}
                Ok(_) => continue,
                Err(_) => break,
            }
            // Debounce: let a burst of structural changes (e.g. setting
            // up several splits) settle before writing.
            std::thread::sleep(std::time::Duration::from_millis(300));
            while events.try_recv().is_ok() {}
            let Some(mux) = mux.upgrade() else { break };
            if !mux.persistence_enabled.load(Ordering::Acquire) {
                break;
            }
            mux.write_snapshot();
        });
    }

    /// Issue #140 AC1: enable the background heuristic poller. A
    /// daemon-side thread runs [`Self::poll_agent_heuristics`] over
    /// every live PTY surface once per `interval`, so screen-derived
    /// agent state stays fresh (working→idle within ~2×`interval`) with
    /// no client attached and no hooks installed. Modelled on
    /// [`Self::enable_persistence`] (a `Weak<Mux>` + an event
    /// subscription whose disconnect is the shutdown signal); the
    /// subscription here only detects shutdown — ticks, not events,
    /// drive polling, so a busy event stream cannot starve the poller.
    /// Tests and one-shot CLI invocations leave it off (a `Mux` on its
    /// own never polls).
    pub fn enable_heuristic_polling(self: &Arc<Self>, interval: std::time::Duration) {
        let events = self.subscribe();
        let mux = Arc::downgrade(self);
        let _ = std::thread::Builder::new()
            .name("mux-agent-heuristics".into())
            .spawn(move || {
                let mut last_poll = std::time::Instant::now();
                loop {
                    let elapsed = last_poll.elapsed();
                    let wait =
                        if elapsed >= interval { std::time::Duration::ZERO } else { interval - elapsed };
                    match events.recv_timeout(wait) {
                        // Drain events without resetting the deadline:
                        // the channel is only the shutdown signal.
                        Ok(_) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    let Some(mux) = mux.upgrade() else { break };
                    last_poll = std::time::Instant::now();
                    mux.poll_agent_heuristics();
                }
            });
    }

    pub fn set_cell_pixel_size(&self, width_px: u16, height_px: u16) {
        let next = (width_px.max(1), height_px.max(1));
        {
            let mut cell = self.cell_pixels.lock().unwrap();
            if *cell == next {
                return;
            }
            *cell = next;
        }
        let surfaces = self.state.lock().unwrap().surfaces.values().cloned().collect::<Vec<_>>();
        for surface in surfaces {
            surface.set_cell_pixel_size(next.0, next.1);
        }
    }

    pub fn default_colors(&self) -> DefaultColors {
        *self.default_colors.lock().unwrap()
    }

    pub fn set_default_colors(&self, colors: DefaultColors) {
        *self.default_colors.lock().unwrap() = colors;
        let surfaces = self.state.lock().unwrap().surfaces.values().cloned().collect::<Vec<_>>();
        for surface in surfaces {
            surface.set_default_colors(colors);
            self.emit(MuxEvent::SurfaceOutput(surface.id));
        }
    }

    /// Update options used for future surface/browser launches.
    pub fn update_surface_options(&self, update: impl FnOnce(&mut SurfaceOptions)) {
        let mut options = self.surface_options.lock().unwrap();
        update(&mut options);
        options.browser_session_name = self.session_name();
    }

    /// The resolved presentation chrome this server process loaded, if it
    /// has registered one. Returned to thin-client attaches by the
    /// `get-resolved-config` control-socket verb so a local `Overlay` can
    /// layer on top of the *server* config.
    pub fn resolved_chrome(&self) -> Option<serde_json::Value> {
        self.resolved_chrome.lock().unwrap().clone()
    }

    /// Register the resolved presentation chrome (theme/tabs/sidebar/keys)
    /// for this server, exposed via `get-resolved-config`. Called from the
    /// TUI's server entry point after `config::load()`.
    pub fn set_resolved_chrome(&self, value: serde_json::Value) {
        *self.resolved_chrome.lock().unwrap() = Some(value);
    }

    /// Resize a surface and broadcast the final clamped size when it
    /// actually changes.
    pub fn resize_surface(&self, id: SurfaceId, cols: u16, rows: u16) -> anyhow::Result<bool> {
        let Some(surface) = self.surface(id) else {
            anyhow::bail!("unknown surface {id}");
        };
        if !surface.resize(cols, rows) {
            return Ok(false);
        }
        let (cols, rows) = surface.size();
        self.emit(MuxEvent::SurfaceResized { surface: id, cols, rows });
        Ok(true)
    }

    /// Create a workspace with one screen holding one pane with one tab.
    /// Returns the tab's surface. `size` is the expected content size in
    /// cells, when the caller knows it (spawning at the final size avoids
    /// shell redraw artifacts).
    pub fn new_workspace(
        self: &Arc<Self>,
        name: Option<String>,
        size: Option<(u16, u16)>,
    ) -> anyhow::Result<Arc<Surface>> {
        self.new_workspace_with_overrides(name, size, None)
    }

    /// Issue #76: [`Self::new_workspace`] with explicit spawn overrides
    /// (the recorded first-tab argv/env/cwd of a layout apply, or a
    /// socket `new-workspace` carrying `command`/`env`).
    pub fn new_workspace_with_overrides(
        self: &Arc<Self>,
        name: Option<String>,
        size: Option<(u16, u16)>,
        overrides: Option<&SpawnOverrides>,
    ) -> anyhow::Result<Arc<Surface>> {
        self.new_workspace_topology_with_overrides(name, None, size, overrides)
            .map(|(surf, _, _, _)| surf)
    }

    /// Spawns a surface with overrides and attaches it to a new workspace,
    /// returning the surface and the allocated topology identifiers `(surface, pane_id, screen_id, ws_id)`.
    pub fn new_workspace_topology_with_overrides(
        self: &Arc<Self>,
        name: Option<String>,
        cwd: Option<String>,
        size: Option<(u16, u16)>,
        overrides: Option<&SpawnOverrides>,
    ) -> anyhow::Result<(Arc<Surface>, PaneId, ScreenId, WorkspaceId)> {
        let surface = self.spawn_surface(cwd, size, overrides)?;
        Ok(self.attach_new_workspace_topology(surface, name))
    }

    /// Like [`Self::new_workspace`], but the tab is a `mtyxd-remote`
    /// session over SSH instead of a local shell (see `remote_pty.rs`).
    /// `remote.session_id` decides whether this creates a fresh remote
    /// shell or reattaches to one from a prior run - callers that want
    /// reconnect-after-restart pass back a session_id they've persisted
    /// (see `persist.rs`'s `TabSnapshot`); a fresh one starts a new shell.
    pub fn new_remote_workspace(
        self: &Arc<Self>,
        remote: crate::remote_pty::RemoteSpec,
        name: Option<String>,
        size: Option<(u16, u16)>,
    ) -> anyhow::Result<Arc<Surface>> {
        let surface = self.spawn_remote_surface(remote, size)?;
        Ok(self.attach_new_workspace(surface, name))
    }

    /// Attaches an already-spawned surface to a new workspace, returning the
    /// surface alongside the allocated topology identifiers `(pane_id, screen_id, ws_id)`.
    pub fn attach_new_workspace_topology(
        self: &Arc<Self>,
        surface: Arc<Surface>,
        name: Option<String>,
    ) -> (Arc<Surface>, PaneId, ScreenId, WorkspaceId) {
        // Issue #95: opening a workspace (new, remote, or a restore) makes
        // this a live session, so an empty tree at shutdown means the user
        // really emptied it.
        self.workspace_opened.store(true, Ordering::Release);
        let (pane_id, pane) = self.make_pane(surface.id);
        let screen_id = self.next_id();
        let ws_id = self.next_id();
        {
            let mut state = self.state.lock().unwrap();
            let name = name.unwrap_or_else(|| format!("{}", state.workspaces.len() + 1));
            state.panes.insert(pane_id, pane);
            state.workspaces.push(Workspace {
                id: ws_id,
                name,
                screens: vec![Screen {
                    id: screen_id,
                    name: None,
                    root: Node::Leaf(pane_id),
                    active_pane: pane_id,
                    zoomed: None,
                }],
                active_screen: 0,
                color: None,
                icon: None,
            });
            state.active_workspace = state.workspaces.len() - 1;
        }
        self.emit(MuxEvent::TreeChanged);
        self.reap_if_dead(&surface);
        (surface, pane_id, screen_id, ws_id)
    }

    /// Wraps an already-spawned surface in a brand new workspace/screen/
    /// pane and makes it active. Shared by [`Self::new_workspace`] and
    /// [`Self::new_remote_workspace`], which only differ in how the
    /// surface itself gets spawned.
    fn attach_new_workspace(
        self: &Arc<Self>,
        surface: Arc<Surface>,
        name: Option<String>,
    ) -> Arc<Surface> {
        self.attach_new_workspace_topology(surface, name).0
    }

    /// Create a screen in a workspace (default: the active one) with one
    /// pane/tab, and make it active. Returns the tab's surface.
    pub fn new_screen(
        self: &Arc<Self>,
        workspace: Option<WorkspaceId>,
        size: Option<(u16, u16)>,
    ) -> anyhow::Result<Arc<Surface>> {
        self.new_screen_with_overrides(workspace, size, None)
    }

    /// Issue #76: [`Self::new_screen`] with explicit spawn overrides for
    /// the new screen's first tab.
    pub fn new_screen_with_overrides(
        self: &Arc<Self>,
        workspace: Option<WorkspaceId>,
        size: Option<(u16, u16)>,
        overrides: Option<&SpawnOverrides>,
    ) -> anyhow::Result<Arc<Surface>> {
        // Validate the target before spawning a child.
        {
            let state = self.state.lock().unwrap();
            match workspace {
                Some(id) if !state.workspaces.iter().any(|w| w.id == id) => {
                    anyhow::bail!("unknown workspace {id}")
                }
                None if state.workspaces.is_empty() => {
                    drop(state);
                    return self.new_workspace_with_overrides(None, size, overrides);
                }
                _ => {}
            }
        }
        let surface = self.spawn_surface(None, size, overrides)?;
        let (pane_id, pane) = self.make_pane(surface.id);
        let screen_id = self.next_id();
        let attached = {
            let mut state = self.state.lock().unwrap();
            let active = state.active_workspace;
            let ws = match workspace {
                Some(id) => state.workspaces.iter_mut().find(|w| w.id == id),
                None => state.workspaces.get_mut(active),
            };
            match ws {
                Some(ws) => {
                    ws.screens.push(Screen {
                        id: screen_id,
                        name: None,
                        root: Node::Leaf(pane_id),
                        active_pane: pane_id,
                        zoomed: None,
                    });
                    ws.active_screen = ws.screens.len() - 1;
                    state.panes.insert(pane_id, pane);
                    true
                }
                None => {
                    state.surfaces.remove(&surface.id);
                    false
                }
            }
        };
        if !attached {
            surface.kill();
            anyhow::bail!("workspace disappeared while creating screen");
        }
        self.emit(MuxEvent::TreeChanged);
        self.reap_if_dead(&surface);
        Ok(surface)
    }

    /// Create a tab in a pane (default: the active pane of the active
    /// screen). When the session has no workspaces yet (headless before
    /// any command), a workspace is created around the new tab.
    pub fn new_tab(
        self: &Arc<Self>,
        pane: Option<PaneId>,
        cwd: Option<String>,
        size: Option<(u16, u16)>,
    ) -> anyhow::Result<Arc<Surface>> {
        // Issue #76 override path, no worktree.
        self.new_tab_with_overrides(pane, cwd, size, None, None)
    }

    /// Issue #76: [`Self::new_tab`] with explicit spawn overrides — the
    /// agent-start primitive (`mtyx new-tab --exec -- <argv>` on the CLI,
    /// `command`/`env` fields on the socket command). The optional
    /// `worktree` is appended to the pane's `Pane.worktrees` registry on
    /// attach (issue #77 AC4); passing both `overrides` and a `worktree`
    /// is the `new-tab --exec --branch` composition.
    pub fn new_tab_with_overrides(
        self: &Arc<Self>,
        pane: Option<PaneId>,
        cwd: Option<String>,
        size: Option<(u16, u16)>,
        overrides: Option<&SpawnOverrides>,
        worktree: Option<&crate::worktree::WorktreeRecord>,
    ) -> anyhow::Result<Arc<Surface>> {
        self.new_tab_topology_with_overrides(pane, cwd, size, overrides, worktree)
            .map(|(surf, _, _, _)| surf)
    }

    /// Like [`Self::new_tab_with_overrides`], but also returns the allocated
    /// topology identifiers `(surface, pane_id, screen_id, ws_id)`.
    pub fn new_tab_topology_with_overrides(
        self: &Arc<Self>,
        pane: Option<PaneId>,
        cwd: Option<String>,
        size: Option<(u16, u16)>,
        overrides: Option<&SpawnOverrides>,
        worktree: Option<&crate::worktree::WorktreeRecord>,
    ) -> anyhow::Result<(Arc<Surface>, PaneId, ScreenId, WorkspaceId)> {
        // Resolve and validate the target before spawning a child.
        let target = {
            let state = self.state.lock().unwrap();
            match pane {
                Some(id) => {
                    if !state.panes.contains_key(&id) {
                        anyhow::bail!("unknown pane {id}");
                    }
                    Some(id)
                }
                None => state.active_pane(),
            }
        };
        let Some(target) = target else {
            // Empty session: still spawn inside the worktree if one was
            // requested, then attach the record to the new pane.
            if let Some(record) = worktree {
                let surface = self.spawn_surface(Some(record.path.clone()), size, overrides)?;
                let (attached, pane_id, screen_id, ws_id) =
                    self.attach_new_workspace_topology(surface, None);
                {
                    let mut state = self.state.lock().unwrap();
                    if let Some(p) = state.panes.get_mut(&pane_id) {
                        p.worktrees.push(record.clone());
                    }
                }
                self.emit(MuxEvent::TreeChanged);
                self.reap_if_dead(&attached);
                return Ok((attached, pane_id, screen_id, ws_id));
            }
            // Empty session: the requested cwd must reach the spawn (it
            // used to be dropped on this fallback, landing the child in $HOME).
            return self.new_workspace_topology_with_overrides(None, cwd, size, overrides);
        };

        let cwd = cwd.or_else(|| self.pane_cwd(target));
        // A sibling tab renders at the size the pane already has.
        let size = size.or_else(|| self.pane_size(target));
        let surface = self.spawn_surface(cwd, size, overrides)?;
        let active_at = self.next_active_at();
        let (attached, screen_id, ws_id) = {
            let mut state = self.state.lock().unwrap();
            let (screen_id, ws_id) = match state.screen_of(target) {
                Some((wi, si)) => {
                    let ws = state.workspaces.get(wi);
                    let screen = ws.and_then(|w| w.screens.get(si));
                    match (ws, screen) {
                        (Some(w), Some(s)) => (s.id, w.id),
                        _ => (0, 0),
                    }
                }
                None => (0, 0),
            };
            match state.panes.get_mut(&target) {
                Some(pane) => {
                    pane.tabs.push(surface.id);
                    pane.active_tab = pane.tabs.len() - 1;
                    pane.active_at = active_at;
                    if let Some(record) = worktree {
                        pane.worktrees.push(record.clone());
                    }
                    (true, screen_id, ws_id)
                }
                None => {
                    // Pane disappeared between validation and attach.
                    state.surfaces.remove(&surface.id);
                    (false, 0, 0)
                }
            }
        };
        if !attached {
            surface.kill();
            anyhow::bail!("pane disappeared while creating tab");
        }
        self.emit(MuxEvent::TreeChanged);
        self.reap_if_dead(&surface);
        Ok((surface, target, screen_id, ws_id))
    }

    /// `new-tab --branch <name>` (issue #77 AC4): create the worktree
    /// BEFORE the surface spawns and pass its path as the spawn cwd, so
    /// the pane starts inside the worktree — the agent launched into the
    /// pane by the existing send flow lands on the branch by
    /// construction. The record attaches to the pane owning the new tab.
    pub fn new_tab_with_worktree(
        self: &Arc<Self>,
        pane: Option<PaneId>,
        cwd: Option<String>,
        size: Option<(u16, u16)>,
        branch: &str,
        label: Option<String>,
    ) -> anyhow::Result<(Arc<Surface>, crate::worktree::WorktreeRecord)> {
        // Repository to branch from: an explicit cwd wins, else the
        // target pane's working directory (the active pane, matching
        // new_tab's None semantics). With neither there is nothing to
        // resolve a repository from.
        let target = {
            let state = self.state.lock().unwrap();
            match pane {
                Some(id) => {
                    if !state.panes.contains_key(&id) {
                        anyhow::bail!("unknown pane {id}");
                    }
                    Some(id)
                }
                None => state.active_pane(),
            }
        };
        let start = cwd.clone().or_else(|| target.and_then(|t| self.pane_surface_cwd(t)));
        let Some(start) = start else {
            anyhow::bail!("cannot resolve a repository: no --cwd and no pane working directory");
        };
        let record = self.create_worktree(&start, branch, label)?;
        // Force the spawn cwd to the worktree path. Future callers can
        // build their own overrides for new-tab --exec --branch
        // composition; this wrapper keeps the simple --branch case to
        // the canonical AC4 layout.
        let mut overrides = SpawnOverrides::default();
        overrides.cwd = Some(record.path.clone());
        let surface =
            self.new_tab_with_overrides(pane, cwd, size, Some(&overrides), Some(&record))?;
        Ok((surface, record))
    }

    /// Create a browser tab in a pane (default: the active pane). When
    /// the session has no workspaces yet, a workspace is created around
    /// the browser tab.
    pub fn new_browser_tab(
        self: &Arc<Self>,
        url: String,
        pane: Option<PaneId>,
        size: Option<(u16, u16)>,
    ) -> anyhow::Result<Arc<Surface>> {
        let target = {
            let state = self.state.lock().unwrap();
            match pane {
                Some(id) => {
                    if !state.panes.contains_key(&id) {
                        anyhow::bail!("unknown pane {id}");
                    }
                    Some(id)
                }
                None => state.active_pane(),
            }
        };
        let Some(target) = target else {
            let surface = self.spawn_browser_surface(url, size);
            let (pane_id, pane) = self.make_pane(surface.id);
            let screen_id = self.next_id();
            let ws_id = self.next_id();
            {
                let mut state = self.state.lock().unwrap();
                let name = format!("{}", state.workspaces.len() + 1);
                state.panes.insert(pane_id, pane);
                state.workspaces.push(Workspace {
                    id: ws_id,
                    name,
                    screens: vec![Screen {
                        id: screen_id,
                        name: None,
                        root: Node::Leaf(pane_id),
                        active_pane: pane_id,
                        zoomed: None,
                    }],
                    active_screen: 0,
                    color: None,
                    icon: None,
                });
                state.active_workspace = state.workspaces.len() - 1;
            }
            self.emit(MuxEvent::TreeChanged);
            self.reap_if_dead(&surface);
            return Ok(surface);
        };

        let size = size.or_else(|| self.pane_size(target));
        let surface = self.spawn_browser_surface(url, size);
        let active_at = self.next_active_at();
        let attached = {
            let mut state = self.state.lock().unwrap();
            match state.panes.get_mut(&target) {
                Some(pane) => {
                    pane.tabs.push(surface.id);
                    pane.active_tab = pane.tabs.len() - 1;
                    pane.active_at = active_at;
                    true
                }
                None => {
                    state.surfaces.remove(&surface.id);
                    false
                }
            }
        };
        if !attached {
            surface.kill();
            anyhow::bail!("pane disappeared while creating browser tab");
        }
        self.emit(MuxEvent::TreeChanged);
        self.reap_if_dead(&surface);
        Ok(surface)
    }

    pub fn adopt_browser_target(
        self: &Arc<Self>,
        opener_surface: SurfaceId,
        target_id: String,
        url: String,
        runtime: Arc<BrowserRuntime>,
    ) -> bool {
        let (pane_id, size) = {
            let state = self.state.lock().unwrap();
            let Some(pane_id) = state.pane_of(opener_surface) else {
                return false;
            };
            let size = state.surfaces.get(&opener_surface).map(|surface| surface.size());
            (pane_id, size)
        };
        let id = self.next_id();
        let mut opts = self.surface_options.lock().unwrap().clone();
        self.refresh_socket_env(&mut opts);
        let size = size.unwrap_or((opts.cols, opts.rows));
        let cell_pixels = *self.cell_pixels.lock().unwrap();
        let surface = browser::new_surface(id, url.clone(), size, cell_pixels, &opts);
        let active_at = self.next_active_at();
        let attached = {
            let mut state = self.state.lock().unwrap();
            let Some(pane) = state.panes.get_mut(&pane_id) else {
                return false;
            };
            pane.tabs.push(surface.id);
            pane.active_tab = pane.tabs.len() - 1;
            pane.active_at = active_at;
            state.surfaces.insert(surface.id, surface.clone());
            true
        };
        if !attached {
            surface.kill();
            return false;
        }
        self.emit(MuxEvent::TreeChanged);
        self.start_browser_bootstrap(
            surface,
            BrowserBootstrap::ExistingTarget { target_id, url },
            Some(runtime),
        );
        true
    }

    /// Working directory of a pane's active surface, if reported.
    fn pane_cwd(&self, pane: PaneId) -> Option<String> {
        let surface = {
            let state = self.state.lock().unwrap();
            let active = state.panes.get(&pane)?.active_surface()?;
            state.surfaces.get(&active).cloned()
        };
        surface.and_then(|s| s.pwd())
    }

    /// Best-known working directory of a pane's active tab: the shell's
    /// live OSC 7 report when available, otherwise the directory the
    /// surface was spawned in. Unlike [`Self::pane_cwd`] (OSC 7 only),
    /// this is what worktree resolution needs — a shell that never
    /// reports OSC 7 (a bare `cat`, a fresh non-reporting shell) still
    /// resolves its spawn repository (issue #77).
    fn pane_surface_cwd(&self, pane: PaneId) -> Option<String> {
        let surface = {
            let state = self.state.lock().unwrap();
            let active = state.panes.get(&pane)?.active_surface()?;
            state.surfaces.get(&active).cloned()
        };
        surface.and_then(|s| s.cwd())
    }

    /// Current cell size of a pane's active surface.
    fn pane_size(&self, pane: PaneId) -> Option<(u16, u16)> {
        let state = self.state.lock().unwrap();
        let active = state.panes.get(&pane)?.active_surface()?;
        state.surfaces.get(&active).map(|s| s.size())
    }

    /// Split the screen containing `target`, putting a new single-tab
    /// pane after it. Returns the new pane's surface. `size` is the
    /// expected content size of the new pane, when the caller knows it.
    pub fn split(
        self: &Arc<Self>,
        target: PaneId,
        dir: SplitDir,
        size: Option<(u16, u16)>,
    ) -> anyhow::Result<Arc<Surface>> {
        // Issue #76 override path, no worktree.
        self.split_with_overrides(target, dir, size, None, None)
    }

    /// Issue #76: [`Self::split`] with explicit spawn overrides for the
    /// new pane's first tab. The optional `worktree` is recorded on the
    /// new pane so a subsequent `pane worktree list` sees it
    /// (issue #77 AC4, the `split --exec --branch` composition).
    pub fn split_with_overrides(
        self: &Arc<Self>,
        target: PaneId,
        dir: SplitDir,
        size: Option<(u16, u16)>,
        overrides: Option<&SpawnOverrides>,
        worktree: Option<&crate::worktree::WorktreeRecord>,
    ) -> anyhow::Result<Arc<Surface>> {
        let cwd = self.pane_cwd(target);
        // Halve the split axis as a fallback estimate; the frontend sends
        // the exact size on its next layout pass.
        let size = size.or_else(|| {
            self.pane_size(target).map(|(cols, rows)| match dir {
                SplitDir::Right => ((cols.saturating_sub(1) / 2).max(1), rows),
                SplitDir::Down => (cols, (rows.saturating_sub(1) / 2).max(1)),
            })
        });
        let surface = self.spawn_surface(cwd, size, overrides)?;
        let pane_id = self.next_id();
        let active_at = self.next_active_at();
        let mut done = false;
        {
            let mut state = self.state.lock().unwrap();
            'outer: for ws in state.workspaces.iter_mut() {
                for screen in ws.screens.iter_mut() {
                    if screen.root.split_leaf(target, dir, pane_id) {
                        screen.active_pane = pane_id;
                        screen.zoomed = None;
                        done = true;
                        break 'outer;
                    }
                }
            }
            if done {
                let mut pane = Pane {
                    id: pane_id,
                    name: None,
                    tabs: vec![surface.id],
                    active_tab: 0,
                    active_at,
                    worktrees: Vec::new(),
                };
                if let Some(record) = worktree {
                    pane.worktrees.push(record.clone());
                }
                state.panes.insert(pane_id, pane);
            } else {
                state.surfaces.remove(&surface.id);
            }
        }
        if !done {
            surface.kill();
            anyhow::bail!("pane {target} not found");
        }
        self.emit(MuxEvent::TreeChanged);
        self.reap_if_dead(&surface);
        Ok(surface)
    }

    /// `split --branch <name>` (issue #77 AC4): create the worktree
    /// before spawning, so the NEW pane starts inside it and owns the
    /// record.
    pub fn split_with_worktree(
        self: &Arc<Self>,
        target: PaneId,
        dir: SplitDir,
        size: Option<(u16, u16)>,
        branch: &str,
        label: Option<String>,
    ) -> anyhow::Result<(Arc<Surface>, crate::worktree::WorktreeRecord)> {
        let start = self.pane_surface_cwd(target).ok_or_else(|| {
            anyhow::anyhow!("pane {target} has no working directory to resolve a repository from")
        })?;
        let record = self.create_worktree(&start, branch, label)?;
        let mut overrides = SpawnOverrides::default();
        overrides.cwd = Some(record.path.clone());
        let surface =
            self.split_with_overrides(target, dir, size, Some(&overrides), Some(&record))?;
        Ok((surface, record))
    }

    /// Close one tab. When it was the pane's last tab, the pane collapses
    /// out of its split tree (and emptied screens/workspaces are removed).
    /// Issue #217: the single-tab spelling of [`Self::close_surfaces`], so
    /// every way a surface leaves the tree is purged exactly the same way.
    pub fn close_surface(&self, target: SurfaceId) {
        self.close_surfaces(vec![target]);
    }

    /// Close every surface in `tabs` (helper for tab/pane/screen/workspace
    /// close): the ONE point a surface leaves the tree. Emits events
    /// outside the lock.
    ///
    /// Issue #217: the purge of a surface's rows (see
    /// [`Self::purge_surface_rows`]) and its removal from the tree happen
    /// under the same state lock, purge first — so once a surface is gone
    /// from the tree its named-agent registration and durable notification
    /// rows (the ring plus every client's read mark) are gone too, never a
    /// step behind. The child is torn down once the lock is released.
    fn close_surfaces(&self, tabs: Vec<SurfaceId>) {
        let (removed, empty) = {
            let mut state = self.state.lock().unwrap();
            let mut removed = Vec::new();
            for surface in tabs {
                let Some(live) = state.surfaces.get(&surface).cloned() else {
                    continue;
                };
                self.purge_surface_rows(&live);
                remove_surface(&mut state, surface);
                removed.push(live);
            }
            (removed, state.workspaces.is_empty())
        };
        if !removed.is_empty() {
            for surface in &removed {
                surface.kill();
            }
            self.emit(MuxEvent::TreeChanged);
        }
        if empty {
            self.emit(MuxEvent::Empty);
        }
    }

    /// Issue #217: drop every row a surface owns outside the tree, for a
    /// surface that is closing, being reaped, or torn down with the
    /// session. Sealing it ([`Surface::seal`]) drops its named-agent
    /// registration — the name is reusable at once — and stops its reader
    /// thread feeding any further agent/notification rows; the purge then
    /// removes its durable notification ring and every client's read mark
    /// for it. Sealing first is what makes the purge final: nothing can
    /// write a row for the surface afterwards.
    ///
    /// Cheap, and safe under the state lock: the notification locks it
    /// takes are never held while acquiring the state lock.
    fn purge_surface_rows(&self, surface: &Surface) {
        surface.seal();
        self.forget_surface_notifications(surface.id);
    }

    /// Close a pane and every tab in it.
    pub fn close_pane(&self, target: PaneId) {
        let tabs = {
            let state = self.state.lock().unwrap();
            match state.panes.get(&target) {
                Some(pane) => pane.tabs.clone(),
                None => return,
            }
        };
        self.close_surfaces(tabs);
    }

    /// Issue #214: re-run a dead pane's recorded command in place. Spawns
    /// a fresh pty surface from the old active tab's recorded argv/env
    /// (the [`Surface::spawn_command`]/[`Surface::spawn_env`] recording —
    /// criterion 4 reuses that path instead of adding a second one),
    /// atomically swaps it into the pane's tab slot (same pane id, same
    /// tab index), kills the old surface, carries the tab name, and
    /// re-seeds the agent registration so a named agent survives at Hook
    /// authority with its state reset to `unknown` (criterion 3).
    ///
    /// The liveness/force gate lives in `server.rs`; this method performs
    /// only the already-authorized mutation.
    pub fn respawn_pane(self: &Arc<Self>, pane: PaneId) -> anyhow::Result<Arc<Surface>> {
        // 1. Resolve the pane's active surface and snapshot the replay
        //    data under the lock (the child spawn happens outside it).
        let (old, old_id, old_name, agent) = {
            let state = self.state.lock().unwrap();
            let Some(pane_ref) = state.panes.get(&pane) else {
                anyhow::bail!("unknown pane {pane}");
            };
            let Some(old_id) = pane_ref.active_surface() else {
                anyhow::bail!("pane {pane} has no active tab");
            };
            let Some(old) = state.surfaces.get(&old_id).cloned() else {
                anyhow::bail!("pane {pane} has no active tab");
            };
            let old_name = old.name();
            let agent = old.agent_report().and_then(|report| report.agent);
            (old, old_id, old_name, agent)
        };

        // 2. Snapshot the recorded argv/env and the best-known cwd. mtyx's
        //    own auto-injected socket keys are filtered out of the env —
        //    `refresh_socket_env` re-injects the daemon's live path at
        //    spawn, so a stale socket path can never ride into the fresh
        //    child (same rule `layout_doc` applies on export).
        let command = old.spawn_command();
        let extra_env: Vec<(String, String)> = old
            .spawn_env()
            .into_iter()
            .filter(|(key, _)| !crate::layout_doc::AUTO_ENV_KEYS.contains(&key.as_str()))
            .collect();
        let cwd = old.cwd().or_else(|| self.pane_cwd(pane));
        let size = self.pane_size(pane);
        let overrides = SpawnOverrides { command, extra_env, cwd };

        // 3. Spawn the replacement (this re-records the replayed argv on
        //    the new surface through the same spawn path).
        let new_surface = self.spawn_surface(None, size, Some(&overrides))?;

        // 4. Atomically swap it into the pane's tab slot. `active_tab` stays
        //    put when the old tab is still there; if `surface_exited` reaped
        //    it in the window above, push the fresh surface as a new active
        //    tab instead so the pane id still wins.
        {
            let mut state = self.state.lock().unwrap();
            state.surfaces.remove(&old_id);
            match state.panes.get_mut(&pane) {
                Some(pane_ref) => match pane_ref.tabs.iter_mut().find(|id| **id == old_id) {
                    Some(slot) => *slot = new_surface.id,
                    None => {
                        pane_ref.tabs.push(new_surface.id);
                        pane_ref.active_tab = pane_ref.tabs.len() - 1;
                    }
                },
                None => {
                    // The pane collapsed entirely in the window above (its
                    // last tab was reaped). Re-create it under the same id
                    // in a fresh workspace so the caller still gets its pane.
                    let active_at = self.next_active_at();
                    let pane_id = pane;
                    let screen_id = self.next_id();
                    let ws_id = self.next_id();
                    state.panes.insert(
                        pane_id,
                        Pane {
                            id: pane_id,
                            name: None,
                            tabs: vec![new_surface.id],
                            active_tab: 0,
                            active_at,
                            worktrees: Vec::new(),
                        },
                    );
                    let ws_name = format!("{}", state.workspaces.len() + 1);
                    state.workspaces.push(Workspace {
                        id: ws_id,
                        name: ws_name,
                        screens: vec![Screen {
                            id: screen_id,
                            name: None,
                            root: Node::Leaf(pane_id),
                            active_pane: pane_id,
                            zoomed: None,
                        }],
                        active_screen: 0,
                        color: None,
                        icon: None,
                    });
                    state.active_workspace = state.workspaces.len() - 1;
                }
            }
        }
        self.emit(MuxEvent::TreeChanged);

        // 5. Kill the old surface: force-kills a live child under `--force`,
        //    and for a dead child SIGTERMs its pty process group so orphan
        //    descendants holding the slave open drain and EOF (the old id is
        //    already out of `state.surfaces`, so its `surface_exited` no-ops).
        old.kill();

        // 6. Carry the tab name.
        if old_name.is_some() {
            new_surface.set_name(old_name);
        }

        // 7. Retain the agent registration: name at Hook authority, state
        //    reset to `unknown` (exactly the fresh `agent-register` shape).
        if let Some(name) = agent {
            self.report_agent(
                new_surface.id,
                AgentState::Unknown,
                AgentStateSource::Hook,
                None,
                Some(name),
                None,
            );
        }

        // 8. Exit-before-attach window (same as new-tab).
        self.reap_if_dead(&new_surface);
        Ok(new_surface)
    }

    /// Close a screen and every pane/tab in it.
    pub fn close_screen(&self, target: ScreenId) -> bool {
        let tabs = {
            let state = self.state.lock().unwrap();
            let Some(screen) =
                state.workspaces.iter().flat_map(|ws| ws.screens.iter()).find(|s| s.id == target)
            else {
                return false;
            };
            screen_tabs(&state, screen)
        };
        self.close_surfaces(tabs);
        true
    }

    /// Close a workspace and every screen/pane/tab in it.
    pub fn close_workspace(&self, target: WorkspaceId) -> bool {
        let tabs = {
            let state = self.state.lock().unwrap();
            let Some(ws) = state.workspaces.iter().find(|ws| ws.id == target) else {
                return false;
            };
            ws.screens.iter().flat_map(|screen| screen_tabs(&state, screen)).collect::<Vec<_>>()
        };
        self.close_surfaces(tabs);
        true
    }

    /// Worktree-child workspaces of `target` (issue #100): every other
    /// workspace holding a pane that lives under a worktree recorded by
    /// one of `target`'s panes. A pane counts as living in the worktree
    /// when its own `Pane::worktrees` record or one of its tabs'
    /// best-known cwd (the shell's OSC 7 report, else the spawn cwd)
    /// resolves under an owned worktree path. The heuristic is
    /// deliberately simple: detection only sees worktrees this session
    /// created via the `pane-worktree-*` / `--branch` flows, and paths
    /// compare lexically with no filesystem access - a same-named
    /// sibling directory (`repo.feat-x2`) never matches `repo.feat-x`.
    pub fn worktree_children(&self, target: WorkspaceId) -> Vec<WorktreeChild> {
        let state = self.state.lock().unwrap();
        let Some(parent) = state.workspaces.iter().find(|ws| ws.id == target) else {
            return Vec::new();
        };
        // Worktrees the parent's panes created/own (absolute, normalised).
        let owned: Vec<&crate::worktree::WorktreeRecord> = workspace_pane_ids(parent)
            .iter()
            .filter_map(|id| state.panes.get(id))
            .flat_map(|pane| pane.worktrees.iter())
            .collect();
        if owned.is_empty() {
            return Vec::new();
        }
        let mut children = Vec::new();
        for ws in state.workspaces.iter().filter(|ws| ws.id != target) {
            let mut matched: Option<&crate::worktree::WorktreeRecord> = None;
            let mut running_agent = false;
            for pane_id in workspace_pane_ids(ws) {
                let Some(pane) = state.panes.get(&pane_id) else { continue };
                // Recorded association: one of the pane's own worktrees
                // is a parent-pane worktree.
                if matched.is_none() {
                    matched = pane.worktrees.iter().find_map(|record| {
                        owned.iter().copied().find(|owner| path_is_under(&record.path, &owner.path))
                    });
                }
                // cwd heuristic: a tab's best-known working directory
                // lives inside a parent-pane worktree.
                for tab in &pane.tabs {
                    let Some(surface) = state.surfaces.get(tab) else { continue };
                    if matched.is_none() {
                        if let Some(cwd) = surface.cwd() {
                            matched = owned
                                .iter()
                                .copied()
                                .find(|owner| path_is_under(&cwd, &owner.path));
                        }
                    }
                    if !running_agent {
                        running_agent = surface.agent_report().is_some_and(|report| {
                            matches!(report.state, AgentState::Working | AgentState::Blocked)
                        });
                    }
                }
            }
            if let Some(owner) = matched {
                children.push(WorktreeChild {
                    workspace: ws.id,
                    name: ws.name.clone(),
                    worktree_path: owner.path.clone(),
                    worktree_branch: Some(owner.branch.clone()),
                    running_agent,
                });
            }
        }
        children
    }

    /// Close `target` with the worktree-child guard (issue #100):
    /// without `group`, the close proceeds but worktree-child
    /// workspaces survive and are reported, so they are never silently
    /// orphaned; with `group`, they close together with the parent.
    /// Returns `None` when `target` does not exist.
    pub fn close_workspace_reported(
        &self,
        target: WorkspaceId,
        group: bool,
    ) -> Option<CloseWorkspaceReport> {
        // Detect survivors BEFORE closing: detection walks the parent's
        // own panes, which the close is about to remove.
        let survivors = self.worktree_children(target);
        let target_name = self.with_state(|s| {
            s.workspaces.iter().find(|ws| ws.id == target).map(|ws| ws.name.clone())
        })?;
        if !self.close_workspace(target) {
            return None;
        }
        let mut report = CloseWorkspaceReport { closed: vec![(target, target_name)], survivors };
        if group {
            for child in std::mem::take(&mut report.survivors) {
                let name = child.name.clone();
                if self.close_workspace(child.workspace) {
                    report.closed.push((child.workspace, name));
                }
                // A child that vanished concurrently (another client
                // closed it first) is neither closed by us nor a
                // survivor; it is simply gone.
            }
        }
        Some(report)
    }

    pub fn rename_workspace(&self, target: WorkspaceId, name: String) -> bool {
        let renamed = {
            let mut state = self.state.lock().unwrap();
            match state.workspaces.iter_mut().find(|ws| ws.id == target) {
                Some(ws) => {
                    ws.name = name;
                    true
                }
                None => false,
            }
        };
        if renamed {
            self.emit(MuxEvent::TreeChanged);
        }
        renamed
    }

    pub fn set_workspace_color(&self, target: WorkspaceId, color: Option<Rgb>) -> bool {
        let changed = {
            let mut state = self.state.lock().unwrap();
            match state.workspaces.iter_mut().find(|ws| ws.id == target) {
                Some(ws) => {
                    ws.color = color;
                    true
                }
                None => false,
            }
        };
        if changed {
            self.emit(MuxEvent::TreeChanged);
        }
        changed
    }

    pub fn set_workspace_icon(&self, target: WorkspaceId, icon: Option<IconName>) -> bool {
        let changed = {
            let mut state = self.state.lock().unwrap();
            match state.workspaces.iter_mut().find(|ws| ws.id == target) {
                Some(ws) => {
                    ws.icon = icon;
                    true
                }
                None => false,
            }
        };
        if changed {
            self.emit(MuxEvent::TreeChanged);
        }
        changed
    }

    /// Emits `MuxEvent::Flash` for a workspace, for frontends to render a
    /// transient visual pulse (e.g. a manual "look here" signal). Doesn't
    /// mutate state, so no `TreeChanged` follows.
    pub fn trigger_flash(&self, workspace: WorkspaceId, surface: Option<SurfaceId>) -> bool {
        let exists = {
            let state = self.state.lock().unwrap();
            state.workspaces.iter().any(|ws| ws.id == workspace)
        };
        if exists {
            self.emit(MuxEvent::Flash { workspace, surface });
        }
        exists
    }

    /// Set a pane's user-visible name. An empty name clears it (the pane
    /// falls back to its active tab's title).
    pub fn rename_pane(&self, target: PaneId, name: String) -> bool {
        let renamed = {
            let mut state = self.state.lock().unwrap();
            match state.panes.get_mut(&target) {
                Some(pane) => {
                    pane.name = (!name.is_empty()).then_some(name);
                    true
                }
                None => false,
            }
        };
        if renamed {
            self.emit(MuxEvent::TreeChanged);
        }
        renamed
    }

    /// Set a tab's user-visible name. An empty name clears it (the tab
    /// falls back to its process title/number label).
    pub fn rename_surface(&self, target: SurfaceId, name: String) -> bool {
        let surface = self.state.lock().unwrap().surfaces.get(&target).cloned();
        let Some(surface) = surface else { return false };
        surface.set_name((!name.is_empty()).then_some(name));
        self.emit(MuxEvent::TreeChanged);
        true
    }

    /// Reports agent state directly on an existing surface reference (avoiding
    /// lookup races during initial surface spawn and registration).
    pub fn report_surface_agent(
        &self,
        surface: &Arc<Surface>,
        state: AgentState,
        source: AgentStateSource,
        session: Option<String>,
        agent: Option<String>,
        message: Option<String>,
    ) -> Option<AgentReport> {
        let previous = surface.agent_report().map(|r| r.state);
        let (report, applied) = surface.set_agent_report(state, source, session, agent, message)?;
        if applied {
            self.emit(MuxEvent::AgentStateChanged {
                surface: surface.id,
                previous,
                report: report.clone(),
            });
        }
        Some(report)
    }

    /// Reports agent state for a surface (see `spec/commands.md`). Returns
    /// the report now in effect, which may be unchanged from before if a
    /// lower-authority source tried to override a hook report or an
    /// ACTIVE OSC 7501 report (issue #176; a terminal OSC 7501 `done`
    /// report releases its precedence — see `Surface::set_agent_report`).
    pub fn report_agent(
        &self,
        target: SurfaceId,
        state: AgentState,
        source: AgentStateSource,
        session: Option<String>,
        agent: Option<String>,
        message: Option<String>,
    ) -> Option<AgentReport> {
        let surface = self.state.lock().unwrap().surfaces.get(&target).cloned()?;
        self.report_surface_agent(&surface, state, source, session, agent, message)
    }

    // ---- Issue #92: durable per-pane notifications + per-client read state.

    /// Allocate the next daemon-global monotonic notification id.
    fn next_notification_id(&self) -> u64 {
        self.next_notification_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Record a desktop notification for `surface` in its per-pane ring
    /// (issue #92). Returns the stored record. This is the durable side
    /// channel: it must be called alongside the unchanged
    /// `MuxEvent::OscNotification` desktop emission (see `surface.rs`),
    /// never instead of it.
    ///
    /// The ring is bounded at
    /// [`crate::notify::NOTIFICATION_RING_CAPACITY`]: pushing into a full
    /// ring evicts the oldest record. Because ids are monotonic and a
    /// client's read mark only moves forward, eviction only ages out
    /// notifications a lagging client could no longer selectively miss —
    /// it silently drops the oldest, which is the documented bound.
    pub fn record_notification(
        self: &Arc<Self>,
        surface: SurfaceId,
        title: String,
        body: String,
    ) -> crate::notify::NotificationRecord {
        let record = crate::notify::NotificationRecord {
            id: self.next_notification_id(),
            surface,
            title,
            body,
            timestamp_ms: crate::notify::now_ms(),
        };
        let mut rings = self.notifications.lock().unwrap();
        rings
            .entry(surface)
            .or_insert_with(crate::notify::NotificationRing::new)
            .push(record.clone());
        record
    }

    /// The stored notifications for one pane, oldest first (issue #92).
    /// Empty when the pane never emitted any or its ring aged out.
    pub fn notifications_for(&self, surface: SurfaceId) -> Vec<crate::notify::NotificationRecord> {
        let rings = self.notifications.lock().unwrap();
        rings.get(&surface).map(|ring| ring.records().cloned().collect()).unwrap_or_default()
    }

    /// All stored notifications across every pane, oldest first by id
    /// (issue #92) — the `--all` shape for a client that does not filter
    /// by surface.
    pub fn all_notifications(&self) -> Vec<crate::notify::NotificationRecord> {
        let rings = self.notifications.lock().unwrap();
        let mut records: Vec<_> = rings.values().flat_map(|ring| ring.records().cloned()).collect();
        records.sort_by_key(|r| r.id);
        records
    }

    /// A client's last-read notification id for one pane (issue #92).
    /// `None` means the client has never acked anything in that pane, so
    /// nothing is filtered out.
    pub fn client_read_mark(&self, client: &str, surface: SurfaceId) -> Option<u64> {
        self.notification_reads.lock().unwrap().get(client).and_then(|m| m.get(&surface).copied())
    }

    /// Notifications a client has not yet read, optionally restricted to
    /// one pane, oldest first by id (issue #92) — the replay slice for
    /// `subscribe`. `surface: None` covers every pane.
    pub fn unread_notifications(
        &self,
        client: &str,
        surface: Option<SurfaceId>,
    ) -> Vec<crate::notify::NotificationRecord> {
        let reads = self.notification_reads.lock().unwrap();
        let marks = reads.get(client);
        let mark_for = |s: SurfaceId| marks.and_then(|m| m.get(&s).copied()).unwrap_or(0);
        let rings = self.notifications.lock().unwrap();
        let mut records: Vec<_> = match surface {
            Some(s) => rings
                .get(&s)
                .map(|ring| ring.unread_after(mark_for(s)).cloned().collect())
                .unwrap_or_default(),
            None => rings
                .iter()
                .flat_map(|(s, ring)| ring.unread_after(mark_for(*s)).cloned())
                .collect(),
        };
        records.sort_by_key(|r| r.id);
        records
    }

    /// Stored notifications paired with whether `client` has not yet read
    /// each record (`record.id > last_read`), optionally restricted to one
    /// surface and/or unread-only, ordered by `id` ascending.
    pub fn list_notifications(
        &self,
        client: &str,
        surface: Option<SurfaceId>,
        unread_only: bool,
    ) -> Vec<(crate::notify::NotificationRecord, bool)> {
        let reads = self.notification_reads.lock().unwrap();
        let marks = reads.get(client);
        let mark_for = |s: SurfaceId| marks.and_then(|m| m.get(&s).copied()).unwrap_or(0);
        let rings = self.notifications.lock().unwrap();
        let mut records: Vec<_> = match surface {
            Some(s) => {
                let mark = mark_for(s);
                rings
                    .get(&s)
                    .map(|ring| {
                        ring.records()
                            .filter(|r| !unread_only || r.id > mark)
                            .map(|r| (r.clone(), r.id > mark))
                            .collect()
                    })
                    .unwrap_or_default()
            }
            None => rings
                .iter()
                .flat_map(|(s, ring)| {
                    let mark = mark_for(*s);
                    ring.records()
                        .filter(move |r| !unread_only || r.id > mark)
                        .map(move |r| (r.clone(), r.id > mark))
                })
                .collect(),
        };
        records.sort_by_key(|(r, _)| r.id);
        records
    }

    /// Mark notifications read for `client` (issue #92). With `id: None`
    /// the mark advances to the pane's latest stored id (ack all); with
    /// `id: Some(n)` it advances to `max(current, n)`, so re-acking an
    /// older id never rewinds the high-water mark while an id newer than
    /// anything stored still advances it (the client asserts it has seen
    /// it). `surface: None` applies to every pane that has stored
    /// notifications. Returns the (surface, new-mark) pairs written.
    pub fn ack_notifications(
        &self,
        client: &str,
        surface: Option<SurfaceId>,
        id: Option<u64>,
    ) -> Vec<(SurfaceId, u64)> {
        let latest: Vec<(SurfaceId, u64)> = {
            let rings = self.notifications.lock().unwrap();
            match surface {
                Some(s) => {
                    rings.get(&s).and_then(|r| r.latest_id()).map(|l| (s, l)).into_iter().collect()
                }
                None => rings.iter().filter_map(|(s, r)| r.latest_id().map(|l| (*s, l))).collect(),
            }
        };
        let mut applied = Vec::new();
        let mut reads = self.notification_reads.lock().unwrap();
        let marks = reads.entry(client.to_string()).or_default();
        for (s, pane_latest) in latest {
            // `--all` (id == None) acks the whole pane; an explicit id
            // advances to exactly that id (whether or not it is still
            // stored), never rewinding past the existing mark below.
            let target = id.unwrap_or(pane_latest);
            let entry = marks.entry(s).or_insert(0);
            if target > *entry {
                *entry = target;
                applied.push((s, target));
            }
        }
        applied
    }

    /// Drop a surface's notification ring and every client's read mark for
    /// it, so a long-lived daemon does not retain rows for panes that no
    /// longer exist. Issue #217: run for EVERY surface that leaves the tree
    /// (via [`Self::purge_surface_rows`], the close / reap / shutdown
    /// choke point) — previously only the reader thread's exit path called
    /// it, so an explicitly closed pane's rows lived on until (and unless)
    /// its child's EOF was observed. Read marks for OTHER panes are
    /// untouched, and the global id sequence is never rewound.
    fn forget_surface_notifications(&self, surface: SurfaceId) {
        self.notifications.lock().unwrap().remove(&surface);
        let mut reads = self.notification_reads.lock().unwrap();
        for marks in reads.values_mut() {
            marks.remove(&surface);
        }
    }

    /// Resolve an agent-verb target (issue #75): an exact match on a
    /// surface's reported agent name, else a numeric surface id, else an
    /// error. Duplicate names are ambiguous and rejected (disambiguate
    /// with surface ids). Names live as long as the pane has a report.
    pub fn resolve_agent_target(&self, target: &str) -> anyhow::Result<SurfaceId> {
        let state = self.state.lock().unwrap();
        let named: Vec<SurfaceId> = state
            .surfaces
            .iter()
            .filter_map(|(id, s)| {
                let name = s.agent_report().and_then(|r| r.agent)?;
                (name == target).then_some(*id)
            })
            .collect();
        match named.as_slice() {
            [id] => Ok(*id),
            _ if named.len() > 1 => anyhow::bail!(
                "ambiguous agent name {target:?} (surfaces {}); address one by surface id",
                named.iter().map(|id| id.to_string()).collect::<Vec<_>>().join(", ")
            ),
            _ => match target.parse::<SurfaceId>() {
                Ok(id) if state.surfaces.contains_key(&id) => Ok(id),
                Ok(id) => anyhow::bail!("unknown agent {target:?} (surface {id} does not exist)"),
                Err(_) => anyhow::bail!("unknown agent {target:?}"),
            },
        }
    }

    /// Known agent-status records, optionally filtered by surface or state.
    pub fn list_agents(
        &self,
        surface: Option<SurfaceId>,
        state: Option<AgentState>,
    ) -> Vec<(SurfaceId, AgentReport)> {
        self.state
            .lock()
            .unwrap()
            .surfaces
            .iter()
            .filter(|(id, _)| surface.map_or(true, |filter| filter == **id))
            .filter_map(|(id, s)| s.agent_report().map(|report| (*id, report)))
            .filter(|(_, report)| state.map_or(true, |filter| filter == report.state))
            .collect()
    }

    /// Ambient agent-detection settings (issue #78 AC7).
    pub fn set_agent_detection(&self, settings: DetectionSettings) {
        *self.agent_detection.lock().unwrap() = settings;
    }

    pub fn agent_detection(&self) -> DetectionSettings {
        *self.agent_detection.lock().unwrap()
    }

    /// Add a user pattern on top of the bundled registry. Validates the
    /// pattern and rejects exact duplicates.
    pub fn agent_pattern_add(&self, pattern: AgentPattern) -> anyhow::Result<()> {
        pattern.validate().map_err(anyhow::Error::msg)?;
        let mut custom = self.custom_agent_patterns.lock().unwrap();
        if custom.iter().any(|p| p == &pattern) {
            anyhow::bail!(
                "pattern {:?} for agent {:?} is already registered",
                pattern.pattern,
                pattern.name
            );
        }
        custom.push(pattern);
        Ok(())
    }

    /// Remove every user-added pattern named `name`. Bundled patterns
    /// cannot be removed.
    pub fn agent_pattern_remove(&self, name: &str) -> anyhow::Result<()> {
        let mut custom = self.custom_agent_patterns.lock().unwrap();
        let before = custom.len();
        custom.retain(|p| p.name != name);
        if custom.len() == before {
            anyhow::bail!(
                "no user pattern for agent {name:?} (bundled patterns cannot be removed)"
            );
        }
        Ok(())
    }

    /// The effective pattern registry: bundled patterns plus user adds.
    pub fn agent_pattern_list(&self) -> anyhow::Result<Vec<AgentPattern>> {
        let mut all = crate::agent_detect::bundled_patterns()?;
        all.extend(self.custom_agent_patterns.lock().unwrap().iter().cloned());
        Ok(all)
    }

    /// Issue #85: one read-only readiness snapshot for a surface — the
    /// pair of observations a headless orchestrator needs to tell a
    /// completed spawn from a silent partial launch. Observation only:
    /// it takes the terminal lock, reads `/proc`, and mutates nothing.
    ///
    /// * `prompt_seen` is true once the pane's visible screen shows a
    ///   recognised resting prompt ([`crate::agent_state_classify`]'s
    ///   `Idle` markers — `$ `, `# `, `pi> `, `codex>`, …) **or** the
    ///   ambient agent detector identifies an agent (its own prompt is
    ///   the marker). This is the "shell/agent came up" half.
    /// * `child` is the pane PTY's process-tree child that is actually
    ///   running — the most-recently-spawned entry of the PTY child plus
    ///   its descendants (`agent_detect::collect_process_evidence`),
    ///   which is the direct shell for a bare pane and the spawned
    ///   command once `send` has run it. This is the "the spawned
    ///   command is running" half.
    ///
    /// A surface is `ready` only when BOTH hold; the caller decides
    /// when to give up (see `Command::WaitReady`).
    pub fn surface_readiness(&self, surface: &Arc<Surface>) -> SurfaceReadiness {
        if surface.kind() != crate::SurfaceKind::Pty {
            return SurfaceReadiness::default();
        }
        // Process half: the child tree under the PTY. `collect_process_evidence`
        // already walks the direct child + every descendant and reads
        // comm/cmdline; a dead child leaves it empty.
        let evidence = crate::agent_detect::collect_process_evidence(surface.child_pid());
        let child = evidence
            .iter()
            // Prefer the most-recently-spawned process (the actual
            // command once a shell has exec'd/forks it), matching
            // `agent_detect`'s tie-break; a bare shell only ever has
            // itself, so this degrades to the shell.
            .max_by_key(|e| e.starttime)
            .map(|e| ReadinessChild { pid: e.pid, comm: e.comm.clone() });
        // Screen half: a recognised resting prompt, or an agent the
        // detector identifies. Both reuse existing detectors rather than
        // introducing a third prompt grammar. The pure `detect` function
        // is called directly (NOT `detect_agent`, which caches the result
        // and emits `TreeChanged`) so this probe stays mutation-free.
        let screen = surface.try_with_terminal(|t| t.plain_text()).ok().and_then(|r| r.ok());
        let prompt_seen = match screen {
            Some(text) => {
                let settings = self.agent_detection();
                let detected_agent = if settings.enabled {
                    self.agent_pattern_list()
                        .ok()
                        .map(|patterns| {
                            crate::agent_detect::detect(
                                &evidence,
                                &text,
                                &patterns,
                                settings.min_confidence,
                            )
                            .agent
                        })
                        .unwrap_or_default()
                } else {
                    // Detection disabled by configuration: fall back to
                    // the last cached detection, if any.
                    surface.detected_agent().map(|d| d.agent).unwrap_or_default()
                };
                let named_agent = !detected_agent.is_empty() && detected_agent != "unknown";
                // `classify_signal` is a pure function of (agent, screen)
                // and returns `Idle` for a resting prompt of the detected
                // agent's bucket (or `generic` shells).
                let signal = crate::agent_state_classify::classify_signal(&detected_agent, &text);
                named_agent
                    || matches!(signal, crate::agent_state_classify::StateSignal::Idle)
                    || screen_shows_shell_prompt(&text)
            }
            None => false,
        };
        SurfaceReadiness { prompt_seen, child }
    }

    /// Issue #93: the surface's *effective* lifecycle state for the
    /// blocked-send gate, resolved under the existing authority rules.
    ///
    /// Precedence mirrors [`Surface::set_agent_report`]: an explicit
    /// `socket`/`hook` report is authoritative, and a screen-derived
    /// (`Detected`) classification only counts when no report exists
    /// yet. A live screen classification is computed on demand so a
    /// pane parked at an approval dialog is caught even without a hook
    /// — the #96 classifier is conservative (never returns `Blocked`
    /// from ambiguous or shell-only text).
    ///
    /// Returns `(state, source_label, seq)` where `seq` is the
    /// per-surface state-change sequence of the report backing `state`
    /// (`0` for a purely screen-derived state, which has no stored
    /// sequence).
    pub fn effective_agent_state(
        &self,
        surface: &Arc<Surface>,
    ) -> (crate::AgentState, &'static str, u64) {
        // An explicit report (any tier) wins outright: `Blocked` from a
        // hook/socket/detected report is authoritative, and a non-blocked
        // report keeps the pane ungated per the plan's authority rules.
        if let Some(report) = surface.agent_report() {
            return (report.state, report.source.as_str(), report.state_seq);
        }
        // No report at all: fall back to a fresh (mutation-free) screen
        // classification. This mirrors `detect_on_surface`'s screen half
        // but does not cache or publish anything.
        let settings = self.agent_detection();
        if !settings.enabled || surface.kind() != crate::SurfaceKind::Pty {
            return (crate::AgentState::Unknown, "none", 0);
        }
        let Ok(patterns) = self.agent_pattern_list() else {
            return (crate::AgentState::Unknown, "none", 0);
        };
        let Ok(screen) = surface.try_with_terminal(|t| t.plain_text()) else {
            return (crate::AgentState::Unknown, "none", 0);
        };
        let Ok(screen) = screen else {
            return (crate::AgentState::Unknown, "none", 0);
        };
        let detection =
            crate::agent_detect::detect(&[], &screen, &patterns, settings.min_confidence);
        let state = crate::agent_state_classify::classify_agent_state(&detection.agent, &screen);
        (state, "detected", 0)
    }

    /// Run ambient detection on one surface (issue #78 AC1): collect
    /// process + screen evidence, score it against the registry, cache
    /// the result on the surface, and emit `TreeChanged` so frontends
    /// re-snapshot (`pane_json` exposes `agent_name`).
    pub fn detect_agent(&self, surface: SurfaceId) -> anyhow::Result<Detection> {
        let settings = self.agent_detection();
        if !settings.enabled {
            anyhow::bail!("agent detection disabled by configuration");
        }
        let surface =
            self.surface(surface).ok_or_else(|| anyhow::anyhow!("unknown surface {surface}"))?;
        let detection = self.detect_on_surface(&surface)?;
        // Issue #96/#140: publish a screen-derived state only when the
        // classifier found an unambiguous `blocked`/`working` marker.
        // Issue #140 moved this publish from the `Detected` tier to the
        // new lowest `Heuristic` tier — the screen classifier IS the
        // heuristic layer (the `Detected` tier stays with the OSC 9/777
        // notification watcher in `surface.rs`). The authority rules in
        // `Surface::set_agent_report` reject a `Heuristic` report while
        // a `Detected`/`Socket`/`Hook` report is current, so this can
        // never override a self-report or an OSC observation; and the
        // `blocked`/`working`-only gate keeps it from downgrading one to
        // `idle`/`unknown` either.
        if matches!(detection.screen_state, crate::AgentState::Blocked | crate::AgentState::Working)
        {
            self.report_agent(
                surface.id,
                detection.screen_state,
                crate::AgentStateSource::Heuristic,
                None,
                None,
                None,
            );
        }
        surface.set_detected_agent(detection.clone());
        self.emit(MuxEvent::TreeChanged);
        Ok(detection)
    }

    /// Run detection on every live surface (issue #78 AC2).
    pub fn detect_all_agents(&self) -> anyhow::Result<Vec<(SurfaceId, Detection)>> {
        if !self.agent_detection().enabled {
            anyhow::bail!("agent detection disabled by configuration");
        }
        let ids: Vec<SurfaceId> = self.with_state(|s| s.surfaces.keys().copied().collect());
        ids.into_iter().map(|id| Ok((id, self.detect_agent(id)?))).collect()
    }

    /// One heuristic-detection pass over every live PTY surface (issue
    /// #140 AC1), driven by [`Self::enable_heuristic_polling`]'s thread.
    /// Wider publish policy than the manual `detect-agent` path's
    /// blocked/working-only gate: a `Heuristic`-tier report is published
    /// when the classifier says `Blocked`/`Working` OR when it says
    /// `Idle` and the agent is identified (`!= "unknown"`/`"generic"`)
    /// — this lights the idle chip on a real agent's resting prompt
    /// (`pi> `) without putting chips on bare shells. `Unknown` never
    /// publishes. Publish-side dedup keeps a steady screen quiet:
    ///   1. skip the whole surface when `(agent, screen_state)` matches
    ///      the cached detection (no report attempt, no `TreeChanged`);
    ///   2. skip `report_agent` when the current report is already
    ///      `Heuristic` with the same state (equal-tier overwrite would
    ///      otherwise re-emit `AgentStateChanged` every tick).
    /// Higher-tier reports (`Detected`/`Socket`/`Hook`) win for free:
    /// `Surface::set_agent_report` rejects `Heuristic` while any of them
    /// is current.
    pub fn poll_agent_heuristics(&self) {
        if !self.agent_detection().enabled {
            return;
        }
        let surfaces: Vec<Arc<Surface>> =
            self.with_state(|s| s.surfaces.values().cloned().collect());
        for surface in surfaces {
            if surface.kind() != crate::SurfaceKind::Pty {
                continue;
            }
            let Ok(detection) = self.detect_on_surface(&surface) else { continue };
            // Dedup (1): an unchanged (agent, state) observation is a
            // no-op — no events, no terminal re-lock churn.
            let unchanged = surface.detected_agent().is_some_and(|cached| {
                cached.agent == detection.agent && cached.screen_state == detection.screen_state
            });
            if unchanged {
                continue;
            }
            let publish = match detection.screen_state {
                AgentState::Blocked | AgentState::Working => true,
                AgentState::Idle => detection.agent != "unknown" && detection.agent != "generic",
                AgentState::Unknown | AgentState::Done => false,
            };
            if publish {
                // Dedup (2): belt-and-braces on top of (1), so a cached
                // detection can never re-emit an identical report.
                let already_reported = surface.agent_report().is_some_and(|r| {
                    r.source == AgentStateSource::Heuristic && r.state == detection.screen_state
                });
                if !already_reported {
                    self.report_agent(
                        surface.id,
                        detection.screen_state,
                        AgentStateSource::Heuristic,
                        None,
                        None,
                        None,
                    );
                }
            }
            surface.set_detected_agent(detection);
            self.emit(MuxEvent::TreeChanged);
        }
    }

    /// Evidence collection + scoring for one surface, shared by
    /// `detect-agent` and `detect-agents`.
    fn detect_on_surface(&self, surface: &Arc<Surface>) -> anyhow::Result<Detection> {
        let settings = self.agent_detection();
        let patterns = self.agent_pattern_list()?;
        if surface.kind() != crate::SurfaceKind::Pty {
            return Ok(Detection::unknown(
                "browser surface: no PTY process tree or screen to scan",
            ));
        }
        // A mtyxd-remote surface's local child is the ssh transport, not
        // the pane's real processes — skip process evidence there; the
        // screen half (the VT is local) may still match.
        let remote = surface.remote_spec().is_some();
        let process = if remote {
            Vec::new()
        } else {
            crate::agent_detect::collect_process_evidence(surface.child_pid())
        };
        let screen = surface.try_with_terminal(|t| t.plain_text())??;
        let mut detection =
            crate::agent_detect::detect(&process, &screen, &patterns, settings.min_confidence);
        // Issue #96: classify the screen text into a lifecycle state,
        // using the agent detection just resolved (or `"unknown"` /
        // `"generic"` when nothing matched). `screen_state` is
        // informational for the caller; `detect_agent` publishes it as a
        // `Detected`-tier report when it is `blocked`/`working`.
        detection.screen_state =
            crate::agent_state_classify::classify_agent_state(&detection.agent, &screen);
        if remote && detection.is_unknown() {
            detection.evidence =
                "remote surface: process tree not local; no screen marker matched".to_string();
        }
        Ok(detection)
    }

    /// Set the operator-configured worktree path pattern (issue #77
    /// AC6). `None` (or never called) keeps the default
    /// `<repo>/../<repo>.<branch>/`. Called from `mux-tui`'s `run_server`
    /// after `config::load()`, mirroring `set_resolved_chrome`.
    pub fn set_worktree_pattern(&self, pattern: Option<String>) {
        *self.worktree_pattern.lock().unwrap() = pattern;
    }

    fn worktree_pattern(&self) -> String {
        self.worktree_pattern
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| crate::worktree::DEFAULT_PATTERN.to_string())
    }

    /// Create the git worktree for `branch` rooted at the repository
    /// containing `start_cwd`. Runs git OUTSIDE the state lock; on any
    /// failure nothing is recorded and the caller's cwd is untouched
    /// (issue #77 AC7).
    fn create_worktree(
        &self,
        start_cwd: &str,
        branch: &str,
        label: Option<String>,
    ) -> anyhow::Result<crate::worktree::WorktreeRecord> {
        use crate::worktree;

        let repo_root = worktree::find_repo_root(Path::new(start_cwd))
            .ok_or_else(|| anyhow::anyhow!("{start_cwd:?} is not inside a git repository"))?;
        let path = worktree::resolve_worktree_path(&repo_root, &self.worktree_pattern(), branch)?;
        worktree::git_worktree_add(&repo_root, branch, &path)?;
        Ok(crate::worktree::WorktreeRecord {
            branch: branch.to_string(),
            path: path.to_string_lossy().into_owned(),
            label,
            created_at_ms: crate::surface::now_ms(),
        })
    }

    /// `pane worktree create` (issue #77 AC1): create the worktree for
    /// `branch`, record it on the pane, and `cd` the pane's active tab
    /// into it. On failure (dirty tree, bad branch, no repository) the
    /// error propagates and the pane is left untouched (AC7).
    pub fn pane_worktree_create(
        self: &Arc<Self>,
        pane: PaneId,
        branch: &str,
        label: Option<String>,
    ) -> anyhow::Result<crate::worktree::WorktreeRecord> {
        let surface = {
            let state = self.state.lock().unwrap();
            let Some(p) = state.panes.get(&pane) else { anyhow::bail!("unknown pane {pane}") };
            let active = p
                .active_surface()
                .ok_or_else(|| anyhow::anyhow!("pane {pane} has no active tab"))?;
            state.surfaces.get(&active).cloned()
        };
        let Some(surface) = surface else { anyhow::bail!("pane {pane} has no active surface") };
        if surface.kind() != crate::SurfaceKind::Pty {
            anyhow::bail!("pane {pane}'s active tab is not a pty surface");
        }
        let cwd = surface
            .cwd()
            .ok_or_else(|| anyhow::anyhow!("pane {pane} has no working directory yet"))?;
        let record = self.create_worktree(&cwd, branch, label)?;
        {
            let mut state = self.state.lock().unwrap();
            let Some(p) = state.panes.get_mut(&pane) else { anyhow::bail!("unknown pane {pane}") };
            p.worktrees.push(record.clone());
        }
        // Same live `cd` the persist path uses (restore_tab): the pane
        // keeps its shell, it just moves into the worktree. Best-effort:
        // a dead pty keeps the record, which list/remove still manage.
        let _ = surface.write_bytes(
            format!("cd {} && clear\n", crate::persist::shell_quote(&record.path)).as_bytes(),
        );
        self.emit(MuxEvent::TreeChanged);
        Ok(record)
    }

    /// `pane worktree list` (issue #77 AC2): every worktree attached to
    /// the pane over its lifetime, in creation order.
    pub fn pane_worktree_list(
        &self,
        pane: PaneId,
    ) -> anyhow::Result<Vec<crate::worktree::WorktreeRecord>> {
        let state = self.state.lock().unwrap();
        let Some(p) = state.panes.get(&pane) else { anyhow::bail!("unknown pane {pane}") };
        Ok(p.worktrees.clone())
    }

    /// `pane worktree remove` (issue #77 AC3): `git worktree remove` +
    /// `prune`, then drop the record. Refuses (error, no force flag)
    /// while the pane's working directory sits inside the target
    /// worktree; a dirty worktree fails via git's own error.
    pub fn pane_worktree_remove(
        self: &Arc<Self>,
        pane: PaneId,
        branch: &str,
    ) -> anyhow::Result<()> {
        use crate::worktree;

        let (record, cwd) = {
            let state = self.state.lock().unwrap();
            let Some(p) = state.panes.get(&pane) else { anyhow::bail!("unknown pane {pane}") };
            let Some(record) = p.worktrees.iter().find(|w| w.branch == branch) else {
                anyhow::bail!("no worktree for branch {branch:?} on pane {pane}")
            };
            let record = record.clone();
            let cwd = p.active_surface().and_then(|s| state.surfaces.get(&s)).and_then(|s| s.cwd());
            (record, cwd)
        };
        if cwd.as_deref().is_some_and(|cwd| Path::new(cwd).starts_with(record.path.as_str())) {
            anyhow::bail!("pane {pane} is inside {}; cd elsewhere before removing it", record.path);
        }
        // Resolve the MAIN repository through the worktree's own `.git`
        // pointer so remove/prune run from a stable repo context even if
        // the pane has since cd'd away.
        let root = worktree::main_repo_root(Path::new(&record.path)).ok_or_else(|| {
            anyhow::anyhow!("could not resolve the main repository for worktree {}", record.path)
        })?;
        worktree::git_worktree_remove(&root, Path::new(&record.path))?;
        worktree::git_worktree_prune(&root)?;
        {
            let mut state = self.state.lock().unwrap();
            if let Some(p) = state.panes.get_mut(&pane) {
                p.worktrees.retain(|w| w.branch != branch);
            }
        }
        self.emit(MuxEvent::TreeChanged);
        Ok(())
    }

    /// Set a screen's user-visible name. An empty name clears it (the
    /// screen falls back to its number).
    pub fn rename_screen(&self, target: ScreenId, name: String) -> bool {
        let renamed = {
            let mut state = self.state.lock().unwrap();
            match state
                .workspaces
                .iter_mut()
                .flat_map(|ws| ws.screens.iter_mut())
                .find(|s| s.id == target)
            {
                Some(screen) => {
                    screen.name = (!name.is_empty()).then_some(name);
                    true
                }
                None => false,
            }
        };
        if renamed {
            self.emit(MuxEvent::TreeChanged);
        }
        renamed
    }

    /// Reap a surface whose child exited before its tree insert completed.
    /// The exit handler sets the dead flag before calling `surface_exited`,
    /// whose `close_surface` finds nothing to remove in that window; the
    /// creator re-checks after the insert (a harmless no-op otherwise).
    fn reap_if_dead(&self, surface: &Arc<Surface>) {
        if surface.is_dead() {
            self.close_surface(surface.id);
        }
    }

    /// Called by a surface's reader thread when its child exits. The mux
    /// reaps the surface out of the tree itself (through the issue #217
    /// close choke point, which purges the surface's agent registration
    /// and notification rows), so frontends only need to drop their render
    /// state.
    ///
    /// The explicit notification purge stays as a safety net: a surface
    /// that left `state.surfaces` WITHOUT going through `close_surfaces`
    /// (the never-attached spawn-failure paths, which only `kill`) may
    /// still own rows its reader wrote before it was sealed; they are
    /// dropped here.
    pub fn surface_exited(&self, id: SurfaceId) {
        self.close_surface(id);
        self.forget_surface_notifications(id);
        self.emit(MuxEvent::SurfaceExited(id));
    }

    /// Make `pane` the active pane of its screen (and that screen and
    /// workspace active).
    pub fn focus_pane(&self, pane: PaneId) -> bool {
        let active_at = self.next_active_at();
        let found = {
            let mut state = self.state.lock().unwrap();
            match state.screen_of(pane) {
                Some((wi, si)) => {
                    state.active_workspace = wi;
                    let ws = &mut state.workspaces[wi];
                    ws.active_screen = si;
                    ws.screens[si].active_pane = pane;
                    stamp_pane(&mut state, pane, active_at);
                    true
                }
                None => false,
            }
        };
        if found {
            self.emit(MuxEvent::TreeChanged);
        }
        found
    }

    /// Toggle fullscreen zoom for a pane (default: the active pane).
    ///
    /// When zoomed, the pane occupies the entire screen area while the
    /// underlying split tree and floating-point ratios are preserved intact.
    /// Toggling again restores the previous split layout.
    ///
    /// Returns `Ok(true)` if zoomed, `Ok(false)` if unzoomed or a no-op
    /// (e.g. single-pane screens with no splits). Returns an error if the
    /// specified pane does not exist.
    pub fn toggle_zoom(&self, pane: Option<PaneId>) -> anyhow::Result<bool> {
        let is_zoomed = {
            let mut state = self.state.lock().unwrap();
            let target = match pane {
                Some(id) => {
                    if !state.panes.contains_key(&id) {
                        anyhow::bail!("unknown pane {id}");
                    }
                    id
                }
                None => match state.active_pane() {
                    Some(id) => id,
                    None => return Ok(false),
                },
            };
            let (wi, si) = state
                .screen_of(target)
                .ok_or_else(|| anyhow::anyhow!("pane {target} not found on any screen"))?;
            let screen = &mut state.workspaces[wi].screens[si];

            // Invariant: If screen has only 1 pane (no splits), return false / no-op.
            if matches!(screen.root, Node::Leaf(_)) {
                screen.zoomed = None;
                return Ok(false);
            }

            // Toggles screen.zoomed: if zoomed, sets None (unzoom); if unzoomed, sets Some(target).
            if screen.zoomed.is_some() {
                screen.zoomed = None;
                false
            } else {
                state.active_workspace = wi;
                state.workspaces[wi].active_screen = si;
                let screen = &mut state.workspaces[wi].screens[si];
                screen.zoomed = Some(target);
                screen.active_pane = target;
                true
            }
        };

        self.emit(MuxEvent::TreeChanged);
        Ok(is_zoomed)
    }

    /// Set the deepest split ratio in `dir` on the path to `pane`.
    pub fn set_ratio(&self, pane: PaneId, dir: SplitDir, ratio: f32) -> bool {
        let ratio = ratio.clamp(0.05, 0.95);
        let found = {
            let mut state = self.state.lock().unwrap();
            state
                .workspaces
                .iter_mut()
                .flat_map(|ws| ws.screens.iter_mut())
                .any(|screen| screen.root.set_deepest_ratio(pane, dir, ratio))
        };
        if found {
            self.emit(MuxEvent::TreeChanged);
        }
        found
    }

    /// Move an existing tab to `index` in `pane`. The surface is kept
    /// alive; if moving it empties the source pane, that pane collapses
    /// out of its split tree.
    pub fn move_tab(&self, surface: SurfaceId, pane: PaneId, index: usize) -> bool {
        let active_at = self.next_active_at();
        let moved = {
            let mut state = self.state.lock().unwrap();
            let moved = move_tab_in_state(&mut state, surface, pane, index);
            if moved {
                stamp_pane(&mut state, pane, active_at);
            }
            moved
        };
        if moved {
            self.emit(MuxEvent::TreeChanged);
        }
        moved
    }

    /// Reorder a workspace. The active workspace follows the moved entry.
    pub fn move_workspace(&self, workspace: WorkspaceId, index: usize) -> bool {
        let moved = {
            let mut state = self.state.lock().unwrap();
            let Some(old_idx) = state.workspaces.iter().position(|ws| ws.id == workspace) else {
                return false;
            };
            let new_idx = if index > old_idx { index.saturating_sub(1) } else { index };
            let new_idx = new_idx.min(state.workspaces.len().saturating_sub(1));
            if new_idx == old_idx {
                return false;
            }
            let active_id = state.workspaces.get(state.active_workspace).map(|ws| ws.id);
            let ws = state.workspaces.remove(old_idx);
            state.workspaces.insert(new_idx, ws);
            state.active_workspace = active_id
                .and_then(|id| state.workspaces.iter().position(|ws| ws.id == id))
                .unwrap_or_else(|| state.workspaces.len().saturating_sub(1));
            true
        };
        if moved {
            self.emit(MuxEvent::TreeChanged);
        }
        moved
    }

    /// Select a tab within a pane (default: the active pane) by index or
    /// relative delta.
    pub fn select_tab(&self, pane: Option<PaneId>, index: Option<usize>, delta: Option<isize>) {
        let active_at = self.next_active_at();
        {
            let mut state = self.state.lock().unwrap();
            let Some(target) = pane.or_else(|| state.active_pane()) else { return };
            let Some(pane) = state.panes.get_mut(&target) else { return };
            let len = pane.tabs.len();
            if len == 0 {
                return;
            }
            if let Some(index) = index {
                if index < len {
                    pane.active_tab = index;
                }
            } else if let Some(delta) = delta {
                pane.active_tab =
                    ((pane.active_tab as isize + delta).rem_euclid(len as isize)) as usize;
            }
            stamp_pane(&mut state, target, active_at);
        }
        self.emit(MuxEvent::TreeChanged);
    }

    /// Select a screen in the active workspace by index or relative delta.
    pub fn select_screen(&self, index: Option<usize>, delta: Option<isize>) {
        let active_at = self.next_active_at();
        {
            let mut state = self.state.lock().unwrap();
            let active = state.active_workspace;
            let Some(ws) = state.workspaces.get_mut(active) else { return };
            let len = ws.screens.len();
            if len == 0 {
                return;
            }
            if let Some(index) = index {
                if index < len {
                    ws.active_screen = index;
                }
            } else if let Some(delta) = delta {
                ws.active_screen =
                    ((ws.active_screen as isize + delta).rem_euclid(len as isize)) as usize;
            }
            if let Some(pane) = ws.active_screen_ref().map(|screen| screen.active_pane) {
                stamp_pane(&mut state, pane, active_at);
            }
        }
        self.emit(MuxEvent::TreeChanged);
    }

    /// Select a workspace by index or relative delta.
    pub fn select_workspace(&self, index: Option<usize>, delta: Option<isize>) {
        let active_at = self.next_active_at();
        {
            let mut state = self.state.lock().unwrap();
            let len = state.workspaces.len();
            if len == 0 {
                return;
            }
            if let Some(index) = index {
                if index < len {
                    state.active_workspace = index;
                }
            } else if let Some(delta) = delta {
                state.active_workspace =
                    ((state.active_workspace as isize + delta).rem_euclid(len as isize)) as usize;
            }
            if let Some(pane) = state
                .workspaces
                .get(state.active_workspace)
                .and_then(|ws| ws.active_screen_ref().map(|screen| screen.active_pane))
            {
                stamp_pane(&mut state, pane, active_at);
            }
        }
        self.emit(MuxEvent::TreeChanged);
    }

    /// Return the active surface id of the active pane of the active workspace, if any.
    pub fn active_surface(&self) -> Option<SurfaceId> {
        let state = self.state.lock().unwrap();
        let ws = state.workspaces.get(state.active_workspace)?;
        let screen = ws.active_screen_ref()?;
        let pane = state.panes.get(&screen.active_pane)?;
        pane.active_surface()
    }

    /// Return the active surface handle of the active pane of the active workspace, if any.
    pub fn active_surface_handle(&self) -> Option<Arc<Surface>> {
        let id = self.active_surface()?;
        self.surface(id)
    }
}

/// Spawn overrides for a layout tab's recorded argv/env/cwd. Browser and
/// remote tabs have no pty overrides — structure spawns a default shell
/// and `apply_layout_screen` fixes the tab up (or downgrades it loudly).
fn layout_tab_overrides(tab: &crate::layout_doc::LayoutTab) -> Option<SpawnOverrides> {
    match tab {
        crate::layout_doc::LayoutTab::Pty { command, env, cwd, .. } => Some(SpawnOverrides {
            command: command.clone(),
            extra_env: env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            cwd: cwd.clone(),
        }),
        _ => None,
    }
}

/// The pane index `split()` auto-creates for a subtree: its leftmost
/// leaf (replay only ever recurses down the "a" side of its root).
fn leftmost_layout_index(node: &crate::layout_doc::LayoutNode) -> usize {
    match node {
        crate::layout_doc::LayoutNode::Leaf { pane } => *pane,
        crate::layout_doc::LayoutNode::Split { a, .. } => leftmost_layout_index(a),
    }
}

fn leftmost_restore_index(node: &crate::persist::RestoreLayout) -> usize {
    match node {
        crate::persist::RestoreLayout::Leaf(index) => *index,
        crate::persist::RestoreLayout::Split { a, .. } => leftmost_restore_index(a),
    }
}

/// The restored pane for snapshot leaf `index`, or the lowest-numbered
/// restored pane when no leaf claims `index` (issue #196: a lookup, never
/// `HashMap` indexing, so a malformed snapshot cannot panic the daemon).
fn restored_pane(pane_ids: &HashMap<usize, PaneId>, index: usize) -> Option<PaneId> {
    pane_ids.get(&index).or_else(|| pane_ids.values().min()).copied()
}

fn restore_tab_overrides(tab: &crate::persist::RestoreTab<'_>) -> Option<SpawnOverrides> {
    tab.cwd.map(|cwd| SpawnOverrides {
        command: None,
        extra_env: Vec::new(),
        cwd: Some(cwd.to_string()),
    })
}

/// Every pane id in a workspace (all screens, in tree order).
fn workspace_pane_ids(ws: &Workspace) -> Vec<PaneId> {
    let mut panes = Vec::new();
    for screen in &ws.screens {
        screen.root.pane_ids(&mut panes);
    }
    panes
}

/// Lexical "path is inside `ancestor`" (or equals it): both sides are
/// absolute, already-normalised paths, so a component-wise prefix
/// check suffices - no filesystem access, no symlink resolution. A
/// sibling like `/repo.feat-x2` is NOT under `/repo.feat-x` (issue #100).
fn path_is_under(path: &str, ancestor: &str) -> bool {
    Path::new(path).starts_with(Path::new(ancestor))
}

/// Every surface in a screen (all panes, all tabs).
fn screen_tabs(state: &State, screen: &Screen) -> Vec<SurfaceId> {
    let mut pane_ids = Vec::new();
    screen.root.pane_ids(&mut pane_ids);
    pane_ids
        .iter()
        .filter_map(|id| state.panes.get(id))
        .flat_map(|pane| pane.tabs.iter().copied())
        .collect()
}

fn stamp_pane(state: &mut State, pane: PaneId, active_at: u64) {
    if let Some(pane) = state.panes.get_mut(&pane) {
        pane.active_at = active_at;
    }
}

fn most_recent_pane(state: &State, panes: &[PaneId]) -> Option<PaneId> {
    panes
        .iter()
        .filter_map(|id| state.panes.get(id).map(|pane| (*id, pane.active_at)))
        .max_by_key(|(_, active_at)| *active_at)
        .map(|(id, _)| id)
}

/// Remove one surface from the state: detach it from its
/// pane, and collapse emptied panes/screens/workspaces. Returns whether
/// anything was removed. Runs under the state lock.
fn remove_surface(state: &mut State, target: SurfaceId) -> Option<Arc<Surface>> {
    let removed = state.surfaces.remove(&target);
    let Some(pane_id) = state.pane_of(target) else {
        return removed;
    };
    let pane = state.panes.get_mut(&pane_id).expect("pane_of returned live id");
    let idx = pane.tabs.iter().position(|id| *id == target).expect("tab in pane");
    pane.tabs.remove(idx);
    if !pane.tabs.is_empty() {
        if pane.active_tab >= idx && pane.active_tab > 0 {
            pane.active_tab -= 1;
        }
        return removed;
    }

    // Last tab gone: the pane collapses out of its screen.
    state.panes.remove(&pane_id);
    let Some((wi, si)) = state.screen_of(pane_id) else {
        return removed;
    };
    let (was_active, root) = {
        let screen = &mut state.workspaces[wi].screens[si];
        let was_active = screen.active_pane == pane_id;
        let root = std::mem::replace(&mut screen.root, Node::Leaf(0));
        (was_active, root)
    };
    match root.remove_leaf(pane_id) {
        Some(root) => {
            let next_active = if was_active {
                let mut ids = Vec::new();
                root.pane_ids(&mut ids);
                most_recent_pane(state, &ids)
            } else {
                None
            };
            let screen = &mut state.workspaces[wi].screens[si];
            screen.root = root;
            if screen.zoomed == Some(pane_id)
                || matches!(screen.root, Node::Leaf(_))
                || screen.zoomed.map_or(false, |z| !screen.root.contains(z))
            {
                screen.zoomed = None;
            }
            if let Some(next) = next_active {
                screen.active_pane = next;
            }
            return removed;
        }
        None => {
            // Screen emptied: drop it from the workspace.
            let ws = &mut state.workspaces[wi];
            ws.screens.remove(si);
            ws.active_screen = ws.active_screen.min(ws.screens.len().saturating_sub(1));
            if !ws.screens.is_empty() {
                return removed;
            }
        }
    }

    // Workspace emptied too: drop it, keeping the active selection stable.
    let active_id = state.workspaces.get(state.active_workspace).map(|w| w.id);
    state.workspaces.remove(wi);
    state.active_workspace = active_id
        .and_then(|id| state.workspaces.iter().position(|w| w.id == id))
        .unwrap_or_else(|| state.workspaces.len().saturating_sub(1));
    removed
}

fn collapse_empty_pane(state: &mut State, pane_id: PaneId) {
    state.panes.remove(&pane_id);
    let Some((wi, si)) = state.screen_of(pane_id) else {
        return;
    };
    let (was_active, root) = {
        let screen = &mut state.workspaces[wi].screens[si];
        let was_active = screen.active_pane == pane_id;
        let root = std::mem::replace(&mut screen.root, Node::Leaf(0));
        (was_active, root)
    };
    match root.remove_leaf(pane_id) {
        Some(root) => {
            let next_active = if was_active {
                let mut ids = Vec::new();
                root.pane_ids(&mut ids);
                most_recent_pane(state, &ids)
            } else {
                None
            };
            let screen = &mut state.workspaces[wi].screens[si];
            screen.root = root;
            if screen.zoomed == Some(pane_id)
                || matches!(screen.root, Node::Leaf(_))
                || screen.zoomed.map_or(false, |z| !screen.root.contains(z))
            {
                screen.zoomed = None;
            }
            if let Some(next) = next_active {
                screen.active_pane = next;
            }
        }
        None => {
            let ws = &mut state.workspaces[wi];
            ws.screens.remove(si);
            ws.active_screen = ws.active_screen.min(ws.screens.len().saturating_sub(1));
            if !ws.screens.is_empty() {
                return;
            }
            let active_id = state.workspaces.get(state.active_workspace).map(|w| w.id);
            state.workspaces.remove(wi);
            state.active_workspace = active_id
                .and_then(|id| state.workspaces.iter().position(|w| w.id == id))
                .unwrap_or_else(|| state.workspaces.len().saturating_sub(1));
        }
    }
}

fn move_tab_in_state(
    state: &mut State,
    surface: SurfaceId,
    target_pane: PaneId,
    index: usize,
) -> bool {
    if !state.surfaces.contains_key(&surface) || !state.panes.contains_key(&target_pane) {
        return false;
    }
    let Some(source_pane) = state.pane_of(surface) else { return false };
    if source_pane == target_pane {
        let Some(pane) = state.panes.get_mut(&target_pane) else {
            return false;
        };
        let Some(old_idx) = pane.tabs.iter().position(|id| *id == surface) else {
            return false;
        };
        let new_idx = if index > old_idx { index.saturating_sub(1) } else { index };
        let new_idx = new_idx.min(pane.tabs.len().saturating_sub(1));
        if new_idx == old_idx {
            return false;
        }
        let tab = pane.tabs.remove(old_idx);
        pane.tabs.insert(new_idx, tab);
        pane.active_tab = new_idx;
        return true;
    }

    {
        let Some(source) = state.panes.get_mut(&source_pane) else {
            return false;
        };
        let Some(old_idx) = source.tabs.iter().position(|id| *id == surface) else {
            return false;
        };
        source.tabs.remove(old_idx);
        if !source.tabs.is_empty() && source.active_tab >= old_idx && source.active_tab > 0 {
            source.active_tab -= 1;
        }
    }

    if state.panes.get(&source_pane).is_some_and(|pane| pane.tabs.is_empty()) {
        collapse_empty_pane(state, source_pane);
    }

    let Some(target) = state.panes.get_mut(&target_pane) else {
        return false;
    };
    let new_idx = index.min(target.tabs.len());
    target.tabs.insert(new_idx, surface);
    target.active_tab = new_idx;
    if let Some((wi, si)) = state.screen_of(target_pane) {
        state.active_workspace = wi;
        let ws = &mut state.workspaces[wi];
        ws.active_screen = si;
        ws.screens[si].active_pane = target_pane;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A mux whose surfaces spawn PTY-free (issue #215): the structural
    /// tests below only need surfaces in the tree, and a kernel pty plus a
    /// real child per test bought nothing they assert on.
    fn test_mux() -> Arc<Mux> {
        Mux::new("test", crate::PipeTransport::new().options(SurfaceOptions::default()))
    }

    /// A real pty running a child that stays alive without doing anything.
    /// Unix is `/bin/cat`; Windows cannot spawn that path (issue #129). For
    /// the few tests that prove something about the spawned process itself.
    fn real_pty_mux() -> Arc<Mux> {
        let opts = SurfaceOptions {
            command: Some(crate::test_spawn::idle_child_argv()),
            ..Default::default()
        };
        Mux::new("test", opts)
    }

    /// Issue #85: the shell-prompt fallback. The VT plain formatter trims
    /// trailing spaces, so a real `$ ` prompt at end of line reads back
    /// as `$`; the fallback must still recognise it without matching
    /// arbitrary output.
    #[test]
    fn shell_prompt_fallback_survives_plain_text_trim() {
        assert!(screen_shows_shell_prompt("boot log\nready$"));
        assert!(screen_shows_shell_prompt("root@host:/# "));
        assert!(screen_shows_shell_prompt("user%"));
        assert!(screen_shows_shell_prompt("pi>"));
        assert!(screen_shows_shell_prompt("codex>"));
        assert!(screen_shows_shell_prompt("❯"));
        // Issue #105: cmd/powershell/pwsh prompts end in `>` (and bash's
        // PS2 continuation is a bare `>`). After the plain-text trim
        // drops the trailing space, the last char is `>`.
        assert!(screen_shows_shell_prompt("PS C:\\Users\\me>"));
        assert!(screen_shows_shell_prompt("cmd>"));
        assert!(screen_shows_shell_prompt(">"));
        // Trailing blank rows are skipped to find the prompt line.
        assert!(screen_shows_shell_prompt("out$\n\n  \n"));
        // Ordinary output must not read as a prompt.
        assert!(!screen_shows_shell_prompt("build finished in 3s"));
        assert!(!screen_shows_shell_prompt(""));
        assert!(!screen_shows_shell_prompt("   \n  "));
    }

    /// Issue #87: a refused snapshot decision must launch nothing. The
    /// foreign-owner case is simulated through the pure decision function
    /// (no second uid is available in CI): `restore_session_decided`
    /// takes the exact refusal branch `restore_session` would, and must
    /// leave the (empty) tree empty with zero surfaces spawned.
    #[test]
    fn restored_daemon_does_not_launch_on_boundary_failure() {
        let mux = test_mux();
        let path = std::path::PathBuf::from("/nonexistent/foreign-snapshot.json");
        mux.restore_session_decided(
            crate::platform::SnapshotTrustDecision::RejectForeignOwner { uid: 4242 },
            &path,
        );
        mux.with_state(|s| {
            assert_eq!(s.workspaces.len(), 0, "foreign-owned snapshot must not create a workspace");
            assert_eq!(s.surfaces.len(), 0, "foreign-owned snapshot must spawn nothing");
        });
    }

    /// Issue #87: the lookup-error and world-readable refusals take the
    /// same zero-launch path.
    #[test]
    fn restored_daemon_refuses_on_credential_error() {
        for decision in [
            crate::platform::SnapshotTrustDecision::RejectLookupError,
            crate::platform::SnapshotTrustDecision::RejectWorldReadable { mode: 0o777 },
        ] {
            let mux = test_mux();
            mux.restore_session_decided(decision, &std::path::PathBuf::from("/x/snap.json"));
            mux.with_state(|s| {
                assert_eq!(s.workspaces.len(), 0);
                assert_eq!(s.surfaces.len(), 0);
            });
        }
    }

    // ---- Issue #95: snapshot preservation (rename-aside + shutdown guard) ----

    static SNAP_DIR_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// A scratch state dir laid out like the real one: `<dir>/sessions/`.
    /// No tempfile dev-dep; the per-process counter keeps parallel runs
    /// from colliding.
    fn snapshot_scratch(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let n = SNAP_DIR_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "mtyx_mux_snapshot_{}_{}_{}",
            std::process::id(),
            n,
            label
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let sessions = dir.join("sessions");
        std::fs::create_dir_all(&sessions).expect("create sessions dir");
        (dir, sessions.join("main.json"))
    }

    /// A truncated `sessions/main.json` is renamed aside on the next
    /// restore, never deleted, and the session still starts fresh (no
    /// workspaces restored).
    #[test]
    fn truncated_state_is_preserved_not_deleted() {
        let (dir, path) = snapshot_scratch("truncated");
        let torn = b"{\"workspaces\": [{\"name\": \"work\"";
        std::fs::write(&path, torn).unwrap();

        let mux = test_mux();
        mux.restore_session_decided(crate::platform::SnapshotTrustDecision::Accept, &path);

        assert!(!path.exists(), "corrupt snapshot must be moved aside, not left to be overwritten");
        mux.with_state(|s| {
            assert_eq!(s.workspaces.len(), 0, "session must start fresh");
            assert_eq!(s.surfaces.len(), 0);
        });

        let backups: Vec<_> = std::fs::read_dir(dir.join("session-backups"))
            .expect("backup dir exists")
            .flatten()
            .collect();
        assert_eq!(backups.len(), 1, "one recovery copy expected");
        let name = backups[0].file_name().to_string_lossy().into_owned();
        assert!(name.starts_with("main.") && name.ends_with(".json"), "got {name}");
        assert_eq!(
            std::fs::read(backups[0].path()).unwrap(),
            torn,
            "the torn bytes must be preserved byte-for-byte"
        );
    }

    /// Simulated `kill -9` mid-write (a partially written canonical
    /// snapshot): the next load backs those exact bytes up, so nothing is
    /// silently lost, and reports nothing to restore.
    #[test]
    fn kill9_mid_write_recovers_from_backup() {
        let (dir, path) = snapshot_scratch("kill9");
        let partial = b"{\"workspaces\": [{\"screens\": [{\"layout\": {\"Sp";
        std::fs::write(&path, partial).unwrap();

        assert!(
            crate::persist::SessionSnapshot::load(&path).is_none(),
            "a torn write must not be parsed as a session"
        );
        assert!(!path.exists());

        let backups: Vec<_> = std::fs::read_dir(dir.join("session-backups"))
            .expect("backup dir exists")
            .flatten()
            .collect();
        assert_eq!(backups.len(), 1, "the torn write is recoverable from exactly one copy");
        assert_eq!(
            std::fs::read(backups[0].path()).unwrap(),
            partial,
            "recovery copy holds the exact pre-crash bytes"
        );
    }

    /// A fresh daemon that restores nothing, never attaches, and shuts down
    /// must leave a pre-existing non-empty snapshot intact — it is not an
    /// intentionally-emptied session.
    #[test]
    fn shutdown_does_not_overwrite_nonempty_with_empty() {
        let (_dir, path) = snapshot_scratch("shutdown_guard");
        let saved = b"{\"workspaces\":[{\"name\":\"work\"}],\"active_workspace\":0}";
        std::fs::write(&path, saved).unwrap();

        let mux = test_mux();
        // No client attached, no workspace opened: the never-attached case.
        mux.write_snapshot_to(&path);

        assert_eq!(
            std::fs::read(&path).unwrap(),
            saved,
            "a never-attached daemon must not delete or truncate the saved snapshot"
        );
    }

    /// The complement: an intentionally-emptied LIVE session (a client
    /// attached, then everything closed) still deletes the snapshot, so old
    /// panes do not resurrect.
    #[test]
    fn attached_emptied_session_still_removes_snapshot() {
        let (_dir, path) = snapshot_scratch("shutdown_attached_empty");
        std::fs::write(&path, b"{\"workspaces\":[{\"name\":\"work\"}]}").unwrap();

        let mux = test_mux();
        mux.mark_client_attached();
        mux.write_snapshot_to(&path);
        assert!(!path.exists(), "an attached, emptied session should drop its snapshot");
    }

    fn seed_split_ratio_tree(mux: &Mux) -> (PaneId, PaneId, PaneId) {
        let (p1, p2, p3) = (1, 2, 3);
        *mux.state.lock().unwrap() = State {
            workspaces: vec![Workspace {
                id: 1,
                name: "1".into(),
                screens: vec![Screen {
                    id: 1,
                    name: None,
                    root: Node::Split {
                        dir: SplitDir::Right,
                        ratio: 0.5,
                        a: Box::new(Node::Split {
                            dir: SplitDir::Right,
                            ratio: 0.5,
                            a: Box::new(Node::Leaf(p1)),
                            b: Box::new(Node::Leaf(p3)),
                        }),
                        b: Box::new(Node::Leaf(p2)),
                    },
                    active_pane: p3,
                    zoomed: None,
                }],
                active_screen: 0,
                color: None,
                icon: None,
            }],
            active_workspace: 0,
            panes: HashMap::from([
                (
                    p1,
                    Pane {
                        id: p1,
                        name: None,
                        tabs: vec![1],
                        active_tab: 0,
                        active_at: 1,
                        worktrees: Vec::new(),
                    },
                ),
                (
                    p2,
                    Pane {
                        id: p2,
                        name: None,
                        tabs: vec![2],
                        active_tab: 0,
                        active_at: 2,
                        worktrees: Vec::new(),
                    },
                ),
                (
                    p3,
                    Pane {
                        id: p3,
                        name: None,
                        tabs: vec![3],
                        active_tab: 0,
                        active_at: 3,
                        worktrees: Vec::new(),
                    },
                ),
            ]),
            surfaces: HashMap::new(),
        };
        (p1, p2, p3)
    }

    #[test]
    fn split_and_close_collapses_tree() {
        let mux = test_mux();
        let s1 = mux.new_workspace(None, None).unwrap();
        let p1 = mux.with_state(|s| s.pane_of(s1.id).unwrap());
        let s2 = mux.split(p1, SplitDir::Right, None).unwrap();
        let p2 = mux.with_state(|s| s.pane_of(s2.id).unwrap());
        let s3 = mux.split(p2, SplitDir::Down, None).unwrap();
        let p3 = mux.with_state(|s| s.pane_of(s3.id).unwrap());

        mux.with_state(|s| {
            let mut ids = Vec::new();
            s.workspaces[0].screens[0].root.pane_ids(&mut ids);
            assert_eq!(ids, vec![p1, p2, p3]);
        });

        mux.close_pane(p2);
        mux.with_state(|s| {
            let mut ids = Vec::new();
            s.workspaces[0].screens[0].root.pane_ids(&mut ids);
            assert_eq!(ids, vec![p1, p3]);
        });

        mux.close_pane(p1);
        mux.close_pane(p3);
        assert_eq!(mux.surface_count(), 0);
        mux.with_state(|s| assert!(s.workspaces.is_empty()));
    }

    #[test]
    fn closing_active_pane_focuses_most_recent_remaining_pane() {
        let mux = test_mux();
        let s1 = mux.new_workspace(None, None).unwrap();
        let p1 = mux.with_state(|s| s.pane_of(s1.id).unwrap());
        let s2 = mux.split(p1, SplitDir::Right, None).unwrap();
        let p2 = mux.with_state(|s| s.pane_of(s2.id).unwrap());
        let s3 = mux.split(p2, SplitDir::Down, None).unwrap();
        let p3 = mux.with_state(|s| s.pane_of(s3.id).unwrap());

        assert!(mux.focus_pane(p1));
        assert!(mux.focus_pane(p3));
        mux.close_pane(p3);

        mux.with_state(|s| {
            assert_eq!(s.workspaces[0].screens[0].active_pane, p1);
            assert!(s.panes.contains_key(&p2));
        });
    }

    #[test]
    fn tabs_within_pane() {
        let mux = test_mux();
        let s1 = mux.new_workspace(None, None).unwrap();
        let pane = mux.with_state(|s| s.pane_of(s1.id).unwrap());
        let s2 = mux.new_tab(Some(pane), None, None).unwrap();

        mux.with_state(|s| {
            let p = &s.panes[&pane];
            assert_eq!(p.tabs, vec![s1.id, s2.id]);
            assert_eq!(p.active_tab, 1);
        });

        // Closing the active tab activates the previous one; the pane stays.
        mux.close_surface(s2.id);
        mux.with_state(|s| {
            let p = &s.panes[&pane];
            assert_eq!(p.tabs, vec![s1.id]);
            assert_eq!(p.active_tab, 0);
            assert_eq!(s.workspaces.len(), 1);
        });

        // Closing the last tab collapses the pane, screen, and workspace.
        mux.close_surface(s1.id);
        mux.with_state(|s| assert!(s.workspaces.is_empty()));
    }

    #[test]
    fn move_tab_within_pane_clamps_and_tracks_active_tab() {
        let mux = test_mux();
        let s1 = mux.new_workspace(None, None).unwrap();
        let pane = mux.with_state(|s| s.pane_of(s1.id).unwrap());
        let s2 = mux.new_tab(Some(pane), None, None).unwrap();
        let s3 = mux.new_tab(Some(pane), None, None).unwrap();

        assert!(mux.move_tab(s3.id, pane, 0));
        mux.with_state(|s| {
            let pane = &s.panes[&pane];
            assert_eq!(pane.tabs, vec![s3.id, s1.id, s2.id]);
            assert_eq!(pane.active_tab, 0);
        });

        assert!(mux.move_tab(s3.id, pane, 99));
        mux.with_state(|s| {
            let pane = &s.panes[&pane];
            assert_eq!(pane.tabs, vec![s1.id, s2.id, s3.id]);
            assert_eq!(pane.active_tab, 2);
        });
    }

    #[test]
    fn move_tab_same_position_preserves_active_tab_and_emits_no_event() {
        let mux = test_mux();
        let s1 = mux.new_workspace(None, None).unwrap();
        let pane = mux.with_state(|s| s.pane_of(s1.id).unwrap());
        let s2 = mux.new_tab(Some(pane), None, None).unwrap();
        let s3 = mux.new_tab(Some(pane), None, None).unwrap();
        mux.select_tab(Some(pane), Some(0), None);
        let events = mux.subscribe();

        assert!(!mux.move_tab(s2.id, pane, 1));
        mux.with_state(|s| {
            let pane = &s.panes[&pane];
            assert_eq!(pane.tabs, vec![s1.id, s2.id, s3.id]);
            assert_eq!(pane.active_tab, 0);
        });
        assert!(events.try_iter().all(|event| !matches!(event, MuxEvent::TreeChanged)));
    }

    #[test]
    fn move_tab_across_panes_collapses_empty_source_and_preserves_surface() {
        let mux = test_mux();
        let s1 = mux.new_workspace(None, None).unwrap();
        let p1 = mux.with_state(|s| s.pane_of(s1.id).unwrap());
        let s2 = mux.split(p1, SplitDir::Right, None).unwrap();
        let p2 = mux.with_state(|s| s.pane_of(s2.id).unwrap());
        let original_count = mux.surface_count();

        assert!(mux.move_tab(s1.id, p2, 0));
        mux.with_state(|s| {
            assert!(!s.panes.contains_key(&p1));
            let target = &s.panes[&p2];
            assert_eq!(target.tabs, vec![s1.id, s2.id]);
            assert_eq!(target.active_tab, 0);
            assert!(s.surfaces.contains_key(&s1.id));
            let mut ids = Vec::new();
            s.workspaces[0].screens[0].root.pane_ids(&mut ids);
            assert_eq!(ids, vec![p2]);
        });
        assert_eq!(mux.surface_count(), original_count);
    }

    #[test]
    fn set_ratio_updates_deepest_split_and_clamps() {
        let mux = test_mux();
        let (p1, p2, p3) = seed_split_ratio_tree(&mux);

        assert!(mux.set_ratio(p1, SplitDir::Right, 0.8));
        mux.with_state(|s| {
            let root = &s.workspaces[0].screens[0].root;
            let Node::Split { ratio: root_ratio, a, .. } = root else {
                panic!("root should be split");
            };
            assert_eq!(*root_ratio, 0.5);
            let Node::Split { ratio: inner_ratio, .. } = a.as_ref() else {
                panic!("first child should be split");
            };
            assert_eq!(*inner_ratio, 0.8);
        });

        assert!(mux.set_ratio(p2, SplitDir::Right, -1.0));
        mux.with_state(|s| {
            let Node::Split { ratio, .. } = &s.workspaces[0].screens[0].root else {
                panic!("root should be split");
            };
            assert_eq!(*ratio, 0.05);
        });

        assert!(mux.set_ratio(p3, SplitDir::Right, 2.0));
        mux.with_state(|s| {
            let Node::Split { a, .. } = &s.workspaces[0].screens[0].root else {
                panic!("root should be split");
            };
            let Node::Split { ratio, .. } = a.as_ref() else {
                panic!("first child should be split");
            };
            assert_eq!(*ratio, 0.95);
        });

        assert!(!mux.set_ratio(9999, SplitDir::Right, 0.4));
    }

    #[test]
    fn screens_within_workspace() {
        let mux = test_mux();
        mux.new_workspace(None, None).unwrap();
        let s2 = mux.new_screen(None, None).unwrap();

        let (screen1, screen2) = mux.with_state(|s| {
            let ws = &s.workspaces[0];
            assert_eq!(ws.screens.len(), 2);
            assert_eq!(ws.active_screen, 1);
            (ws.screens[0].id, ws.screens[1].id)
        });

        // Select back to screen 1; screen 2 keeps running.
        mux.select_screen(Some(0), None);
        mux.with_state(|s| assert_eq!(s.workspaces[0].active_screen, 0));

        // Renaming a screen sticks; clearing falls back.
        assert!(mux.rename_screen(screen2, "logs".into()));
        mux.with_state(|s| {
            assert_eq!(s.workspaces[0].screens[1].name.as_deref(), Some("logs"));
        });

        // Focusing a pane in screen 2 activates that screen.
        let p2 = mux.with_state(|s| s.pane_of(s2.id).unwrap());
        assert!(mux.focus_pane(p2));
        mux.with_state(|s| assert_eq!(s.workspaces[0].active_screen, 1));

        // Closing screen 2 keeps the workspace with screen 1.
        assert!(mux.close_screen(screen2));
        mux.with_state(|s| {
            let ws = &s.workspaces[0];
            assert_eq!(ws.screens.len(), 1);
            assert_eq!(ws.screens[0].id, screen1);
            assert_eq!(ws.active_screen, 0);
        });
    }

    #[test]
    fn workspaces_and_renames() {
        let mux = test_mux();
        let events = mux.subscribe();
        mux.new_workspace(None, None).unwrap();
        mux.new_workspace(Some("dev".into()), None).unwrap();

        let (ws0, ws1, pane1, surface1) = mux.with_state(|s| {
            assert_eq!(s.workspaces.len(), 2);
            assert_eq!(s.workspaces[1].name, "dev");
            assert_eq!(s.active_workspace, 1);
            let pane = s.workspaces[1].screens[0].active_pane;
            let surface = s.panes[&pane].tabs[0];
            (s.workspaces[0].id, s.workspaces[1].id, pane, surface)
        });

        assert!(mux.rename_workspace(ws0, "ops".into()));
        assert!(mux.rename_pane(pane1, "logs".into()));
        assert!(mux.rename_surface(surface1, "api".into()));
        mux.with_state(|s| {
            assert_eq!(s.workspaces[0].name, "ops");
            assert_eq!(s.panes[&pane1].name.as_deref(), Some("logs"));
            assert_eq!(s.surfaces[&surface1].name().as_deref(), Some("api"));
        });
        // Clearing the names falls back to the generated labels.
        assert!(mux.rename_pane(pane1, String::new()));
        assert!(mux.rename_surface(surface1, String::new()));
        mux.with_state(|s| {
            assert_eq!(s.panes[&pane1].name, None);
            assert_eq!(s.surfaces[&surface1].name(), None);
        });

        assert!(mux.close_workspace(ws1));
        mux.with_state(|s| {
            assert_eq!(s.workspaces.len(), 1);
            assert_eq!(s.workspaces[0].id, ws0);
            assert_eq!(s.active_workspace, 0);
        });
        assert!(events.try_iter().count() > 0);
    }

    /// Issue #100 fixture: a temp "worktree" directory that exists on
    /// disk (the child pane's tab is really spawned inside it — its cwd
    /// is what detection reads).
    fn worktree_dir_fixture(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "mtyx-wtchild-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        (base.join("proj.feat-auth"), base.join("proj.feat-auth2"))
    }

    /// Windows: a just-closed worktree child can hold the fixture dir open
    /// for a few hundred ms after `close_workspace_reported` (os error 32,
    /// ERROR_SHARING_VIOLATION), so a single `remove_dir_all` races the
    /// child's last handle. Retry briefly; if it still will not go, leave
    /// the dir under `std::env::temp_dir()` rather than failing the test's
    /// actual assertions — this is cleanup, not semantics.
    fn remove_dir_all_retrying(path: &std::path::Path) {
        let mut last_err = None;
        for _ in 0..20 {
            match std::fs::remove_dir_all(path) {
                Ok(()) => return,
                Err(e) => {
                    last_err = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
        eprintln!(
            "test cleanup: fixture dir {} left behind: {last_err:?}",
            path.display()
        );
    }

    #[test]
    fn close_workspace_reports_surviving_worktree_children() {
        let (worktree, sibling) = worktree_dir_fixture("report");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let worktree = worktree.to_string_lossy().to_string();
        let sibling = sibling.to_string_lossy().to_string();

        let mux = test_mux();
        let parent = mux.new_workspace(Some("parent".into()), None).unwrap();
        let child = mux.new_workspace(Some("child".into()), None).unwrap();
        let elsewhere = mux.new_workspace(Some("elsewhere".into()), None).unwrap();
        let (parent_id, child_id) = mux.with_state(|s| {
            (
                s.workspaces.iter().find(|ws| ws.name == "parent").unwrap().id,
                s.workspaces.iter().find(|ws| ws.name == "child").unwrap().id,
            )
        });
        let parent_pane = mux.with_state(|s| s.pane_of(parent.id).unwrap());
        let child_pane = mux.with_state(|s| s.pane_of(child.id).unwrap());
        let elsewhere_pane = mux.with_state(|s| s.pane_of(elsewhere.id).unwrap());

        // The parent's pane owns a worktree record (the pane-worktree-*
        // flow would have created it for real). `with_state` is &State,
        // so seed the registry under the lock directly.
        {
            let mut state = mux.state.lock().unwrap();
            state.panes.get_mut(&parent_pane).unwrap().worktrees.push(
                crate::worktree::WorktreeRecord {
                    branch: "feat-auth".into(),
                    path: worktree.clone(),
                    label: None,
                    created_at_ms: 1,
                },
            );
        }
        // The child pane lives inside the worktree; `elsewhere` sits in
        // a sibling-named directory that must NOT match.
        let inside = mux.new_tab(Some(child_pane), Some(worktree.clone()), None).unwrap();
        mux.new_tab(Some(elsewhere_pane), Some(sibling.clone()), None).unwrap();
        // A running agent in the child is flagged in the report.
        mux.report_agent(
            inside.id,
            AgentState::Working,
            AgentStateSource::Socket,
            None,
            None,
            None,
        )
        .unwrap();

        // No owned worktrees on the child → no children of its own.
        assert!(mux.worktree_children(child_id).is_empty());

        let children = mux.worktree_children(parent_id);
        assert_eq!(children.len(), 1, "only the cwd-matched child, not `elsewhere`");
        assert_eq!(children[0].workspace, child_id);
        assert_eq!(children[0].name, "child");
        assert_eq!(children[0].worktree_path, worktree);
        assert_eq!(children[0].worktree_branch.as_deref(), Some("feat-auth"));
        assert!(children[0].running_agent, "a working agent pane must be flagged");

        // Default close: parent only; the child survives and is reported.
        let report = mux.close_workspace_reported(parent_id, false).unwrap();
        assert_eq!(report.closed, vec![(parent_id, "parent".to_string())]);
        assert_eq!(report.survivors, children);
        mux.with_state(|s| {
            let names: Vec<&str> = s.workspaces.iter().map(|ws| ws.name.as_str()).collect();
            assert_eq!(names, vec!["child", "elsewhere"]);
            // No silent orphan: the child's panes and tabs are alive.
            assert!(s.panes.contains_key(&child_pane));
            assert!(s.panes[&child_pane].tabs.contains(&inside.id));
        });

        // Closing the child (no children of its own) reports no survivors.
        let report = mux.close_workspace_reported(child_id, false).unwrap();
        assert_eq!(report.closed, vec![(child_id, "child".to_string())]);
        assert!(report.survivors.is_empty());

        // Unknown workspace: no report, `close_workspace` behaviour.
        assert!(mux.close_workspace_reported(9999, false).is_none());

        remove_dir_all_retrying(std::path::Path::new(&worktree).parent().unwrap());
    }

    #[test]
    fn close_workspace_group_closes_worktree_children_together() {
        let (worktree, _) = worktree_dir_fixture("group");
        std::fs::create_dir_all(&worktree).unwrap();
        let worktree = worktree.to_string_lossy().to_string();
        let base = std::path::Path::new(&worktree).parent().unwrap().to_path_buf();

        let mux = test_mux();
        let parent = mux.new_workspace(Some("parent".into()), None).unwrap();
        let child = mux.new_workspace(Some("child".into()), None).unwrap();
        let (parent_id, child_id) = mux.with_state(|s| {
            (
                s.workspaces.iter().find(|ws| ws.name == "parent").unwrap().id,
                s.workspaces.iter().find(|ws| ws.name == "child").unwrap().id,
            )
        });
        let parent_pane = mux.with_state(|s| s.pane_of(parent.id).unwrap());
        let child_pane = mux.with_state(|s| s.pane_of(child.id).unwrap());
        {
            let mut state = mux.state.lock().unwrap();
            state.panes.get_mut(&parent_pane).unwrap().worktrees.push(
                crate::worktree::WorktreeRecord {
                    branch: "feat-auth".into(),
                    path: worktree.clone(),
                    label: None,
                    created_at_ms: 1,
                },
            );
        }
        mux.new_tab(Some(child_pane), Some(worktree), None).unwrap();

        let report = mux.close_workspace_reported(parent_id, true).unwrap();
        let closed_ids: Vec<WorkspaceId> = report.closed.iter().map(|(id, _)| *id).collect();
        assert_eq!(closed_ids, vec![parent_id, child_id], "group closes both");
        assert!(report.survivors.is_empty());
        mux.with_state(|s| assert!(s.workspaces.is_empty()));

        remove_dir_all_retrying(&base);
    }

    #[test]
    fn report_agent_hook_overrides_socket_but_not_vice_versa() {
        let mux = test_mux();
        mux.new_workspace(None, None).unwrap();
        let surface = mux.with_state(|s| {
            let pane = s.workspaces[0].screens[0].active_pane;
            s.panes[&pane].tabs[0]
        });

        assert!(mux.list_agents(None, None).is_empty());

        let report = mux
            .report_agent(surface, AgentState::Working, AgentStateSource::Socket, None, None, None)
            .unwrap();
        assert_eq!(report.state, AgentState::Working);
        assert_eq!(report.source, AgentStateSource::Socket);

        // A hook report overrides a socket report.
        let report = mux
            .report_agent(
                surface,
                AgentState::Blocked,
                AgentStateSource::Hook,
                Some("sess-1".into()),
                None,
                None,
            )
            .unwrap();
        assert_eq!(report.state, AgentState::Blocked);
        assert_eq!(report.source, AgentStateSource::Hook);

        // A socket report cannot override an existing hook report.
        let report = mux
            .report_agent(surface, AgentState::Idle, AgentStateSource::Socket, None, None, None)
            .unwrap();
        assert_eq!(
            report.state,
            AgentState::Blocked,
            "socket report should not downgrade a hook report"
        );
        assert_eq!(report.source, AgentStateSource::Hook);

        // A newer hook report still applies.
        let report = mux
            .report_agent(
                surface,
                AgentState::Idle,
                AgentStateSource::Hook,
                Some("sess-1".into()),
                None,
                None,
            )
            .unwrap();
        assert_eq!(report.state, AgentState::Idle);

        let agents = mux.list_agents(None, None);
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].0, surface);

        assert!(mux.list_agents(Some(surface), Some(AgentState::Idle)).len() == 1);
        assert!(mux.list_agents(Some(surface), Some(AgentState::Working)).is_empty());
        assert!(mux.list_agents(Some(surface + 1), None).is_empty());
    }

    /// Issue #96 AC3: the `Detected` tier stays the lowest authority. A
    /// screen-derived report is rejected while a `Socket` or `Hook`
    /// report is current, and a `Detected` report can itself be upgraded
    /// by either.
    #[test]
    fn report_agent_detected_is_lowest_authority_and_never_overrides_reports() {
        let mux = test_mux();
        mux.new_workspace(None, None).unwrap();
        let surface = mux.with_state(|s| {
            let pane = s.workspaces[0].screens[0].active_pane;
            s.panes[&pane].tabs[0]
        });

        // A Detected report applies on a fresh pane…
        let report = mux
            .report_agent(
                surface,
                AgentState::Blocked,
                AgentStateSource::Detected,
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(report.state, AgentState::Blocked);
        assert_eq!(report.source, AgentStateSource::Detected);

        // …and a Socket report overrides it.
        let report = mux
            .report_agent(surface, AgentState::Working, AgentStateSource::Socket, None, None, None)
            .unwrap();
        assert_eq!(report.state, AgentState::Working);
        assert_eq!(report.source, AgentStateSource::Socket);

        // A later Detected report cannot downgrade the socket report.
        let report = mux
            .report_agent(surface, AgentState::Idle, AgentStateSource::Detected, None, None, None)
            .unwrap();
        assert_eq!(report.state, AgentState::Working, "detected must not override a socket report");
        assert_eq!(report.source, AgentStateSource::Socket);

        // Same against a hook report.
        mux.report_agent(surface, AgentState::Blocked, AgentStateSource::Hook, None, None, None)
            .unwrap();
        let report = mux
            .report_agent(
                surface,
                AgentState::Working,
                AgentStateSource::Detected,
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(report.state, AgentState::Blocked);
        assert_eq!(report.source, AgentStateSource::Hook);
    }

    /// Issue #140 AC2/D1: `Heuristic` is the new lowest-authority tier
    /// (declared FIRST in `AgentStateSource`, so the derived `Ord` ranks
    /// it below `Detected`). A heuristic report applies on a fresh pane,
    /// repeated heuristic polls overwrite each other (equal tier), and a
    /// heuristic report is rejected while any higher tier — detected,
    /// socket, or hook — is current.
    #[test]
    fn report_agent_heuristic_is_lowest_authority_and_never_overrides_reports() {
        let mux = test_mux();
        mux.new_workspace(None, None).unwrap();
        let surface = mux.with_state(|s| {
            let pane = s.workspaces[0].screens[0].active_pane;
            s.panes[&pane].tabs[0]
        });

        // Applies on a fresh pane, and repeated heuristic polls overwrite
        // each other (equal tier): working -> idle is not a rejection.
        let report = mux
            .report_agent(
                surface,
                AgentState::Working,
                AgentStateSource::Heuristic,
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(report.state, AgentState::Working);
        assert_eq!(report.source, AgentStateSource::Heuristic);
        let report = mux
            .report_agent(surface, AgentState::Idle, AgentStateSource::Heuristic, None, None, None)
            .unwrap();
        assert_eq!(report.state, AgentState::Idle, "equal-tier heuristic reports overwrite");
        assert_eq!(report.source, AgentStateSource::Heuristic);

        // A `Detected` report (the OSC-notification watcher's tier)
        // overrides the heuristic report…
        let report = mux
            .report_agent(surface, AgentState::Blocked, AgentStateSource::Detected, None, None, None)
            .unwrap();
        assert_eq!(report.state, AgentState::Blocked);
        assert_eq!(report.source, AgentStateSource::Detected);

        // …and later heuristic ticks cannot downgrade it (the poller
        // would keep classifying the same screen).
        let report = mux
            .report_agent(surface, AgentState::Idle, AgentStateSource::Heuristic, None, None, None)
            .unwrap();
        assert_eq!(report.state, AgentState::Blocked, "heuristic must not override a detected report");
        assert_eq!(report.source, AgentStateSource::Detected);

        // Socket outranks Detected; heuristic still cannot override it.
        let report = mux
            .report_agent(surface, AgentState::Working, AgentStateSource::Socket, None, None, None)
            .unwrap();
        assert_eq!(report.state, AgentState::Working);
        assert_eq!(report.source, AgentStateSource::Socket);
        let report = mux
            .report_agent(surface, AgentState::Idle, AgentStateSource::Heuristic, None, None, None)
            .unwrap();
        assert_eq!(report.state, AgentState::Working, "heuristic must not override a socket report");
        assert_eq!(report.source, AgentStateSource::Socket);

        // Hook outranks everything (AC2): it applies over socket…
        let report = mux
            .report_agent(
                surface,
                AgentState::Blocked,
                AgentStateSource::Hook,
                Some("sess-1".into()),
                None,
                None,
            )
            .unwrap();
        assert_eq!(report.state, AgentState::Blocked);
        assert_eq!(report.source, AgentStateSource::Hook);

        // …and heuristic ticks never downgrade a hook report.
        let report = mux
            .report_agent(
                surface,
                AgentState::Working,
                AgentStateSource::Heuristic,
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(report.state, AgentState::Blocked, "heuristic must not override a hook report");
        assert_eq!(report.source, AgentStateSource::Hook);
    }

    /// Issue #140 D1: the wire name round-trips and the declaration
    /// order keeps `Heuristic` strictly below `Detected < Socket < Hook`.
    /// Issue #176 pins `Osc7501` LAST, strictly above `Hook`: the
    /// highest-authority tier, wire token `osc7501`.
    #[test]
    fn agent_state_source_heuristic_round_trips_and_ranks_lowest() {
        assert_eq!(AgentStateSource::Heuristic.as_str(), "heuristic");
        assert_eq!(AgentStateSource::parse("heuristic"), Some(AgentStateSource::Heuristic));
        assert!(AgentStateSource::Heuristic < AgentStateSource::Detected);
        assert!(AgentStateSource::Detected < AgentStateSource::Socket);
        assert!(AgentStateSource::Socket < AgentStateSource::Hook);
        assert!(AgentStateSource::Hook < AgentStateSource::Osc7501);
        assert_eq!(AgentStateSource::Osc7501.as_str(), "osc7501");
        assert_eq!(AgentStateSource::parse("osc7501"), Some(AgentStateSource::Osc7501));
    }

    /// Issue #176 A3: an ACTIVE OSC 7501 report (Working/Blocked) is the
    /// highest-authority source — it overrides hook reports, and while
    /// it is current no lower tier may replace it.
    #[test]
    fn report_agent_active_osc7501_outranks_all_other_sources() {
        let mux = test_mux();
        mux.new_workspace(None, None).unwrap();
        let surface = mux.with_state(|s| {
            let pane = s.workspaces[0].screens[0].active_pane;
            s.panes[&pane].tabs[0]
        });

        // A hook report is the current source…
        mux.report_agent(surface, AgentState::Working, AgentStateSource::Hook, None, None, None)
            .unwrap();
        // …and OSC 7501 overrides it.
        let report = mux
            .report_agent(
                surface,
                AgentState::Working,
                AgentStateSource::Osc7501,
                None,
                Some("test-agent".into()),
                None,
            )
            .unwrap();
        assert_eq!(report.state, AgentState::Working);
        assert_eq!(report.source, AgentStateSource::Osc7501);
        assert_eq!(report.agent.as_deref(), Some("test-agent"));

        // While the 7501 report is ACTIVE (Working), every lower tier is
        // rejected and the report in effect stays put.
        for (state, source) in [
            (AgentState::Idle, AgentStateSource::Hook),
            (AgentState::Done, AgentStateSource::Socket),
            (AgentState::Blocked, AgentStateSource::Detected),
            (AgentState::Working, AgentStateSource::Heuristic),
        ] {
            let report = mux.report_agent(surface, state, source, None, None, None).unwrap();
            assert_eq!(
                report.state,
                AgentState::Working,
                "{source:?} must not override an active osc7501 report"
            );
            assert_eq!(report.source, AgentStateSource::Osc7501);
        }

        // An active Blocked report holds the line just the same.
        mux.report_agent(surface, AgentState::Blocked, AgentStateSource::Osc7501, None, None, None)
            .unwrap();
        for (state, source) in [
            (AgentState::Working, AgentStateSource::Hook),
            (AgentState::Idle, AgentStateSource::Heuristic),
        ] {
            let report = mux.report_agent(surface, state, source, None, None, None).unwrap();
            assert_eq!(report.state, AgentState::Blocked);
            assert_eq!(report.source, AgentStateSource::Osc7501);
        }
    }

    /// Issue #176 A3 (done-releases-authority): a terminal OSC 7501
    /// `Done` report no longer masks a subsequently arriving lower-tier
    /// report — the newer report applies (name preserved, state_seq
    /// bumped, event emitted). A fresh non-done 7501 report re-arms
    /// highest-authority precedence.
    #[test]
    fn report_agent_done_osc7501_releases_authority_to_lower_tiers() {
        let mux = test_mux();
        mux.new_workspace(None, None).unwrap();
        let surface = mux.with_state(|s| {
            let pane = s.workspaces[0].screens[0].active_pane;
            s.panes[&pane].tabs[0]
        });

        // The agent runs and finishes: working -> done at OSC 7501.
        mux.report_agent(
            surface,
            AgentState::Working,
            AgentStateSource::Osc7501,
            None,
            Some("agent".into()),
            None,
        )
        .unwrap();
        let done = mux
            .report_agent(surface, AgentState::Done, AgentStateSource::Osc7501, None, None, None)
            .unwrap();
        assert_eq!(done.state, AgentState::Done);
        assert_eq!(done.source, AgentStateSource::Osc7501);
        assert_eq!(done.agent.as_deref(), Some("agent"), "name survives reports that omit it");

        // The stale terminal report must not outrank fresh evidence: a
        // lower-tier socket report arriving AFTER `done` applies.
        let events = mux.subscribe();
        let report = mux
            .report_agent(surface, AgentState::Working, AgentStateSource::Socket, None, None, None)
            .unwrap();
        assert_eq!(report.state, AgentState::Working);
        assert_eq!(report.source, AgentStateSource::Socket);
        assert_eq!(report.agent.as_deref(), Some("agent"), "name-preservation still applies");
        assert!(report.state_seq > done.state_seq, "an applied report bumps state_seq");
        let fired = events.try_iter().any(|e| {
            matches!(e, MuxEvent::AgentStateChanged { report, .. }
                if report.source == AgentStateSource::Socket)
        });
        assert!(fired, "the applied lower-tier report must emit agent-state-changed");

        // A fresh ACTIVE 7501 report re-arms highest authority…
        mux.report_agent(surface, AgentState::Blocked, AgentStateSource::Osc7501, None, None, None)
            .unwrap();
        // …and lower tiers are rejected again.
        let report = mux
            .report_agent(surface, AgentState::Working, AgentStateSource::Hook, None, None, None)
            .unwrap();
        assert_eq!(report.state, AgentState::Blocked);
        assert_eq!(report.source, AgentStateSource::Osc7501);
    }

    /// Issue #176: the done carve-out is scoped to the OSC 7501/Done
    /// pair only — a Done report from any other tier keeps its normal
    /// precedence.
    #[test]
    fn report_agent_done_from_other_tiers_keeps_authority() {
        let mux = test_mux();
        mux.new_workspace(None, None).unwrap();
        let surface = mux.with_state(|s| {
            let pane = s.workspaces[0].screens[0].active_pane;
            s.panes[&pane].tabs[0]
        });

        mux.report_agent(surface, AgentState::Done, AgentStateSource::Hook, None, None, None)
            .unwrap();
        let report = mux
            .report_agent(surface, AgentState::Working, AgentStateSource::Socket, None, None, None)
            .unwrap();
        assert_eq!(report.state, AgentState::Done, "done is only carved out for the osc7501 tier");
        assert_eq!(report.source, AgentStateSource::Hook);
    }

    #[test]
    fn report_agent_emits_event_only_when_applied() {
        let mux = test_mux();
        mux.new_workspace(None, None).unwrap();
        let surface = mux.with_state(|s| {
            let pane = s.workspaces[0].screens[0].active_pane;
            s.panes[&pane].tabs[0]
        });

        mux.report_agent(surface, AgentState::Working, AgentStateSource::Hook, None, None, None)
            .unwrap();
        let events = mux.subscribe();

        // Rejected: socket cannot override the existing hook report, so no
        // event should fire.
        mux.report_agent(surface, AgentState::Idle, AgentStateSource::Socket, None, None, None)
            .unwrap();
        assert!(
            events.try_iter().count() == 0,
            "a rejected report must not emit agent-state-changed"
        );

        mux.report_agent(surface, AgentState::Done, AgentStateSource::Hook, None, None, None)
            .unwrap();
        let fired = events.try_iter().any(|e| {
            matches!(e, MuxEvent::AgentStateChanged { report, .. } if report.state == AgentState::Done)
        });
        assert!(fired, "an applied report must emit agent-state-changed");
    }

    // -- issue #76: layout apply ------------------------------------------

    use crate::layout_doc::{
        LayoutDir, LayoutDocument, LayoutNode, LayoutPane, LayoutScreen, LayoutTab, LayoutWorkspace,
    };
    use crate::LAYOUT_SCHEMA_VERSION;
    use std::collections::BTreeMap;

    fn layout_cat_tab() -> LayoutTab {
        LayoutTab::Pty {
            name: None,
            cwd: None,
            command: Some(crate::test_spawn::idle_child_argv()),
            env: BTreeMap::new(),
        }
    }

    fn layout_doc_with(name: &str, layout: LayoutNode, panes: Vec<LayoutPane>) -> LayoutDocument {
        LayoutDocument {
            schema_version: LAYOUT_SCHEMA_VERSION,
            mtyx_version: crate::VERSION.to_string(),
            workspace: LayoutWorkspace {
                name: name.to_string(),
                color: Some("#ff0000".into()),
                icon: Some("robot".into()),
                active_screen: 0,
                screens: vec![LayoutScreen {
                    name: Some("main".into()),
                    active_pane: 0,
                    layout,
                    panes,
                }],
            },
        }
    }

    #[test]
    fn apply_layout_creates_missing_workspace_by_name() {
        let mux = test_mux();
        let doc = layout_doc_with(
            "resurrected",
            LayoutNode::Leaf { pane: 0 },
            vec![LayoutPane {
                name: Some("build".into()),
                active_tab: 0,
                tabs: vec![layout_cat_tab()],
            }],
        );
        let summary = mux.apply_layout("resurrected", &doc).unwrap();
        mux.with_state(|s| {
            assert_eq!(s.workspaces.len(), 1);
            let ws = &s.workspaces[0];
            assert_eq!(ws.name, "resurrected");
            assert_eq!(Some(ws.id), Some(summary.workspace_id));
            assert_eq!(ws.color, Some(Rgb { r: 255, g: 0, b: 0 }));
            assert_eq!(ws.icon.as_ref().map(|i| i.as_str()), Some("\u{1f916}"));
            assert_eq!(ws.screens[0].name.as_deref(), Some("main"));
            let pane = s.panes[&ws.screens[0].active_pane].name.clone();
            assert_eq!(pane.as_deref(), Some("build"));
        });
        assert_eq!(summary.panes, 1);
        assert_eq!(summary.surfaces, 1);

        // Applying onto an existing name is refused (non-destructive, v1).
        let err = mux.apply_layout("resurrected", &doc).unwrap_err().to_string();
        assert!(err.contains("already exists"), "error was: {err}");
    }

    #[test]
    fn apply_layout_recreates_split_tree_ratios_and_selections() {
        let mux = test_mux();
        let mut doc = layout_doc_with(
            "splitdoc",
            LayoutNode::Split {
                dir: LayoutDir::Right,
                ratio: 0.3,
                a: Box::new(LayoutNode::Leaf { pane: 0 }),
                b: Box::new(LayoutNode::Split {
                    dir: LayoutDir::Down,
                    ratio: 0.4,
                    a: Box::new(LayoutNode::Leaf { pane: 1 }),
                    b: Box::new(LayoutNode::Leaf { pane: 2 }),
                }),
            },
            vec![
                LayoutPane { name: None, active_tab: 0, tabs: vec![layout_cat_tab()] },
                LayoutPane {
                    name: Some("logs".into()),
                    active_tab: 0,
                    tabs: vec![layout_cat_tab()],
                },
                LayoutPane { name: None, active_tab: 0, tabs: vec![layout_cat_tab()] },
            ],
        );
        doc.workspace.screens[0].active_pane = 2;
        mux.apply_layout("splitdoc", &doc).unwrap();

        mux.with_state(|s| {
            let ws = &s.workspaces[0];
            assert_eq!(ws.name, "splitdoc");
            let mut ids = Vec::new();
            ws.screens[0].root.pane_ids(&mut ids);
            assert_eq!(ids.len(), 3, "all three panes should exist");
            let Node::Split { dir, ratio, a: _, b } = &ws.screens[0].root else {
                panic!("expected split root");
            };
            assert!(matches!(dir, SplitDir::Right));
            assert!((ratio - 0.3).abs() < 1e-6, "root ratio was {ratio}");
            let Node::Split { dir: inner_dir, ratio: inner_ratio, a: inner_a, b: inner_b } =
                b.as_ref()
            else {
                panic!("expected inner split on the b side");
            };
            assert!(matches!(inner_dir, SplitDir::Down));
            assert!((inner_ratio - 0.4).abs() < 1e-6, "inner ratio was {inner_ratio}");
            assert!(matches!(**inner_a, Node::Leaf(id) if id == ids[1]));
            assert!(matches!(**inner_b, Node::Leaf(id) if id == ids[2]));
            assert_eq!(ws.screens[0].active_pane, ids[2], "recorded selection should be focused");
            assert_eq!(s.panes[&ids[1]].name.as_deref(), Some("logs"));
        });
    }

    // Issue #129: the marker is produced by a POSIX `/bin/sh -c` script.
    // Unfixable on windows-latest (no `/bin/sh`). Linux coverage retained.
    #[test]
    #[cfg(unix)]
    fn apply_layout_spawns_recorded_argv_and_env() {
        let mux = real_pty_mux();
        let tab = LayoutTab::Pty {
            name: Some("worker-9".into()),
            cwd: None,
            command: Some(vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "test \"$MTYX_LAYOUT_FLAG\" = yes && printf MTYX_LAYOUT_ARGV_OK; sleep 30"
                    .to_string(),
            ]),
            env: BTreeMap::from([("MTYX_LAYOUT_FLAG".to_string(), "yes".to_string())]),
        };
        let doc = layout_doc_with(
            "argv",
            LayoutNode::Leaf { pane: 0 },
            vec![LayoutPane { name: None, active_tab: 0, tabs: vec![tab] }],
        );
        mux.apply_layout("argv", &doc).unwrap();

        let sid = mux.with_state(|s| {
            let ws = &s.workspaces[0];
            s.panes[&ws.screens[0].active_pane].tabs[0]
        });
        let surface = mux.surface(sid).unwrap();
        assert_eq!(surface.name().as_deref(), Some("worker-9"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut saw = false;
        while std::time::Instant::now() < deadline {
            if let Ok(Ok(text)) = surface.try_with_terminal(|t| t.plain_text()) {
                if text.contains("MTYX_LAYOUT_ARGV_OK") {
                    saw = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(saw, "recorded argv + env should have produced the marker");
    }

    #[test]
    fn apply_layout_failure_names_pane_index_and_id() {
        let mux = test_mux();
        let bad_tab = LayoutTab::Pty {
            name: None,
            cwd: None,
            command: Some(vec!["/nonexistent/mtyx-layout-fail".to_string()]),
            env: BTreeMap::new(),
        };
        let doc = layout_doc_with(
            "faildoc",
            LayoutNode::Split {
                dir: LayoutDir::Right,
                ratio: 0.5,
                a: Box::new(LayoutNode::Leaf { pane: 0 }),
                b: Box::new(LayoutNode::Leaf { pane: 1 }),
            },
            vec![
                LayoutPane { name: None, active_tab: 0, tabs: vec![layout_cat_tab()] },
                LayoutPane { name: None, active_tab: 0, tabs: vec![layout_cat_tab(), bad_tab] },
            ],
        );
        let err = mux.apply_layout("faildoc", &doc).unwrap_err().to_string();
        assert!(err.contains("pane 1"), "error should name pane index 1: {err}");
        // The already-created pane id is named too (AC7).
        let pane_id = mux.with_state(|s| {
            let mut ids = Vec::new();
            s.workspaces[0].screens[0].root.pane_ids(&mut ids);
            ids[1]
        });
        assert!(err.contains(&format!("pane-id {pane_id}")), "error was: {err}");
    }

    // Issue #129: this half writes a marker and waits for `/bin/cat` to
    // echo it. Windows has no cat-equivalent in the idle child (PowerShell
    // Start-Sleep does not echo). The registry assertions above the write
    // do not need a PTY echo, but the test is one function; gating the
    // whole test keeps Linux coverage and avoids a false Windows failure.
    // Unfixable-on-windows without a POSIX echo child.
    #[test]
    #[cfg(unix)]
    fn detect_agent_caches_result_and_agent_pattern_add_extends_registry() {
        use crate::agent_detect::{Confidence, PatternKind};
        use std::time::{Duration, Instant};

        let mux = real_pty_mux();
        mux.new_workspace(None, None).unwrap();
        let surface_id = mux.with_state(|s| {
            let pane = s.workspaces[0].screens[0].active_pane;
            s.panes[&pane].tabs[0]
        });
        let surface = mux.surface(surface_id).unwrap();
        assert!(surface.detected_agent().is_none(), "no detection cached yet");

        // A user pattern extends the registry on top of the bundled one.
        let custom = AgentPattern {
            name: "myagent".into(),
            kind: PatternKind::Screen,
            pattern: "MYMARKER>".into(),
            confidence: Confidence::Medium,
            case_insensitive: false,
        };
        mux.agent_pattern_add(custom.clone()).unwrap();
        let listed = mux.agent_pattern_list().unwrap();
        assert!(listed.iter().any(|p| p.name == "myagent" && p.pattern == "MYMARKER>"));
        assert!(listed.iter().any(|p| p.name == "claude"), "bundled patterns stay listed");

        // Duplicate adds are rejected, not duplicated.
        assert!(mux.agent_pattern_add(custom.clone()).is_err());

        // /bin/cat echoes its input on the pty: write the marker and poll
        // until the echo lands on the screen, then detect.
        surface.write_bytes(b"MYMARKER> ").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut detection = Detection::unknown("no run yet");
        while Instant::now() < deadline {
            detection = mux.detect_agent(surface_id).unwrap();
            if detection.agent == "myagent" {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(detection.agent, "myagent");
        assert_eq!(detection.confidence, Some(Confidence::Medium));
        assert!(detection.evidence.contains("MYMARKER>"), "evidence: {:?}", detection.evidence);

        // The result is cached on the surface (pane_json / sidebar read it).
        assert_eq!(surface.detected_agent().unwrap().agent, "myagent");

        // Unknown surfaces error; removal drops only the custom pattern.
        assert!(mux.detect_agent(surface_id + 999).is_err());
        mux.agent_pattern_remove("myagent").unwrap();
        assert!(mux.agent_pattern_remove("myagent").is_err(), "no longer present");
        assert!(!mux.agent_pattern_list().unwrap().iter().any(|p| p.name == "myagent"));
    }

    #[test]
    fn report_agent_stores_message_and_agent_name() {
        // Issue #75: a report carries an optional agent name (for the
        // name-addressed verbs) and an optional free-text message (the
        // "last message" `list-agents` shows). The name outlives interim
        // reports that omit it; the message reflects the latest report.
        let mux = test_mux();
        mux.new_workspace(None, None).unwrap();
        let surface = mux.with_state(|s| {
            let pane = s.workspaces[0].screens[0].active_pane;
            s.panes[&pane].tabs[0]
        });

        let report = mux
            .report_agent(
                surface,
                AgentState::Working,
                AgentStateSource::Socket,
                Some("sess-9".into()),
                Some("worker-1".into()),
                Some("compiling".into()),
            )
            .unwrap();
        assert_eq!(report.agent.as_deref(), Some("worker-1"));
        assert_eq!(report.message.as_deref(), Some("compiling"));

        let agents = mux.list_agents(None, None);
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].1.agent.as_deref(), Some("worker-1"));
        assert_eq!(agents[0].1.message.as_deref(), Some("compiling"));

        // A later report that omits both keeps the pane's name (so
        // name addressing survives interim reports) but clears the
        // message (last report wins).
        let report = mux
            .report_agent(surface, AgentState::Idle, AgentStateSource::Socket, None, None, None)
            .unwrap();
        assert_eq!(report.message, None);
        assert_eq!(report.agent.as_deref(), Some("worker-1"));

        // A report carrying a new name replaces the old one.
        let report = mux
            .report_agent(
                surface,
                AgentState::Done,
                AgentStateSource::Hook,
                None,
                Some("renamed".into()),
                None,
            )
            .unwrap();
        assert_eq!(report.agent.as_deref(), Some("renamed"));
    }

    #[test]
    fn resolve_agent_target_exact_ambiguous_and_id_fallback() {
        let mux = test_mux();
        mux.new_workspace(Some("a".into()), None).unwrap();
        mux.new_workspace(Some("b".into()), None).unwrap();
        let (s1, s2) = mux.with_state(|s| {
            let t1 = s.panes[&s.workspaces[0].screens[0].active_pane].tabs[0];
            let t2 = s.panes[&s.workspaces[1].screens[0].active_pane].tabs[0];
            (t1, t2)
        });

        // No reports yet: a name lookup fails, but numeric ids work.
        assert!(mux.resolve_agent_target("worker").is_err());
        assert_eq!(mux.resolve_agent_target(&s1.to_string()).unwrap(), s1);
        assert!(mux.resolve_agent_target("999999").is_err());

        // One surface named "worker": exact match wins, id still works.
        mux.report_agent(
            s1,
            AgentState::Working,
            AgentStateSource::Socket,
            None,
            Some("worker".into()),
            None,
        )
        .unwrap();
        assert_eq!(mux.resolve_agent_target("worker").unwrap(), s1);
        assert_eq!(mux.resolve_agent_target(&s1.to_string()).unwrap(), s1);

        // Two surfaces named "worker": ambiguous, listing both ids.
        mux.report_agent(
            s2,
            AgentState::Working,
            AgentStateSource::Socket,
            None,
            Some("worker".into()),
            None,
        )
        .unwrap();
        let err = mux.resolve_agent_target("worker").unwrap_err().to_string();
        assert!(err.contains("ambiguous"), "got: {err}");
        assert!(err.contains(&s1.to_string()) && err.contains(&s2.to_string()), "got: {err}");
    }

    #[test]
    fn move_workspace_reorders_and_tracks_active_workspace() {
        let mux = test_mux();
        mux.new_workspace(Some("one".into()), None).unwrap();
        mux.new_workspace(Some("two".into()), None).unwrap();
        mux.new_workspace(Some("three".into()), None).unwrap();
        let (ws1, ws2, ws3) =
            mux.with_state(|s| (s.workspaces[0].id, s.workspaces[1].id, s.workspaces[2].id));

        assert!(mux.move_workspace(ws3, 0));
        mux.with_state(|s| {
            assert_eq!(
                s.workspaces.iter().map(|ws| ws.id).collect::<Vec<_>>(),
                vec![ws3, ws1, ws2]
            );
            assert_eq!(s.active_workspace, 0);
        });

        assert!(mux.move_workspace(ws1, 99));
        mux.with_state(|s| {
            assert_eq!(
                s.workspaces.iter().map(|ws| ws.id).collect::<Vec<_>>(),
                vec![ws3, ws2, ws1]
            );
            assert_eq!(s.active_workspace, 0);
        });
    }

    // --- Per-pane git worktrees (issue #77) ---

    /// A temp git repo with one commit, for worktree tests. `git` is
    /// part of the pinned dev environment (AGENTS.md; CI images).
    fn temp_git_repo(name: &str) -> std::path::PathBuf {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mtyx-mux-wt-{name}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let out = std::process::Command::new("git").arg("init").arg(&dir).output();
        if let Ok(out) = out {
            assert!(out.status.success(), "git init failed: {}", String::from_utf8_lossy(&out.stderr));
        }
        let out = std::process::Command::new("git")
            .args(["-c", "user.email=mtyx@test", "-c", "user.name=mtyx"])
            .args(["commit", "--allow-empty", "-m", "init"])
            .current_dir(&dir)
            .output();
        if let Ok(out) = out {
            assert!(
                out.status.success(),
                "git commit failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        dir
    }

    /// A workspace whose pane's active tab is parked inside `repo`, so
    /// worktree ops can resolve the repository from the pane's cwd.
    fn pane_parked_in_repo(mux: &Arc<Mux>, repo: &std::path::Path) -> PaneId {
        let s1 = mux.new_workspace(None, None).unwrap();
        let pane = mux.with_state(|s| s.pane_of(s1.id).unwrap());
        mux.new_tab(Some(pane), Some(repo.to_string_lossy().into_owned()), None).unwrap();
        pane
    }

    #[test]
    fn pane_worktree_create_records_and_lists_history() {
        let mux = test_mux();
        let repo = temp_git_repo("create-list");
        let pane = pane_parked_in_repo(&mux, &repo);

        let r1 = mux.pane_worktree_create(pane, "feat-auth", Some("auth".into())).unwrap();
        assert_eq!(r1.branch, "feat-auth");
        assert_eq!(r1.label.as_deref(), Some("auth"));
        // Default pattern: <repo>/../<repo>.<branch>/ (issue #77 AC1/AC6).
        assert!(
            r1.path.ends_with(".feat-auth"),
            "default pattern should be <repo>.<branch>, got {}",
            r1.path
        );
        let wt1 = std::path::PathBuf::from(&r1.path);
        assert!(wt1.is_dir(), "worktree {} should exist on disk", r1.path);
        assert!(wt1.join(".git").is_file(), "linked worktree carries a .git file");
        assert!(r1.created_at_ms > 0);

        // A pane accumulates worktrees over its lifetime (AC2).
        let r2 = mux.pane_worktree_create(pane, "feat-docs", None).unwrap();
        let list = mux.pane_worktree_list(pane).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].branch, "feat-auth");
        assert_eq!(list[1].branch, "feat-docs");
        assert_eq!(list[1].label, None);
        assert!(mux.pane_worktree_list(9999).is_err(), "unknown pane should error");

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&r1.path);
        let _ = std::fs::remove_dir_all(&r2.path);
    }

    #[test]
    fn pane_worktree_remove_prunes_and_drops_record() {
        let mux = test_mux();
        let repo = temp_git_repo("remove");
        let pane = pane_parked_in_repo(&mux, &repo);
        let record = mux.pane_worktree_create(pane, "feat-auth", None).unwrap();
        // The pane's active tab is parked in the REPO (not the
        // worktree), so remove is allowed.

        mux.pane_worktree_remove(pane, "feat-auth").unwrap();
        assert!(mux.pane_worktree_list(pane).unwrap().is_empty());
        assert!(!std::path::PathBuf::from(&record.path).exists(), "worktree dir should be gone");
        // git's own registry no longer knows the branch (remove + prune).
        let out = std::process::Command::new("git")
            .args(["worktree", "list"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(out.status.success());
        let listing = String::from_utf8_lossy(&out.stdout);
        assert!(
            !listing.contains("feat-auth"),
            "git worktree list should drop feat-auth: {listing}"
        );

        // Removing again finds no record.
        assert!(mux.pane_worktree_remove(pane, "feat-auth").is_err());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn new_tab_with_branch_spawns_inside_worktree() {
        let mux = test_mux();
        let repo = temp_git_repo("new-tab-branch");
        let s1 = mux.new_workspace(None, None).unwrap();
        let pane = mux.with_state(|s| s.pane_of(s1.id).unwrap());

        // AC4: the worktree is created BEFORE the surface spawns, so the
        // pane starts inside it by construction.
        let (surface, record) = mux
            .new_tab_with_worktree(
                Some(pane),
                Some(repo.to_string_lossy().into_owned()),
                None,
                "feat-nt",
                Some("auth".into()),
            )
            .unwrap();
        assert_eq!(surface.cwd().as_deref(), Some(record.path.as_str()));
        assert!(std::path::PathBuf::from(&record.path).is_dir());
        let list = mux.pane_worktree_list(pane).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].branch, "feat-nt");
        assert_eq!(list[0].label.as_deref(), Some("auth"));

        // Split with a branch: the NEW pane starts inside its worktree
        // and owns the record.
        let (s2, rec2) =
            mux.split_with_worktree(pane, SplitDir::Right, None, "feat-split", None).unwrap();
        assert_eq!(s2.cwd().as_deref(), Some(rec2.path.as_str()));
        let p2 = mux.with_state(|s| s.pane_of(s2.id).unwrap());
        assert_eq!(mux.pane_worktree_list(p2).unwrap().len(), 1);
        assert_eq!(
            mux.pane_worktree_list(pane).unwrap().len(),
            1,
            "the split's worktree record belongs to the new pane"
        );

        // Empty session: a branch-aware new tab creates the workspace
        // with its pane already inside the worktree.
        let mux2 = test_mux();
        let (s3, rec3) = mux2
            .new_tab_with_worktree(
                None,
                Some(repo.to_string_lossy().into_owned()),
                None,
                "feat-empty",
                None,
            )
            .unwrap();
        assert_eq!(s3.cwd().as_deref(), Some(rec3.path.as_str()));
        let p3 = mux2.with_state(|s| s.pane_of(s3.id).unwrap());
        assert_eq!(mux2.pane_worktree_list(p3).unwrap().len(), 1);

        // A worktree failure propagates and spawns nothing.
        let before = mux2.with_state(|s| s.surfaces.len());
        assert!(mux2
            .new_tab_with_worktree(
                None,
                Some(repo.to_string_lossy().into_owned()),
                None,
                "bad..name",
                None
            )
            .is_err());
        assert_eq!(mux2.with_state(|s| s.surfaces.len()), before);

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&record.path);
        let _ = std::fs::remove_dir_all(&rec2.path);
        let _ = std::fs::remove_dir_all(&rec3.path);
    }

    #[test]
    fn pane_worktree_create_failure_leaves_no_record() {
        let mux = test_mux();
        let repo = temp_git_repo("create-failure");
        let pane = pane_parked_in_repo(&mux, &repo);

        let err = mux.pane_worktree_create(pane, "bad..name", None).unwrap_err();
        assert!(
            err.to_string().contains("not a valid branch name"),
            "git's error should propagate (AC7), got: {err}"
        );
        assert!(mux.pane_worktree_list(pane).unwrap().is_empty(), "no record on failure (AC7)");
        // The pane's working directory is unchanged.
        let cwd = mux.with_state(|s| {
            let active = s.panes[&pane].active_surface().unwrap();
            s.surfaces[&active].cwd()
        });
        assert_eq!(
            cwd.as_deref(),
            Some(repo.to_string_lossy().as_ref()),
            "pane cwd unchanged (AC7)"
        );

        // Not-in-a-repo also propagates cleanly.
        let bare = std::env::temp_dir().join(format!("mtyx-mux-wt-bare-{}", std::process::id()));
        std::fs::create_dir_all(&bare).unwrap();
        mux.new_tab(Some(pane), Some(bare.to_string_lossy().into_owned()), None).unwrap();
        let err = mux.pane_worktree_create(pane, "feat-x", None).unwrap_err();
        assert!(err.to_string().contains("not inside a git repository"), "got: {err}");
        assert!(mux.pane_worktree_list(pane).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&bare);
    }

    // ---- Issue #92: durable notifications + per-client read state ----

    /// AC1 (state half): records are stored per pane, and a client that
    /// never acked sees all of them; acking moves the mark so a later read
    /// sees nothing. Ids are daemon-global and strictly increasing.
    #[test]
    fn unread_and_ack_round_trip() {
        let mux = test_mux();
        let a = mux.record_notification(10, String::new(), "first".into());
        let b = mux.record_notification(10, "T".into(), "second".into());
        let other_pane = mux.record_notification(99, String::new(), "elsewhere".into());
        assert!(a.id < b.id && b.id < other_pane.id, "ids must be monotonic globally");

        assert_eq!(mux.notifications_for(10).len(), 2);
        let unread = mux.unread_notifications("alice", Some(10));
        assert_eq!(
            unread.iter().map(|r| r.body.as_str()).collect::<Vec<_>>(),
            vec!["first", "second"]
        );
        // A different client's read state is independent.
        assert_eq!(mux.unread_notifications("bob", Some(10)).len(), 2);

        let applied = mux.ack_notifications("alice", Some(10), None);
        assert_eq!(applied, vec![(10, b.id)]);
        assert!(
            mux.unread_notifications("alice", Some(10)).is_empty(),
            "acked client sees nothing"
        );
        assert_eq!(mux.unread_notifications("bob", Some(10)).len(), 2, "other client unaffected");
        // Bob's pane is still unread for alice too.
        assert_eq!(mux.unread_notifications("alice", None).len(), 1);
    }

    /// AC1: an explicit id acks only up to that id (a later record still
    /// replays), and re-acking an older id never rewinds the mark.
    #[test]
    fn partial_ack_and_no_rewind() {
        let mux = test_mux();
        let first = mux.record_notification(1, String::new(), "a".into());
        let second = mux.record_notification(1, String::new(), "b".into());
        assert_eq!(mux.ack_notifications("c", Some(1), Some(first.id)), vec![(1, first.id)]);
        let unread: Vec<_> =
            mux.unread_notifications("c", Some(1)).into_iter().map(|r| r.id).collect();
        assert_eq!(unread, vec![second.id]);
        // Re-ack the older id: the mark must not move backwards.
        assert!(mux.ack_notifications("c", Some(1), Some(first.id)).is_empty());
        assert_eq!(mux.client_read_mark("c", 1), Some(first.id));
        assert_eq!(mux.unread_notifications("c", Some(1)).len(), 1);
    }

    /// AC2 (ring bound, through the mux): more than the cap keeps only
    /// the newest records; the oldest ids are gone.
    #[test]
    fn ring_is_bounded_at_capacity() {
        let mux = test_mux();
        let cap = crate::notify::NOTIFICATION_RING_CAPACITY;
        let mut last_id = 0;
        for i in 0..(cap + 25) {
            last_id = mux.record_notification(5, String::new(), format!("n{i}")).id;
        }
        let stored = mux.notifications_for(5);
        assert_eq!(stored.len(), cap, "ring must be capped at {cap}");
        assert_eq!(stored.last().unwrap().id, last_id, "newest record retained");
        assert_eq!(stored.first().unwrap().body, "n25".to_string(), "oldest 25 records evicted");
    }

    /// A pane whose surface exits drops its ring and every client's read
    /// mark for it; other panes are untouched.
    #[test]
    fn surface_exit_forgets_ring_and_marks() {
        let mux = test_mux();
        mux.record_notification(7, String::new(), "x".into());
        mux.record_notification(8, String::new(), "y".into());
        mux.ack_notifications("d", Some(7), None);
        mux.forget_surface_notifications(7);
        assert!(mux.notifications_for(7).is_empty());
        assert_eq!(mux.client_read_mark("d", 7), None);
        assert_eq!(mux.notifications_for(8).len(), 1);
    }

    #[test]
    fn list_notifications_filters_by_client_surface_and_unread() {
        let mux = test_mux();
        let n1 = mux.record_notification(10, "t1".into(), "b1".into());
        let n2 = mux.record_notification(20, "t2".into(), "b2".into());
        let n3 = mux.record_notification(10, "t3".into(), "b3".into());

        // Ack n1 on surface 10 for alice only.
        mux.ack_notifications("alice", Some(10), Some(n1.id));

        // All notifications for alice: sorted by id ascending, n1 is read, n2 and n3 unread.
        let all_alice = mux.list_notifications("alice", None, false);
        assert_eq!(
            all_alice.iter().map(|(r, u)| (r.id, r.surface, *u)).collect::<Vec<_>>(),
            vec![(n1.id, 10, false), (n2.id, 20, true), (n3.id, 10, true)]
        );

        // Unread-only for alice excludes n1.
        let unread_alice = mux.list_notifications("alice", None, true);
        assert_eq!(
            unread_alice.iter().map(|(r, u)| (r.id, r.surface, *u)).collect::<Vec<_>>(),
            vec![(n2.id, 20, true), (n3.id, 10, true)]
        );

        // Surface filter + all for alice shows both n1 (read) and n3 (unread).
        let s10_alice = mux.list_notifications("alice", Some(10), false);
        assert_eq!(
            s10_alice.iter().map(|(r, u)| (r.id, *u)).collect::<Vec<_>>(),
            vec![(n1.id, false), (n3.id, true)]
        );

        // Surface filter + unread-only for alice shows only n3.
        let s10_unread = mux.list_notifications("alice", Some(10), true);
        assert_eq!(
            s10_unread.iter().map(|(r, u)| (r.id, *u)).collect::<Vec<_>>(),
            vec![(n3.id, true)]
        );

        // Client bob has independent read state: all three are unread.
        let all_bob = mux.list_notifications("bob", None, false);
        assert_eq!(
            all_bob.iter().map(|(r, u)| (r.id, *u)).collect::<Vec<_>>(),
            vec![(n1.id, true), (n2.id, true), (n3.id, true)]
        );

        // Unknown surface yields empty vec.
        assert!(mux.list_notifications("alice", Some(999), false).is_empty());
    }

    // ---- Issue #217: a closed surface's agent/notification rows are purged ----

    /// The `agent-register` handler's registration: a unique name at HOOK
    /// authority. (The duplicate-name scan it runs first is exercised over
    /// the socket in `tests/close_purge.rs`.)
    fn register_named_agent(mux: &Arc<Mux>, surface: SurfaceId, name: &str) {
        let (state, session, message) = match mux.surface(surface).and_then(|s| s.agent_report()) {
            Some(report) => (report.state, report.session, report.message),
            None => (AgentState::Unknown, None, None),
        };
        mux.report_agent(
            surface,
            state,
            AgentStateSource::Hook,
            session,
            Some(name.to_string()),
            message,
        )
        .unwrap();
    }

    /// Fixture for the close-path purge tests: two workspaces. The first
    /// ("doomed") carries the named agent `worker` plus two durable
    /// notifications, with read marks from two clients (a partial ack and an
    /// ack-all); the second ("keeper") has one notification and is the
    /// untouched control. Returns both surfaces and the doomed workspace.
    fn purge_fixture(mux: &Arc<Mux>) -> (Arc<Surface>, Arc<Surface>, WorkspaceId) {
        let named = mux.new_workspace(Some("doomed".into()), None).unwrap();
        let survivor = mux.new_workspace(Some("keeper".into()), None).unwrap();
        let doomed_ws =
            mux.with_state(|s| s.workspaces.iter().find(|ws| ws.name == "doomed").unwrap().id);
        register_named_agent(mux, named.id, "worker");
        assert_eq!(mux.resolve_agent_target("worker").unwrap(), named.id);
        let first = mux.record_notification(named.id, String::new(), "first".into());
        mux.record_notification(named.id, String::new(), "second".into());
        mux.record_notification(survivor.id, String::new(), "kept".into());
        mux.ack_notifications("alice", Some(named.id), Some(first.id));
        mux.ack_notifications("bob", Some(named.id), None);
        assert_eq!(mux.client_read_mark("alice", named.id), Some(first.id));
        assert_eq!(mux.notifications_for(named.id).len(), 2);
        (named, survivor, doomed_ws)
    }

    /// Issue #217: nothing references `named` any more — `list_agents`
    /// (what the `list-agents` verb reads) has no row for it and its name
    /// no longer resolves; a handle kept past the close (a frontend's, a
    /// waiter's) is sealed and sees no report; its notification ring and
    /// BOTH clients' read marks are gone. The keeper's own rows must survive.
    fn assert_rows_purged(mux: &Arc<Mux>, named: &Arc<Surface>, keeper: &Arc<Surface>) {
        let agents = mux.list_agents(None, None);
        assert!(
            agents.iter().all(|(id, report)| {
                *id != named.id && report.agent.as_deref() != Some("worker")
            }),
            "ghost agent rows after close: {agents:?}"
        );
        assert!(
            mux.resolve_agent_target("worker").is_err(),
            "a closed pane's name must not resolve"
        );
        assert!(named.is_closed(), "a handle kept past the close must be sealed");
        assert_eq!(named.agent_report(), None, "a closed surface keeps no agent report");

        assert!(mux.notifications_for(named.id).is_empty(), "the closed pane's ring survived");
        assert!(
            mux.all_notifications().iter().all(|r| r.surface != named.id),
            "the closed pane's rows are still listed"
        );
        assert_eq!(mux.client_read_mark("alice", named.id), None, "partial-ack mark survived");
        assert_eq!(mux.client_read_mark("bob", named.id), None, "ack-all mark survived");
        assert_eq!(mux.unread_notifications("alice", None).len(), 1, "only the keeper's row");

        assert_eq!(mux.notifications_for(keeper.id).len(), 1, "other panes are untouched");
    }

    /// Issue #217: the name is reusable at once — the scan `agent-register`
    /// runs before registering finds no holder, and a fresh pane registered
    /// under the name is the one the name resolves to.
    fn assert_name_reusable(mux: &Arc<Mux>) -> SurfaceId {
        let fresh = mux.new_tab(None, None, None).unwrap();
        let holder = mux
            .list_agents(None, None)
            .into_iter()
            .find(|(id, report)| *id != fresh.id && report.agent.as_deref() == Some("worker"));
        assert!(holder.is_none(), "the closed pane still holds the name: {holder:?}");
        register_named_agent(mux, fresh.id, "worker");
        assert_eq!(
            mux.resolve_agent_target("worker").unwrap(),
            fresh.id,
            "the reused name must address the new pane"
        );
        let named_worker = mux
            .list_agents(None, None)
            .into_iter()
            .filter(|(_, report)| report.agent.as_deref() == Some("worker"))
            .count();
        assert_eq!(named_worker, 1, "exactly one registration after reuse");
        fresh.id
    }

    /// Poll until `cond` holds or the budget runs out (the reader thread's
    /// EOF handling is asynchronous).
    fn wait_until(timeout: std::time::Duration, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while !cond() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        true
    }

    /// Tab close: a sibling tab keeps the pane alive, so this is the
    /// `close-surface` path on its own.
    #[test]
    fn close_surface_purges_agent_and_notification_rows() {
        let mux = test_mux();
        let (named, survivor, _) = purge_fixture(&mux);
        let pane = mux.with_state(|s| s.pane_of(named.id).unwrap());
        mux.new_tab(Some(pane), None, None).unwrap();
        mux.close_surface(named.id);
        mux.with_state(|s| assert!(s.panes.contains_key(&pane), "the sibling tab keeps the pane"));
        assert_rows_purged(&mux, &named, &survivor);
        assert_name_reusable(&mux);
    }

    /// Pane close (`close-pane`).
    #[test]
    fn close_pane_purges_agent_and_notification_rows() {
        let mux = test_mux();
        let (named, survivor, _) = purge_fixture(&mux);
        let pane = mux.with_state(|s| s.pane_of(named.id).unwrap());
        mux.close_pane(pane);
        mux.with_state(|s| assert!(!s.panes.contains_key(&pane)));
        assert_rows_purged(&mux, &named, &survivor);
        assert_name_reusable(&mux);
    }

    /// Screen close (`close-screen`).
    #[test]
    fn close_screen_purges_agent_and_notification_rows() {
        let mux = test_mux();
        let (named, survivor, _) = purge_fixture(&mux);
        let pane = mux.with_state(|s| s.pane_of(named.id).unwrap());
        let screen_id = mux.with_state(|s| {
            let (wi, si) = s.screen_of(pane).unwrap();
            s.workspaces[wi].screens[si].id
        });
        assert!(mux.close_screen(screen_id));
        assert_rows_purged(&mux, &named, &survivor);
        assert_name_reusable(&mux);
    }

    /// Workspace close (`close-workspace`).
    #[test]
    fn close_workspace_purges_agent_and_notification_rows() {
        let mux = test_mux();
        let (named, survivor, doomed_ws) = purge_fixture(&mux);
        assert!(mux.close_workspace(doomed_ws));
        mux.with_state(|s| assert!(s.workspaces.iter().all(|ws| ws.id != doomed_ws)));
        assert_rows_purged(&mux, &named, &survivor);
        assert_name_reusable(&mux);
    }

    /// Session gc: tearing the session down purges EVERY surface's rows —
    /// no agent registration, notification ring or read mark outlives it.
    #[test]
    fn shutdown_purges_agent_and_notification_rows() {
        let mux = test_mux();
        let (named, survivor, _) = purge_fixture(&mux);
        register_named_agent(&mux, survivor.id, "keeper-agent");
        mux.shutdown();
        assert!(mux.list_agents(None, None).is_empty(), "no agent outlives the session");
        assert!(mux.all_notifications().is_empty(), "no notification row outlives the session");
        for client in ["alice", "bob"] {
            for surface in [named.id, survivor.id] {
                assert_eq!(mux.client_read_mark(client, surface), None, "read mark survived");
            }
        }
        assert!(named.is_closed() && survivor.is_closed(), "every surface is sealed");
        assert_eq!(named.agent_report(), None);
        assert_eq!(survivor.agent_report(), None);
    }

    /// The reap path — a child that exits on its own — reaches the same
    /// choke point from the reader thread's `surface_exited`: signalled
    /// directly here, with no mux close call involved.
    #[test]
    #[cfg(unix)]
    fn surface_exit_reap_purges_agent_and_notification_rows() {
        let mux = Mux::new(
            "test-reap-purge",
            SurfaceOptions {
                command: Some(vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "exec sleep 30".to_string(),
                ]),
                ..Default::default()
            },
        );
        let (named, survivor, _) = purge_fixture(&mux);
        let pid = named.child_pid().unwrap();
        assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) }, 0);
        assert!(
            wait_until(std::time::Duration::from_secs(10), || {
                !mux.with_state(|s| s.surfaces.contains_key(&named.id))
            }),
            "the exited surface was not reaped"
        );
        assert!(named.is_dead());
        assert_rows_purged(&mux, &named, &survivor);
        assert_name_reusable(&mux);
    }

    /// The seal: a report racing in after the close is refused, not applied.
    #[test]
    fn closed_surface_refuses_further_agent_reports() {
        let mux = test_mux();
        let surface = mux.new_workspace(None, None).unwrap();
        register_named_agent(&mux, surface.id, "worker");
        assert!(!surface.is_closed());
        surface.kill();
        assert!(surface.is_closed());
        assert_eq!(surface.agent_report(), None);
        // Any tier, any name: nothing re-registers on a closed surface ...
        assert_eq!(
            surface.set_agent_report(
                AgentState::Working,
                AgentStateSource::Hook,
                None,
                Some("worker".into()),
                None
            ),
            None
        );
        assert_eq!(
            mux.report_surface_agent(
                &surface,
                AgentState::Working,
                AgentStateSource::Osc7501,
                None,
                None,
                None
            ),
            None
        );
        assert_eq!(surface.agent_report(), None);
    }

    /// The seal, end to end: output a closed pane's child emits while dying
    /// must not re-create rows or publish agent/notification events for the
    /// dead id. The child prints an OSC 9 notification on SIGTERM, so those
    /// bytes land AFTER the close sealed the surface and BEFORE the reader
    /// observes EOF; subscribers hear nothing but the exit.
    #[test]
    #[cfg(unix)]
    fn reader_output_after_close_does_not_resurrect_rows() {
        let mux = Mux::new(
            "test-close-seal",
            SurfaceOptions {
                command: Some(vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "trap 'printf \"\\033]9;late\\007\"; exit 0' TERM; \
                     printf '\\033]9;early\\007'; sleep 30"
                        .to_string(),
                ]),
                ..Default::default()
            },
        );
        let surface = mux.new_workspace(None, None).unwrap();
        assert!(
            wait_until(std::time::Duration::from_secs(10), || {
                mux.notifications_for(surface.id).len() == 1
            }),
            "the pre-close notification was not recorded"
        );
        register_named_agent(&mux, surface.id, "worker");
        let events = mux.subscribe();
        let pane = mux.with_state(|s| s.pane_of(surface.id).unwrap());
        mux.close_pane(pane);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            match events.recv_timeout(remaining) {
                Ok(MuxEvent::SurfaceExited(id)) if id == surface.id => break,
                Ok(MuxEvent::AgentStateChanged { surface: s, .. }) if s == surface.id => {
                    panic!("a closed pane published an agent-state change")
                }
                Ok(MuxEvent::OscNotification { surface: s, .. }) if s == surface.id => {
                    panic!("a closed pane published a notification")
                }
                Ok(_) => continue,
                Err(_) => panic!("the closed pane's exit was never observed"),
            }
        }
        // Everything the reader published precedes its exit event; nothing
        // may be queued behind it either.
        while let Ok(event) = events.try_recv() {
            assert!(
                !matches!(
                    event,
                    MuxEvent::AgentStateChanged { surface: s, .. } | MuxEvent::OscNotification { surface: s, .. }
                        if s == surface.id
                ),
                "a closed pane published {event:?}"
            );
        }
        assert!(surface.is_dead());
        assert!(mux.notifications_for(surface.id).is_empty(), "late output re-created the ring");
        assert!(mux.all_notifications().is_empty(), "late output re-created a row");
        assert!(mux.list_agents(None, None).is_empty(), "late output re-registered the agent");
    }

    #[test]
    fn new_workspace_and_tab_topology_return_valid_ids() {
        let mux = test_mux();
        let (surf1, pane1, screen1, ws1) = mux
            .new_workspace_topology_with_overrides(Some("top-test".into()), None, None, None)
            .expect("workspace topology should allocate");
        assert!(surf1.id > 0);
        assert!(pane1 > 0);
        assert!(screen1 > 0);
        assert!(ws1 > 0);

        let (surf2, pane2, screen2, ws2) = mux
            .new_tab_topology_with_overrides(Some(pane1), None, None, None, None)
            .expect("tab topology should allocate");
        assert!(surf2.id > 0);
        assert_eq!(pane2, pane1);
        assert_eq!(screen2, screen1);
        assert_eq!(ws2, ws1);
    }

    /// Everything currently queued for `rx`, in arrival order.
    fn drain(rx: &Receiver<MuxEvent>) -> Vec<MuxEvent> {
        rx.try_iter().collect()
    }

    /// Overflow `rx`'s bounded queue by `surplus` events, keeping `keeper`
    /// drained throughout (a subscriber that keeps up loses nothing).
    fn overflow(mux: &Mux, surplus: usize, keeper: &Receiver<MuxEvent>) {
        for i in 0..(SUBSCRIBER_QUEUE_CAPACITY + surplus) {
            mux.emit(MuxEvent::Status(format!("ev-{i}")));
            drop(drain(keeper));
        }
    }

    fn assert_is_warning(event: &MuxEvent, dropped: usize) {
        let MuxEvent::Status(message) = event else {
            panic!("expected the drop warning, got {event:?}")
        };
        assert!(
            message.contains(&format!("{dropped} events dropped")),
            "warning must carry the drop count: {message}"
        );
    }

    /// Issue #195 AC1/AC2: a subscriber that overflows its bounded queue
    /// loses the surplus — the bound is deliberate (issue #95) — and that
    /// loss is counted, per subscriber and mux-wide, instead of passing
    /// silently.
    #[test]
    fn subscriber_overflow_drops_are_counted_not_silent() {
        let mux = test_mux();
        let (slow_rx, slow_drops) = mux.subscribe_counted();
        let (fast_rx, fast_drops) = mux.subscribe_counted();
        assert_eq!(mux.dropped_events(), 0);

        overflow(&mux, 32, &fast_rx);

        assert_eq!(
            slow_drops.get(),
            32,
            "exactly the surplus is dropped for the stalled subscriber"
        );
        assert_eq!(fast_drops.get(), 0, "a subscriber that keeps up loses nothing");
        assert_eq!(mux.dropped_events(), 32, "the mux-wide total sums live subscribers");
        assert_eq!(
            drain(&slow_rx).len(),
            SUBSCRIBER_QUEUE_CAPACITY,
            "the bound is unchanged: CAPACITY queued, the surplus dropped"
        );
    }

    /// Issue #195 AC3: once a stalled subscriber drains, the very next
    /// delivery tells it what it missed — ahead of that event, so it knows
    /// of the gap before anything that came after it. One warning per stall;
    /// a subscriber that kept up never sees one.
    #[test]
    fn drained_subscriber_is_told_what_it_missed() {
        let mux = test_mux();
        let (slow_rx, slow_drops) = mux.subscribe_counted();
        let (fast_rx, _) = mux.subscribe_counted();
        overflow(&mux, 32, &fast_rx);
        drop(drain(&slow_rx));

        mux.emit(MuxEvent::TreeChanged);
        let told = drain(&slow_rx);
        assert_eq!(told.len(), 2, "warning, then the event: {told:?}");
        assert_is_warning(&told[0], 32);
        assert!(matches!(told[1], MuxEvent::TreeChanged), "{:?}", told[1]);

        // Only the subscriber that lost events is told.
        let fast = drain(&fast_rx);
        assert_eq!(fast.len(), 1, "a subscriber that kept up gets just the event: {fast:?}");
        assert!(matches!(fast[0], MuxEvent::TreeChanged));

        // One-shot: subsequent deliveries carry no second warning, and
        // telling the subscriber is not itself counted as a drop.
        mux.emit(MuxEvent::Empty);
        assert!(matches!(drain(&slow_rx).as_slice(), [MuxEvent::Empty]));
        assert_eq!(slow_drops.get(), 32);
    }

    /// Issue #195: a second stall is a new warning, carrying only what was
    /// dropped since the subscriber was last told; the counter stays
    /// cumulative.
    #[test]
    fn second_stall_warns_again_with_only_the_new_drops() {
        let mux = test_mux();
        let (rx, drops) = mux.subscribe_counted();
        for round in 0..2 {
            for i in 0..(SUBSCRIBER_QUEUE_CAPACITY + 8) {
                mux.emit(MuxEvent::Status(format!("r{round}-{i}")));
            }
            drop(drain(&rx));
            mux.emit(MuxEvent::Empty);
            let told = drain(&rx);
            assert_eq!(told.len(), 2, "round {round}: {told:?}");
            assert_is_warning(&told[0], 8);
            assert!(matches!(told[1], MuxEvent::Empty));
        }
        assert_eq!(drops.get(), 16, "cumulative across stalls");
        assert_eq!(mux.dropped_events(), 16);
    }

    /// Issue #195: the warning outranks the event it precedes. With exactly
    /// one slot free, the warning gets through and the event is counted as
    /// dropped — the subscriber must learn of the gap before anything past
    /// it.
    #[test]
    fn warning_outranks_the_event_when_one_slot_is_free() {
        let mux = test_mux();
        let (rx, drops) = mux.subscribe_counted();
        let (keeper, _) = mux.subscribe_counted();
        overflow(&mux, 32, &keeper);
        drop(rx.try_recv()); // exactly one slot free

        mux.emit(MuxEvent::TreeChanged);
        let queued = drain(&rx);
        assert_eq!(queued.len(), SUBSCRIBER_QUEUE_CAPACITY, "the 4095 left, plus the warning");
        assert_is_warning(queued.last().unwrap(), 32);
        assert!(rx.try_recv().is_err(), "the event lost the slot to the warning");
        assert_eq!(drops.get(), 33, "the displaced event is counted");
    }

    /// Issue #195: a still-full queue defers the warning and counts the
    /// event — nothing about the stall is lost or invented.
    #[test]
    fn still_full_subscriber_keeps_the_warning_owed() {
        let mux = test_mux();
        let (rx, drops) = mux.subscribe_counted();
        let (keeper, _) = mux.subscribe_counted();
        overflow(&mux, 32, &keeper);
        mux.emit(MuxEvent::TreeChanged);
        assert_eq!(drops.get(), 33, "no room: the event is dropped, the warning stays owed");
        assert!(drain(&rx).iter().all(|event| !matches!(event, MuxEvent::TreeChanged)));

        drop(drain(&rx));
        mux.emit(MuxEvent::Empty);
        let told = drain(&rx);
        assert_eq!(told.len(), 2, "{:?}", told);
        assert_is_warning(&told[0], 33);
        assert!(matches!(told[1], MuxEvent::Empty));
    }

    /// Issue #195 AC4: dropping a receiver still unsubscribes it on the next
    /// emit (the `retain` disconnected arm, unchanged), and a removed
    /// subscriber's drops stay in the mux-wide total instead of vanishing
    /// with it.
    #[test]
    fn disconnected_subscriber_is_removed_and_its_drops_are_kept() {
        let mux = test_mux();
        let (rx, rx_drops) = mux.subscribe_counted();
        let (gone, gone_drops) = mux.subscribe_counted();
        let (keeper, _) = mux.subscribe_counted();
        overflow(&mux, 32, &keeper);
        assert_eq!(mux.dropped_events(), 64, "both stalled subscribers overflowed");

        drop(gone);
        mux.emit(MuxEvent::TreeChanged);
        assert_eq!(
            mux.dropped_events(),
            65,
            "gone's 32 are folded in on removal; rx, still full, dropped one more"
        );
        assert_eq!(
            gone_drops.get(),
            32,
            "a disconnected subscriber's handle keeps its final count"
        );

        drop(rx);
        mux.emit(MuxEvent::TreeChanged);
        assert_eq!(rx_drops.get(), 33);
        assert_eq!(
            mux.dropped_events(),
            65,
            "rx's 33 are folded in too: the total never moves backwards"
        );

        // A fresh subscriber starts clean and the total is unaffected.
        let (fresh, fresh_drops) = mux.subscribe_counted();
        mux.emit(MuxEvent::Empty);
        assert!(matches!(fresh.try_recv(), Ok(MuxEvent::Empty)));
        assert_eq!(fresh_drops.get(), 0);
        assert_eq!(mux.dropped_events(), 65);
    }

    #[test]
    fn subscribe_bounded_queue_does_not_block_or_drop_slow_subscriber() {
        let mux = test_mux();
        let slow_rx = mux.subscribe();
        let fast_rx = mux.subscribe();

        for i in 0..(SUBSCRIBER_QUEUE_CAPACITY + 32) {
            mux.emit(MuxEvent::Status(format!("ev-{i}")));
        }

        // Fast subscriber still receives new events even though slow_rx is full.
        let mut received = 0;
        while fast_rx.try_recv().is_ok() {
            received += 1;
        }
        assert_eq!(received, SUBSCRIBER_QUEUE_CAPACITY);

        // Slow subscriber retains the bounded capacity without disconnecting.
        let mut slow_received = 0;
        while slow_rx.try_recv().is_ok() {
            slow_received += 1;
        }
        assert_eq!(slow_received, SUBSCRIBER_QUEUE_CAPACITY);
    }

    #[test]
    fn restore_workspace_sets_tab0_cwd_at_spawn_time() {
        let dir = std::env::temp_dir()
            .join(format!("mtyx-restore-cwd-test-{}", std::process::id()));
        let dir0 = dir.join("pane0");
        let dir1 = dir.join("pane1");
        std::fs::create_dir_all(&dir0).unwrap();
        std::fs::create_dir_all(&dir1).unwrap();
        let dir0_str = dir0.to_string_lossy().into_owned();
        let dir1_str = dir1.to_string_lossy().into_owned();

        let mux = test_mux();
        let ws = crate::persist::RestoreWorkspace {
            name: "restored",
            active_screen: 0,
            color: None,
            icon: None,
            screens: vec![crate::persist::RestoreScreen {
                name: None,
                active_pane_index: 0,
                layout: crate::persist::RestoreLayout::Split {
                    dir: SplitDir::Right,
                    ratio: 0.5,
                    a: Box::new(crate::persist::RestoreLayout::Leaf(0)),
                    b: Box::new(crate::persist::RestoreLayout::Leaf(1)),
                },
                panes: vec![
                    crate::persist::RestorePane {
                        name: None,
                        active_tab_index: 0,
                        tabs: vec![crate::persist::RestoreTab {
                            name: Some("t0"),
                            cwd: Some(&dir0_str),
                            remote: None,
                        }],
                    },
                    crate::persist::RestorePane {
                        name: None,
                        active_tab_index: 0,
                        tabs: vec![crate::persist::RestoreTab {
                            name: Some("t1"),
                            cwd: Some(&dir1_str),
                            remote: None,
                        }],
                    },
                ],
            }],
        };

        mux.restore_workspace(&ws).expect("restore_workspace should succeed");
        let cwds = mux.with_state(|s| {
            let mut ids = Vec::new();
            s.workspaces[0].screens[0].root.pane_ids(&mut ids);
            ids.iter()
                .map(|pid| {
                    let sid = s.panes[pid].tabs[0];
                    s.surfaces[&sid].cwd()
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(cwds[0].as_deref(), Some(dir0_str.as_str()));
        assert_eq!(cwds[1].as_deref(), Some(dir1_str.as_str()));

        mux.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn cwd_override(dir: &std::path::Path) -> SpawnOverrides {
        SpawnOverrides {
            command: None,
            extra_env: Vec::new(),
            cwd: Some(dir.to_string_lossy().into_owned()),
        }
    }

    /// Every `MuxEvent::Status` currently queued on `events`, in order
    /// (other event kinds are discarded).
    fn drain_statuses(events: &Receiver<MuxEvent>) -> Vec<String> {
        let mut statuses = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let MuxEvent::Status(message) = event {
                statuses.push(message);
            }
        }
        statuses
    }

    /// The live session the #196 round-trip test captures: `p1 | (p2 / p3)`
    /// with distinct cwds, non-default ratios, names on the two panes that
    /// survive, and `p3` active.
    fn stale_leaf_session(base: &std::path::Path) -> Arc<Mux> {
        let dir_a = base.join("a");
        let dir_c = base.join("c");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_c).unwrap();
        let (ov_a, ov_c) = (cwd_override(&dir_a), cwd_override(&dir_c));

        let mux = test_mux();
        let s1 = mux.new_workspace_with_overrides(Some("work".into()), None, Some(&ov_a)).unwrap();
        let p1 = mux.with_state(|s| s.pane_of(s1.id).unwrap());
        let s2 = mux
            .split_with_overrides(p1, SplitDir::Right, None, Some(&SpawnOverrides::default()), None)
            .unwrap();
        let p2 = mux.with_state(|s| s.pane_of(s2.id).unwrap());
        let s3 = mux.split_with_overrides(p2, SplitDir::Down, None, Some(&ov_c), None).unwrap();
        let p3 = mux.with_state(|s| s.pane_of(s3.id).unwrap());
        assert!(mux.set_ratio(p1, SplitDir::Right, 0.4));
        assert!(mux.set_ratio(p2, SplitDir::Down, 0.3));
        assert!(mux.rename_pane(p1, "alpha".into()));
        assert!(mux.rename_pane(p3, "gamma".into()));
        assert!(mux.focus_pane(p3));

        // The #196 premise: p2 is still a leaf of the layout tree but has
        // left `state.panes`.
        assert!(mux.state.lock().unwrap().panes.remove(&p2).is_some());
        mux
    }

    /// Issue #196: capture -> save -> load -> restore of a screen with 2
    /// live + 1 stale pane. The stale leaf used to be recorded as a second
    /// `Leaf(0)`, so restore split off a stranger pane and resolved a
    /// recorded pane to the wrong live pane; now exactly the two live
    /// panes come back, with their cwd, names, split geometry and focus.
    #[test]
    fn restore_round_trips_a_screen_with_a_stale_leaf() {
        let base =
            std::env::temp_dir().join(format!("mtyx-restore-stale-leaf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let live = stale_leaf_session(&base);
        let dir_a = base.join("a").to_string_lossy().into_owned();
        let dir_c = base.join("c").to_string_lossy().into_owned();

        let snapshot = live.with_state(|s| crate::persist::capture(s));
        let (_, path) = snapshot_scratch("stale_leaf_round_trip");
        snapshot.save(&path).unwrap();

        let restored = test_mux();
        let events = restored.subscribe();
        restored.restore_session_decided(crate::platform::SnapshotTrustDecision::Accept, &path);

        let statuses = drain_statuses(&events);
        assert!(
            !statuses.iter().any(
                |s| s.contains("failed to restore") || s.contains("no pane for snapshot index")
            ),
            "a stale leaf must restore cleanly, got statuses {statuses:?}"
        );
        restored.with_state(|s| {
            assert_eq!(s.workspaces.len(), 1);
            assert_eq!(s.workspaces[0].name, "work");
            let screen = &s.workspaces[0].screens[0];
            let mut ids = Vec::new();
            screen.root.pane_ids(&mut ids);
            assert_eq!(ids.len(), 2, "exactly the two live panes, not one per leaf: {ids:?}");
            match &screen.root {
                // p2's split lost its "a" side and collapsed; the p1/p3
                // split keeps its own ratio.
                Node::Split { dir, ratio, a, b } => {
                    assert!(matches!(dir, SplitDir::Right));
                    assert!((ratio - 0.4).abs() < 1e-6, "ratio {ratio}");
                    assert!(matches!(**a, Node::Leaf(_)));
                    assert!(matches!(**b, Node::Leaf(_)));
                }
                other => panic!("expected the surviving split, got {other:?}"),
            }
            let cwds: Vec<_> =
                ids.iter().map(|pid| s.surfaces[&s.panes[pid].tabs[0]].cwd()).collect();
            assert_eq!(cwds, vec![Some(dir_a.clone()), Some(dir_c.clone())]);
            let names: Vec<_> = ids.iter().map(|pid| s.panes[pid].name.clone()).collect();
            assert_eq!(names, vec![Some("alpha".into()), Some("gamma".into())]);
            assert_eq!(screen.active_pane, ids[1], "the recorded active pane (p3) stays active");
            assert_eq!(s.panes.len(), 2);
            assert_eq!(s.surfaces.len(), 2);
        });

        restored.shutdown();
        live.shutdown();
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Issue #196: a snapshot whose layout does not reference every
    /// recorded pane (here a single `Leaf(0)` for two panes - a malformed
    /// or hand-edited file) must degrade, not panic: the unreferenced pane
    /// is skipped with a Status and the rest of the screen still restores.
    #[test]
    fn restore_skips_a_recorded_pane_with_no_layout_leaf_instead_of_panicking() {
        let (_dir, path) = snapshot_scratch("unreferenced_pane");
        std::fs::write(
            &path,
            r#"{
                "workspaces": [{
                    "name": "work",
                    "active_screen": 0,
                    "screens": [{
                        "active_pane_index": 0,
                        "layout": { "Leaf": 0 },
                        "panes": [
                            { "name": "a", "active_tab_index": 0, "tabs": [{ "cwd": "/" }] },
                            { "name": "b", "active_tab_index": 0, "tabs": [{ "cwd": "/" }] }
                        ]
                    }]
                }],
                "active_workspace": 0
            }"#,
        )
        .unwrap();

        let mux = test_mux();
        let events = mux.subscribe();
        mux.restore_session_decided(crate::platform::SnapshotTrustDecision::Accept, &path);

        let statuses = drain_statuses(&events);
        assert!(
            statuses.iter().any(|s| s.contains("snapshot index 1")),
            "the skipped pane must be reported, got statuses {statuses:?}"
        );
        mux.with_state(|s| {
            let screen = &s.workspaces[0].screens[0];
            assert!(matches!(screen.root, Node::Leaf(_)));
            assert_eq!(s.panes.len(), 1);
            assert_eq!(s.panes.values().next().unwrap().name.as_deref(), Some("a"));
        });
        mux.shutdown();
    }

    /// Issue #196: a layout that claims one index twice is the exact shape
    /// the old capture aliasing wrote. Restore must refuse that screen
    /// loudly (per-workspace Status) instead of letting the second leaf
    /// overwrite the first in the pane map and mis-restore.
    #[test]
    fn restore_refuses_a_layout_that_repeats_a_leaf_index() {
        let (_dir, path) = snapshot_scratch("repeated_leaf");
        std::fs::write(
            &path,
            r#"{
                "workspaces": [{
                    "name": "work",
                    "active_screen": 0,
                    "screens": [{
                        "active_pane_index": 1,
                        "layout": {
                            "Split": {
                                "dir": "Right",
                                "ratio": 0.4,
                                "a": { "Leaf": 0 },
                                "b": { "Split": { "dir": "Down", "ratio": 0.3, "a": { "Leaf": 0 }, "b": { "Leaf": 1 } } }
                            }
                        },
                        "panes": [
                            { "name": "a", "active_tab_index": 0, "tabs": [{ "cwd": "/" }] },
                            { "name": "b", "active_tab_index": 0, "tabs": [{ "cwd": "/" }] }
                        ]
                    }]
                }],
                "active_workspace": 0
            }"#,
        )
        .unwrap();

        let mux = test_mux();
        let events = mux.subscribe();
        mux.restore_session_decided(crate::platform::SnapshotTrustDecision::Accept, &path);

        let statuses = drain_statuses(&events);
        assert!(
            statuses
                .iter()
                .any(|s| s.contains("failed to restore workspace") && s.contains("more than once")),
            "a repeated leaf index must be refused loudly, got statuses {statuses:?}"
        );
        mux.shutdown();
    }
}
