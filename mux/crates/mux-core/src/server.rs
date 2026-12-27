//! Control socket: a JSON-lines protocol over the platform transport.
//!
//! This is the attach surface for external frontends (the mtyx app, the
//! bundled `mtyx attach` client, scripts). One JSON request per line;
//! every request gets one JSON response line. Two commands additionally
//! turn the connection full-duplex:
//!
//! - `subscribe` — the server pushes `{"event":...}` lines (tree-changed,
//!   surface-output, surface-exited, title-changed, bell) interleaved
//!   with responses.
//! - `attach-surface` — PTYs receive `{"event":"vt-state"}` with a
//!   base64 VT replay followed by live `{"event":"output"}` pty bytes.
//!   Browsers receive `{"event":"browser-state"}` with optional latest
//!   frame followed by live `{"event":"frame"}` PNG payloads.
//!
//! ## Durable notifications (issue #92)
//!
//! Desktop notifications scraped from a pane's OSC output are no longer
//! fire-and-forget: every one is also stored in a bounded per-pane ring
//! (see [`crate::notify`]) alongside the UNCHANGED `MuxEvent::OscNotification`
//! emission. `subscribe` takes an optional `client` id; when present, the
//! server replays that client's unread records (id greater than its
//! last-read mark) as `{"event":"notification","surface":..,"id":..,
//! "title":..,"body":..,"timestamp_ms":..}` lines. Replay is written on
//! the SAME line stream and BEFORE the live forwarder starts, so a client
//! sees every replayed record (oldest first) strictly before any live
//! event — a live notification can never overtake a replayed older one.
//! `notify-ack` (optionally scoped by `surface`, and either
//! `notification_id` or the default "ack-all") advances the client's
//! read high-water mark, so a second attach with the same client id
//! replays nothing. All new request fields are serde-defaulted: an old
//! client sending a bare `subscribe` gets no replay and the pre-#92
//! behaviour, and an old daemon ignores the extra `client` field.
//!
//! ```text
//! {"id":1,"cmd":"identify"}
//! {"id":1,"ok":true,"data":{"app":"mtyx","session":"main",...}}
//! ```
//!
//! ## `rename-session` (issue #63)
//!
//! `mtyx rename-session --old X --new Y` connects to the `X` socket and
//! sends `{"cmd":"rename-session","new_name":"Y"}`. The daemon renames
//! THIS session in place: `rename(2)` the `.sock` and `.pid` to the new
//! names, flip `Mux.session`, reparent the snapshot file, and keep serving.
//! The listener **never rebinds**: on a bound `AF_UNIX` `SOCK_STREAM`
//! socket, `rename(2)` reparents the dirent while the kernel keeps the
//! listener bound to the inode (pinned by `unix_socket_survives_rename`),
//! so the daemon stays reachable only at the new path.
//!
//! Ordering: pid file moves first; the socket rename is the commit point
//! (only it changes reachability), so a pid-rename failure bails before
//! anything is committed. Partial failure is self-healing. A LIVE target
//! is refused (`session "Y" already exists`); a STALE target is cleared.
//!
//! **Lifetime guarantee (AC4):** existing panes keep the `MTYX_MUX_SOCKET`
//! they inherited at spawn (the old path) for their lifetime — this is
//! intentional, not a bug. Panes spawned AFTER the rename inherit the new
//! path (`Mux::refresh_socket_env` rewrites the env on every spawn from
//! `socket_path()`, the single source of truth). The startup-path socket
//! watchdog still points at the original path; a SIGKILL after rename is
//! handled by the next `serve()` stale-clear / `kill-stale` (an L3
//! follow-up can respawn the watchdog for the new path).
//!
//! ## Confirmed (receipted) input — `send --confirm` (issue #88)
//!
//! Protocol 7 adds an `input-ack` capability (negotiated via the
//! `capabilities` record in the `identify` response) and a confirmed mode
//! for `send`: `"confirm": true` (plus optional `"timeout_ms"`, default
//! [`DEFAULT_INPUT_ACK_TIMEOUT_MS`], capped at [`MAX_INPUT_ACK_TIMEOUT_MS`])
//! returns success only after the daemon OBSERVES the input consumed —
//! the practical receipt is: bytes written to the PTY AND the surface
//! echoed/advanced (the reader thread applied output: see
//! `PtySurface::output_epoch`), or the child exited, within the timeout.
//! This is a documented heuristic, NOT a byte-exact consumption proof; see
//! `Surface::write_bytes_confirmed`.
//!
//! Ordering: confirmed sends serialize per-surface on a FIFO ticket, so
//! concurrent confirmed sends to one surface resolve in submission order
//! (`PtySurface::ack_gate`). Unconfirmed send (the wire default; the
//! pre-#88 behavior) bypasses the gate and is unchanged.
//!
//! Capability gate: a client that wants confirmed send must check
//! `identify` first ([`require_input_ack_capability`]); against a daemon
//! lacking the capability it gets a structured
//! `legacy_host_receipt_rejected` error, never a silent downgrade. The
//! CLI's `send` does this automatically (`--confirm` is its DEFAULT;
//! `--no-confirm` preserves fire-and-forget).
//!
//! Error codes (extra `"code"` field on error responses; the `error`
//! string keeps a `"code: message"` prefix for string-matching callers):
//!
//! - `oversized_input` — confirmed send payload exceeds
//!   [`MAX_CONFIRMED_SEND_BYTES`] (1 MiB). Rejected up front rather than
//!   applying receipt backpressure to an unbounded write.
//! - `input_ack_timeout` — no receipt within the timeout (or the send
//!   never reached its FIFO turn). Bytes were written unless the message
//!   says otherwise; delivery is unproven, not failed.
//! - `legacy_host_receipt_rejected` — emitted by the CLIENT-side gate
//!   when the daemon lacks `input-ack`; documented here as part of the
//!   capability contract (this server never emits it).
//!
//! ## Control verbs (issue #213)
//!
//! Four additive verbs ported from upstream's control-verb batch:
//!
//! - `ping` — cheap liveness probe (`{ok, version, protocol}`), no
//!   session metadata.
//! - `reload-config` — asks attached TUI frontends to re-read the mux
//!   config (`MTYX_MUX_CONFIG`, then the platform config path) and
//!   redraw; panes and agents are untouched. Replies
//!   `{reloaded, path}`.
//! - `set-window-title` / `clear-window-title` — ask attached TUI
//!   frontends to write OSC 0/2 to their controlling stdout.
//!
//! `reload-config` emits [`MuxEvent::ConfigReloadRequested`]; the title
//! verbs emit [`MuxEvent::WindowTitleRequested`]; PTY viewport moves
//! emit [`MuxEvent::ScrollChanged`] on `subscribe` streams. All three
//! events are additive (introduced in protocol 8 without a bump; current
//! `PROTOCOL_VERSION` is 9); peers discover
//! the verbs through the `identify` capability keys `reload-config`,
//! `window-title` and `scroll-changed`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::model::{IconName, Screen, State};
use crate::platform::{self, transport};
use crate::screen_baseline::ScreenBaseline;
use crate::{
    assign_short_ids, AttachFrame, DefaultColors, Mux, MuxEvent, Node, PaneId, Rgb, ScreenId,
    SplitDir, SurfaceId, SurfaceKind, WorkspaceId,
};

/// Control-socket protocol version. 8 adds the `heuristic` agent-state
/// source (issue #140's zero-config screen heuristics) to
/// `agent-state-changed`, `report-agent`, and the pane snapshot; the
/// remote client's event parser REQUIRES a parseable `source` and
/// silently drops the whole `agent-state-changed` event otherwise, so a
/// bump makes mismatched peers fail loudly at attach instead of losing
/// state updates. 7 added the `input-ack` capability (confirmed/receipted
/// `send`, issue #88); 8 covered the pre-pure-Rust VT engine; 9 cuts over
/// `attach-surface` / `vt-state` replay streams to the pure-Rust `mux-vt`
/// engine (issue #242). The `osc7501` agent-state
/// source (issue #176) deliberately adds NO bump: it extends the
/// `source` vocabulary and advertises the additive `osc7501` capability
/// key instead (peers discover it via the `identify` capabilities
/// record; pre-#176 remote binaries silently drop `agent-state-changed`
/// events whose `source` they cannot parse).
pub const PROTOCOL_VERSION: u32 = 9;

/// Issue #88: hard cap on a CONFIRMED send payload (bytes of `text` plus
/// decoded `bytes`, before the optional CR / shell-sanitisation prefix).
/// Oversized confirmed input is rejected with a structured
/// `oversized_input` error instead of applying receipt backpressure to an
/// unbounded write. Unconfirmed sends are NOT capped (pre-#88 behavior is
/// unchanged).
pub const MAX_CONFIRMED_SEND_BYTES: usize = 1024 * 1024;

/// Issue #88: default `send --confirm` receipt timeout.
pub const DEFAULT_INPUT_ACK_TIMEOUT_MS: u64 = 5_000;

/// Issue #88: server-side cap on the confirmed-send receipt timeout, so a
/// leaked waiter can't park on its connection thread forever (mirrors
/// [`MAX_AGENT_WAIT_MS`]).
pub const MAX_INPUT_ACK_TIMEOUT_MS: u64 = 60_000;

/// Issue #88: the input-ACK capability key in the `identify` response's
/// `capabilities` object. A daemon reporting it implements confirmed
/// (receipted) input for `send` (see the module docs).
pub const CAP_INPUT_ACK: &str = "input-ack";

/// Issue #176: the OSC 7501 capability key in the `identify` response's
/// `capabilities` object. A daemon reporting it scrapes OSC 7501
/// in-band agent status (`ESC ] 7501 ; state=<state>:app=<name>`) from
/// pane pty output and publishes it as the highest-authority
/// `AgentStateSource` tier (wire value `osc7501`).
pub const CAP_OSC_7501: &str = "osc7501";

/// Issue #213: the reload-config capability key in the `identify`
/// response's `capabilities` object. A daemon reporting it implements the
/// additive `reload-config` verb (ask attached TUIs to re-read config).
pub const CAP_RELOAD_CONFIG: &str = "reload-config";

/// Issue #213: the window-title capability key in the `identify`
/// response's `capabilities` object. A daemon reporting it implements the
/// additive `set-window-title`/`clear-window-title` verbs.
pub const CAP_WINDOW_TITLE: &str = "window-title";

/// Issue #213: the scroll-changed capability key in the `identify`
/// response's `capabilities` object. A daemon reporting it emits
/// `scroll-changed` on `subscribe` streams.
pub const CAP_SCROLL_CHANGED: &str = "scroll-changed";

/// Issue #214: the respawn capability key in the `identify` response's
/// `capabilities` object. A daemon reporting it implements the additive
/// `respawn` verb (re-run a dead pane's recorded command in place).
pub const CAP_RESPAWN: &str = "respawn";

/// Additive capability key in the `identify` response's `capabilities`
/// object advertising the `list-notifications` RPC.
pub const CAP_LIST_NOTIFICATIONS: &str = "list-notifications";

/// Additive capability key in the `identify` response's `capabilities`
/// object advertising server-side `events`/`surfaces` filtering on
/// `subscribe`.
pub const CAP_FILTERED_SUBSCRIBE: &str = "filtered-subscribe";

/// True when an `identify` response's `data` advertises the input-ACK
/// capability (issue #88).
pub fn identify_has_input_ack(identify: &Value) -> bool {
    identify.get("capabilities").and_then(|c| c.get(CAP_INPUT_ACK)).and_then(Value::as_bool)
        == Some(true)
}

/// Issue #88 CLIENT-side capability gate: refuse a confirmed send against
/// a daemon that lacks input-ACK (no `capabilities` record, e.g. protocol
/// <= 6) instead of silently downgrading to fire-and-forget. The bundled
/// CLI calls this on an `identify` pre-flight before every confirmed
/// `send`; the error carries the structured code
/// `legacy_host_receipt_rejected`.
pub fn require_input_ack_capability(identify: &Value) -> Result<(), ServerError> {
    if identify_has_input_ack(identify) {
        return Ok(());
    }
    let protocol = identify.get("protocol").and_then(Value::as_u64).unwrap_or(0);
    Err(ServerError::new(
        "legacy_host_receipt_rejected",
        format!(
            "daemon (protocol {protocol}) does not advertise the input-ACK capability,              so a confirmed-send receipt cannot be negotiated; pass --no-confirm for              fire-and-forget delivery"
        ),
    ))
}

/// Issue #88: structured socket error — a stable machine-readable `code`
/// plus a human message. Serialized as an extra `"code"` field on the
/// error response line (old clients ignore it), and the `error` string
/// keeps a `"<code>: <message>"` prefix so string-matching callers see
/// the code too.
#[derive(Debug, Clone)]
pub struct ServerError {
    /// Stable machine-readable error kind (see the module docs for the
    /// issue-#88 codes).
    pub code: &'static str,
    pub message: String,
}

impl ServerError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        ServerError { code, message: message.into() }
    }
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ServerError {}

/// Default socket path for a session.
pub fn default_socket_path(session: &str) -> PathBuf {
    platform::runtime_dir().join(format!("{session}.sock"))
}

/// PID file path corresponding to a socket path.
pub fn pid_path(socket_path: &Path) -> PathBuf {
    socket_path.with_extension("pid")
}

/// Check if a process ID is currently alive.
pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let res = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if res == 0 {
            true
        } else {
            std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
    }
    #[cfg(windows)]
    {
        // OpenProcess + GetExitCodeProcess probe (access-denied counts
        // as alive, the EPERM convention); see win.rs.
        crate::win::is_process_alive(pid)
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        true
    }
}

/// Check if a process ID is alive AND is a mtyx process.
///
/// Windows: matches the process image name (mtyx/cmux) via a
/// Toolhelp32 snapshot. Weaker than the unix cmdline check (an
/// unrelated process named `mtyx.exe` also matches), but Windows pid
/// reuse is aggressive enough that the check still catches the common
/// stale-pidfile case; documented degradation.
pub fn is_mtyx_process(pid: u32) -> bool {
    if !is_process_alive(pid) {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let cmdline_path = format!("/proc/{pid}/cmdline");
        if let Ok(cmdline) = std::fs::read_to_string(&cmdline_path) {
            cmdline.contains("mtyx") || cmdline.contains("cmux")
        } else {
            false
        }
    }
    #[cfg(windows)]
    {
        match crate::win::process_image_name(pid) {
            Some(image) => image.contains("mtyx") || image.contains("cmux"),
            None => false,
        }
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        true
    }
}

/// Backwards compatibility alias for [`is_mtyx_process`].
#[inline]
pub fn is_cmux_process(pid: u32) -> bool {
    is_mtyx_process(pid)
}

/// Check if a session socket path is live (connectable AND process is alive if pidfile present).
///
/// Staleness requires **both** signals to fail (issue #137): the socket
/// must refuse a connection *and* the pidfile must name a dead/non-mtyx
/// process. A connectable socket is therefore an unconditional veto against
/// removal (issue #138 AC2, PID-reuse shape): a stale or reused pidfile
/// must never cause a demonstrably-serving listener to be unlinked.
pub fn is_session_socket_live(socket_path: &Path) -> bool {
    if !socket_path.exists() {
        return false;
    }
    // Signal 1: accepts a connection -> live, regardless of the pidfile.
    if transport::connect(socket_path).is_ok() {
        return true;
    }
    // Signal 2: connect refused, so consult the pidfile. A live mtyx pid
    // vetoes removal (concurrently-starting daemon, or PID reuse landing
    // on us); a dead/non-mtyx or missing pid agrees with the refusal.
    if let Ok(content) = std::fs::read_to_string(pid_path(socket_path)) {
        if let Ok(pid) = content.trim().parse::<u32>() {
            return is_mtyx_process(pid);
        }
    }
    false
}

/// Client-side socket resolution for a session (rename compat).
///
/// Probes the canonical `mtyx-<uid>/<session>.sock` first; if it is not
/// live, probes a LIVE cmux-era `cmux-<uid>/<session>.sock` (probe
/// only — nothing is ever created) so a client keeps talking to a
/// pre-rename server until it is restarted under the new name. When
/// neither is live the canonical path is returned, so the connect
/// error names where a new server is expected. The server bind path
/// (`serve`) deliberately keeps [`default_socket_path`] — new sockets
/// are only ever created under the canonical dir.
pub fn client_socket_path(session: &str) -> PathBuf {
    let canonical = default_socket_path(session);
    let canonical_live = is_session_socket_live(&canonical);
    if canonical_live {
        return canonical;
    }
    let legacy = platform::legacy_runtime_dir().join(format!("{session}.sock"));
    let legacy_live = is_session_socket_live(&legacy);
    platform::pick_runtime_socket(canonical, legacy, canonical_live, legacy_live)
}

/// Reject session names that are unsafe as filesystem path components.
/// The name becomes `<name>.sock` / `<name>.pid` /
/// `$XDG_STATE_HOME/mattyx/sessions/<name>.json`, so a `/` or `\0` is a
/// path-traversal / NUL-injection vector (AGENTS.md review checklist).
/// Called from BOTH the CLI (`run_rename_session`, client-side defence)
/// and the server (`RenameSession` handler, the security authority).
pub fn validate_session_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() {
        anyhow::bail!("session name cannot be empty");
    }
    if name.contains('/') || name.contains('\\') {
        anyhow::bail!("session name cannot contain a path separator");
    }
    if name.contains('\0') {
        anyhow::bail!("session name cannot contain NUL");
    }
    if name.chars().any(|c| c.is_control()) {
        anyhow::bail!("session name cannot contain control characters");
    }
    if name != name.trim() {
        anyhow::bail!("session name cannot have leading/trailing whitespace");
    }
    if matches!(name, "." | "..") {
        anyhow::bail!("session name cannot be \".\" or \"..\"");
    }
    if name.len() > 255 {
        anyhow::bail!("session name too long (max 255)");
    }
    Ok(())
}

#[derive(Deserialize)]
struct Request {
    id: Option<Value>,
    #[serde(flatten)]
    cmd: Command,
}

#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
enum Command {
    Identify,
    /// Issue #213: cheap daemon liveness probe.
    Ping,
    /// Issue #213: ask attached TUI frontends to re-read the mux config.
    ReloadConfig,
    /// Issue #213: ask attached TUI frontends to set their window title.
    SetWindowTitle {
        title: String,
    },
    /// Issue #213: ask attached TUI frontends to clear their window title.
    ClearWindowTitle,
    ListWorkspaces,
    Send {
        surface: SurfaceId,
        #[serde(default)]
        text: Option<String>,
        /// Base64-encoded raw bytes, written verbatim to the pty.
        #[serde(default)]
        bytes: Option<String>,
        /// If true, append a literal CR (0x0D) to the written bytes — used to
        /// submit a fish REPL buffer when dispatching into a mtyx pane from
        /// a non-interactive context (e.g. another agent via `mtyx send`).
        /// Without this, fish's multi-line mode holds the text in its input
        /// buffer and waits for a real CR keystroke that mtyx's regular
        /// `send` does not deliver. Added 2026-07-09 to support the
        /// pifactory-fleet interactive-pi worker dispatch pattern
        /// (`scripts/cmux-panel-lib.sh`'s `cmux_dispatch_worker_pane_interactive`).
        #[serde(default)]
        send_cr: Option<bool>,
        /// Shell-aware input sanitisation (issue #35): one of `auto`,
        /// `fish`, `bash`, `zsh`, `sh`, `nu`, or `raw`. `raw` (default,
        /// when absent) writes bytes verbatim, preserving pre-#35
        /// behaviour. A known shell gets a leading `\n` prefixed to `text`
        /// when it starts with a shell metacharacter or contains an
        /// unclosed quote, so `$ pwd\n` is typed literally into a fish
        /// pane instead of being interpreted by the shell's line editor.
        /// `auto` resolves the pane's shell from `/proc/<child-pid>/cmdline`
        /// on Linux and falls back to `raw` on lookup failure or non-Linux.
        #[serde(default)]
        shell: Option<String>,
        /// Issue #88: request a RECEIPT — the reply is sent only after the
        /// daemon observes the input consumed (surface echo/advance or
        /// child exit within `timeout_ms`). Requires the `input-ack`
        /// capability (protocol 7+); absent/false keeps the pre-#88
        /// fire-and-forget write (the wire default, so old requests and
        /// old daemons behave exactly as before).
        #[serde(default)]
        confirm: Option<bool>,
        /// Issue #88: receipt timeout in milliseconds for
        /// `confirm: true`. Defaults to [`DEFAULT_INPUT_ACK_TIMEOUT_MS`],
        /// capped at [`MAX_INPUT_ACK_TIMEOUT_MS`] server-side. `0` is
        /// rejected (a confirmed send must wait at least 1 ms).
        #[serde(default)]
        timeout_ms: Option<u64>,
        /// Issue #93: bypass the blocked-send gate. Absent/false means a
        /// surface whose effective agent state is `Blocked` refuses the
        /// send with the structured `agent_blocked` error and NO bytes
        /// are written; `true` restores the pre-#93 raw behaviour.
        #[serde(default)]
        force: Option<bool>,
        /// Issue #93: observed-transition success. When set, the reply is
        /// sent only after the target agent is observed to transition
        /// (a strictly-newer `state_seq`) into `working`/`blocked` at/after
        /// this call's start, or `wait_activity_ms` elapses. `None` keeps
        /// the fire-and-forget reply. A `send` that lands while the pane
        /// is already `working` but produces no new report still times out
        /// — the transition must be *observed*, not merely implied.
        #[serde(default)]
        wait_activity_ms: Option<u64>,
    },
    /// Direct, un-gated byte write to a PTY surface (operator/attach input and answer hatch).
    /// Bypasses the #93 blocked-send gate. If `surface` is omitted, targets the focused pane.
    ///
    /// PR #127 review: `origin` is audit attestation, NOT a permission
    /// check. When a write actually bypasses a `Blocked` surface,
    /// `origin = "operator-hatch"` causes the daemon to verify the peer
    /// credential uid against the daemon owner uid (the same check
    /// connection-level `peer_auth` performs) and log an attested audit
    /// line; any other — or absent — origin is still allowed, but logged
    /// as `bypass-origin-unattested`. Writes to non-blocked surfaces (such
    /// as normal interactive typing) are not bypassing the gate and do not
    /// emit a bypass audit line. The call is never refused here.
    #[serde(alias = "answer")]
    WriteBytes {
        #[serde(default)]
        surface: Option<SurfaceId>,
        bytes: String,
        /// Optional attestation of who is invoking the bypass.
        #[serde(default)]
        origin: Option<String>,
    },
    ReadScreen {
        surface: SurfaceId,
    },
    /// Blocks until a regular expression matches the plain-text screen of a PTY surface.
    WaitFor {
        surface: SurfaceId,
        pattern: String,
        timeout_ms: u64,
        /// Issue #212: `true` matches only output produced AFTER this call
        /// started. The daemon snapshots the full screen (scrollback
        /// included) before its first poll and matches the suffix that is
        /// new (see [`crate::screen_baseline`]), so a pattern left behind
        /// by a previous turn cannot false-fire. Absent/false keeps the
        /// pre-#212 full-screen scan (the wire default, so old requests
        /// and old daemons behave exactly as before).
        #[serde(default)]
        new_only: Option<bool>,
    },
    /// Direct process spawning into a tab or new workspace.
    Run {
        #[serde(default)]
        argv: Option<Vec<String>>,
        #[serde(default)]
        command: Option<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        pane: Option<PaneId>,
        #[serde(default)]
        new_workspace: Option<bool>,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
        /// Issue #211: extra env for the child, as a JSON object of string →
        /// string (additive, optional). Reaches only this child; never
        /// echoed in replies, events, or errors.
        #[serde(default)]
        env: Option<BTreeMap<String, String>>,
    },
    /// One-shot VT replay of the surface's current state (base64).
    VtState {
        surface: SurfaceId,
    },
    /// New tab in a pane (default: the active pane).
    NewTab {
        #[serde(default)]
        pane: Option<PaneId>,
        #[serde(default)]
        cwd: Option<String>,
        /// Expected content size in cells (spawn-at-size avoids shell
        /// redraw artifacts).
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
        /// Issue #76: explicit child argv (agent start) — absent means
        /// the default login shell. Recorded at spawn so `layout-export`
        /// can replay it.
        #[serde(default)]
        command: Option<Vec<String>>,
        /// Issue #76: extra env for the child, as a JSON object of
        /// string → string.
        #[serde(default)]
        env: Option<BTreeMap<String, String>>,
        /// Create a git worktree for this branch and spawn the tab
        /// inside it (issue #77 AC4). Takes precedence over `cwd` for
        /// the spawn directory; `cwd` (or the pane's working dir) still
        /// selects the repository to branch from.
        #[serde(default)]
        branch: Option<String>,
        /// Display label for the worktree record (issue #77 AC1).
        #[serde(default)]
        label: Option<String>,
    },
    NewBrowserTab {
        url: String,
        #[serde(default)]
        pane: Option<PaneId>,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
    },
    SetCellPixels {
        #[serde(alias = "width_px")]
        width_px: u16,
        #[serde(alias = "height_px")]
        height_px: u16,
    },
    BrowserMouse {
        surface: SurfaceId,
        kind: String,
        #[serde(alias = "x_px")]
        x_px: f64,
        #[serde(alias = "y_px")]
        y_px: f64,
        #[serde(default)]
        button: Option<String>,
        #[serde(default, alias = "click_count")]
        click_count: Option<u32>,
    },
    BrowserWheel {
        surface: SurfaceId,
        #[serde(alias = "x_px")]
        x_px: f64,
        #[serde(alias = "y_px")]
        y_px: f64,
        #[serde(alias = "delta_y_px")]
        delta_y_px: f64,
    },
    BrowserKey {
        surface: SurfaceId,
        kind: String,
        key: String,
        code: String,
        #[serde(alias = "windows_virtual_key_code")]
        windows_virtual_key_code: u32,
        modifiers: u32,
        #[serde(default)]
        text: Option<String>,
    },
    BrowserInsertText {
        surface: SurfaceId,
        text: String,
    },
    BrowserNavigate {
        surface: SurfaceId,
        url: String,
    },
    BrowserBack {
        surface: SurfaceId,
    },
    BrowserForward {
        surface: SurfaceId,
    },
    BrowserReload {
        surface: SurfaceId,
    },
    BrowserActivate {
        surface: SurfaceId,
    },
    NewWorkspace {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
    },
    /// New workspace whose tab is a `mtyxd-remote` session over SSH
    /// instead of a local shell (see `remote_pty.rs`). Building/caching
    /// the daemon binary for the remote's OS/arch is the caller's job
    /// (typically `mtyx ssh <host>`, not this socket API directly);
    /// `local_binary_path` must already point at one.
    NewRemoteWorkspace {
        host: String,
        slot: String,
        session_id: String,
        local_binary_path: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
    },
    /// Return the server's resolved presentation chrome (theme/tabs/
    /// sidebar/keys) so a thin-client `mtyx attach --apply-local-config`
    /// can layer its local `Overlay` on top of the server config rather
    /// than replacing it with the laptop's own config (issue #40,
    /// blocker 1). See `mux-tui`'s `Config::resolved_chrome_value`/
    /// `Config::from_server_chrome` for the round-trip shape.
    GetResolvedConfig,
    /// New screen in a workspace (default: the active one).
    NewScreen {
        #[serde(default)]
        workspace: Option<WorkspaceId>,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
    },
    Split {
        pane: PaneId,
        /// "right" or "down"
        dir: String,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
        /// Issue #76: explicit argv/env for the new pane's first tab.
        #[serde(default)]
        command: Option<Vec<String>>,
        #[serde(default)]
        env: Option<BTreeMap<String, String>>,
        /// Create a git worktree for this branch and spawn the new pane
        /// inside it (issue #77 AC4).
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        label: Option<String>,
    },
    SetRatio {
        pane: PaneId,
        /// "right" or "down"
        dir: String,
        ratio: f32,
    },
    MoveTab {
        surface: SurfaceId,
        pane: PaneId,
        index: usize,
    },
    MoveWorkspace {
        workspace: WorkspaceId,
        index: usize,
    },
    SetDefaultColors {
        #[serde(default)]
        fg: Option<String>,
        #[serde(default)]
        bg: Option<String>,
    },
    /// Close one tab.
    CloseSurface {
        surface: SurfaceId,
    },
    /// Close a pane and all its tabs.
    ClosePane {
        pane: PaneId,
    },
    /// Issue #214: re-run a dead pane's recorded command in place (fresh
    /// child in the same pane/tab slot). A live pane is refused without
    /// `force` (tmux `respawn-pane -k` semantics).
    Respawn {
        pane: PaneId,
        #[serde(default)]
        force: Option<bool>,
    },
    CloseScreen {
        screen: ScreenId,
    },
    CloseWorkspace {
        workspace: WorkspaceId,
        /// Issue #100: also close this workspace's worktree-child
        /// workspaces. Absent (older clients) or `false` closes only the
        /// target and reports the surviving children in the response.
        #[serde(default)]
        group: bool,
    },
    RenamePane {
        pane: PaneId,
        /// Empty clears the name (falls back to the tab title).
        name: String,
    },
    RenameSurface {
        surface: SurfaceId,
        /// Empty clears the name (falls back to the generated tab label).
        name: String,
    },
    RenameScreen {
        screen: ScreenId,
        /// Empty clears the name (falls back to the screen number).
        name: String,
    },
    RenameWorkspace {
        workspace: WorkspaceId,
        name: String,
    },
    /// `colour: Some(hex)` sets the workspace color; `colour: None` (an
    /// explicit `null` or the key absent) clears it.
    SetWorkspaceColor {
        workspace: WorkspaceId,
        #[serde(default)]
        colour: Option<String>,
    },
    /// Set the status icon on a workspace, defaulting to the active one.
    SetStatus {
        #[serde(default)]
        workspace: Option<WorkspaceId>,
        icon: String,
    },
    /// Positional CLI shorthand which creates a missing named workspace.
    WorkspaceColor {
        name: String,
        color: String,
    },
    /// Emits a transient `flash` event to subscribers. `surface` is
    /// advisory (not validated against the workspace) and just passed
    /// through.
    TriggerFlash {
        workspace: WorkspaceId,
        #[serde(default)]
        surface: Option<SurfaceId>,
    },
    ResizeSurface {
        surface: SurfaceId,
        cols: u16,
        rows: u16,
    },
    FocusPane {
        pane: PaneId,
    },
    ZoomPane {
        #[serde(default)]
        pane: Option<PaneId>,
    },
    /// Select a tab within a pane (default: the active pane).
    SelectTab {
        #[serde(default)]
        pane: Option<PaneId>,
        #[serde(default)]
        index: Option<usize>,
        #[serde(default)]
        delta: Option<isize>,
    },
    /// Select a screen within the active workspace.
    SelectScreen {
        #[serde(default)]
        index: Option<usize>,
        #[serde(default)]
        delta: Option<isize>,
    },
    SelectWorkspace {
        #[serde(default)]
        index: Option<usize>,
        #[serde(default)]
        delta: Option<isize>,
    },
    /// Stream mux events on this connection.
    ///
    /// Issue #92: the optional `client` id scopes durable-notification
    /// replay and per-client read state. When present, the server replays
    /// this client's unread notification records as `notification` events
    /// BEFORE any live events from the subscription, then streams live as
    /// before. Absent (old clients) means no replay and the empty-string
    /// client key — the pre-#92 behaviour.
    ///
    /// Optional `events` and `surfaces` restrict both replayed and live
    /// events server-side (additive, advertised via `filtered-subscribe`).
    Subscribe {
        #[serde(default)]
        client: Option<String>,
        #[serde(default)]
        events: Option<Vec<String>>,
        #[serde(default)]
        surfaces: Option<Vec<SurfaceId>>,
    },
    /// Issue #92: mark durable notifications read for a client.
    ///
    /// `surface` restricts the ack to one pane; absent applies to every
    /// pane with stored notifications. `notification_id`, when present,
    /// advances the client's read high-water mark to that id (never
    /// rewinding it); absent acks up to each pane's latest stored id
    /// ("ack all"). `client` identifies the reader (the CLI persists one
    /// per attach session) and defaults to the empty-string key when
    /// absent, matching `subscribe`.
    NotifyAck {
        #[serde(default)]
        surface: Option<SurfaceId>,
        #[serde(default)]
        notification_id: Option<u64>,
        #[serde(default)]
        client: Option<String>,
    },
    /// List stored durable notifications with per-client unread status.
    ListNotifications {
        #[serde(default)]
        client: Option<String>,
        #[serde(default)]
        surface: Option<SurfaceId>,
        #[serde(default)]
        unread_only: bool,
    },
    /// Stream a surface: vt-state event followed by live output events.
    AttachSurface {
        surface: SurfaceId,
    },
    /// Scroll a surface's viewport by a row delta (negative is up).
    ScrollSurface {
        surface: SurfaceId,
        delta: isize,
    },
    /// Reports agent state for a surface. Hook-sourced reports have
    /// authority over socket-sourced ones (see `spec/commands.md`).
    /// `source` defaults to `"socket"` when absent (issue #75: in-pane
    /// self-reports omit it; hooks pass `"hook"` explicitly and keep
    /// their override authority). `agent` names the pane for the
    /// name-addressed verbs; `message` is free-text context (issue #75).
    ReportAgent {
        surface: SurfaceId,
        state: String,
        #[serde(default)]
        source: Option<String>,
        #[serde(default)]
        session: Option<String>,
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        message: Option<String>,
    },
    /// Known agent-status records, optionally filtered.
    ListAgents {
        #[serde(default)]
        surface: Option<SurfaceId>,
        #[serde(default)]
        state: Option<String>,
    },
    /// D1 (`mtyx agent start`): register a unique agent NAME on a
    /// freshly spawned surface, at HOOK authority. The report ladder is
    /// Heuristic < Detected < Socket < Hook < Osc7501 (see
    /// [`crate::AgentStateSource`]); a
    /// socket-source registration would lose the race against a
    /// fast-starting agent whose first hook report lands first (that
    /// report is then current and rejects the socket report, so the
    /// name is never stored). Registering at Hook authority closes the
    /// window, and later hook reports — which never carry `agent` —
    /// keep the established name (see `Surface::set_agent_report`'s
    /// name-preservation rule), so the registration survives the
    /// pane's whole lifetime. Any existing report's state/session/
    /// message are preserved (a hook that fired between spawn and
    /// registration is not clobbered); a fresh pane starts at
    /// `unknown`. Duplicate names on OTHER surfaces are rejected with
    /// the stable `agent_name_taken` code; empty or all-digit names
    /// (ambiguous with surface ids in `resolve_agent_target`) with
    /// `agent_name_invalid`.
    AgentRegister {
        surface: SurfaceId,
        agent: String,
    },
    /// Ambient agent detection on one surface (issue #78 AC1): walk the
    /// pane PTY's process tree + scrape the visible screen against the
    /// pattern registry, cache the result, and return it with a
    /// confidence and the evidence line that triggered the match.
    DetectAgent {
        surface: SurfaceId,
    },
    /// Ambient detection on every live surface in one call (issue #78
    /// AC2): `{"agents": {"<surface>": "<agent>"}}` for fleet
    /// dashboards. Keys are surface ids — the mtyx pane-content ids
    /// (this repo's model is Workspace → Screen → Pane → Surface).
    DetectAgents,
    /// Add a user pattern to the live registry (issue #78 AC4). Patterns
    /// are substring/glob (`*` wildcard), not regex. `kind` defaults to
    /// `screen`; `confidence` defaults to `medium`.
    AgentPatternAdd {
        name: String,
        pattern: String,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        confidence: Option<String>,
        #[serde(default)]
        case_insensitive: Option<bool>,
    },
    /// List the effective pattern registry (bundled + user adds).
    AgentPatternList,
    /// Remove every user-added pattern named `name`.
    AgentPatternRemove {
        name: String,
    },
    /// Create a git worktree for `branch` and `cd` the pane's active
    /// tab into it (issue #77 AC1). On failure the error propagates as
    /// `ok:false` and the pane is untouched (AC7).
    PaneWorktreeCreate {
        pane: PaneId,
        branch: String,
        #[serde(default)]
        label: Option<String>,
    },
    /// Every worktree attached to a pane over its lifetime (issue #77
    /// AC2), in creation order.
    PaneWorktreeList {
        pane: PaneId,
    },
    /// Tear down one of a pane's worktrees: `git worktree remove` +
    /// `prune`, then drop the record (issue #77 AC3).
    PaneWorktreeRemove {
        pane: PaneId,
        branch: String,
    },
    /// Issue #75 AC3: read a pane by agent name or surface id. `source`
    /// is one of "visible" (default: viewport rows only), "recent" (a
    /// bottom-anchored window including scrollback), or
    /// "recent-unwrapped" (the recent window with soft line-wraps
    /// re-joined). `lines` tails the last N lines (default 40).
    ///
    /// D2.2: the read is gated on the effective agent state — a pane
    /// whose effective state is `Working` (an agent mid-turn) is
    /// refused with the structured `agent_not_idle` error so callers
    /// don't snapshot a half-rendered turn; `force: Some(true)` reads
    /// anyway. `Blocked` is deliberately NOT gated: a pane parked at an
    /// approval dialog is stable and legitimately readable.
    ///
    /// Alternate-screen boundary: when the target app uses the VT
    /// alternate screen (full-screen agent UIs), `recent`/
    /// `recent-unwrapped` return the same visible viewport as `visible`
    /// — `mux-vt` / `alacritty_terminal` allocates the alternate screen
    /// with zero scrollback history (`history_size == 0`) and only
    /// exposes the active screen's history; mux deliberately stops at
    /// that boundary.
    AgentRead {
        target: String,
        #[serde(default)]
        source: Option<String>,
        #[serde(default)]
        lines: Option<usize>,
        #[serde(default)]
        force: Option<bool>,
    },
    /// Issue #75 AC4: type literal text into a pane addressed by agent
    /// name or surface id, WITHOUT a trailing CR — the caller submits
    /// separately (e.g. `send --text "" --send-cr`). Shell sanitisation
    /// mirrors `send` (`raw` default).
    AgentSend {
        target: String,
        text: String,
        #[serde(default)]
        shell: Option<String>,
    },
    /// D1 (`mtyx agent prompt`): type text + a literal CR into the pane
    /// addressed by agent name or surface id, carrying the SAME
    /// blocked-send gate as `send` (`agent_blocked` unless
    /// `force: true`) — deliberately NOT `agent-send`, which is the
    /// un-gated raw hatch. Text is written verbatim (the target is an
    /// agent REPL, not a shell line editor) and submitted with CR.
    AgentPrompt {
        target: String,
        text: String,
        #[serde(default)]
        force: Option<bool>,
    },
    /// Issue #75 AC5: block until the target agent's reported state
    /// reaches `state`, or `timeout_ms` elapses (exit-1 timeout error).
    /// `timeout_ms: 0` is a single immediate check. Capped server-side
    /// at [`MAX_AGENT_WAIT_MS`] so a leaked waiter can't park on its
    /// connection thread forever.
    ///
    /// Issue #93 adds `require_transition`: when true, a cached state
    /// matching `state` whose `state_seq` predates the call does NOT
    /// satisfy the wait — only an observed transition at/after the call
    /// does. Absent/false keeps the pre-#93 immediate-match behaviour.
    WaitAgentStatus {
        target: String,
        state: String,
        timeout_ms: u64,
        #[serde(default)]
        require_transition: Option<bool>,
    },
    /// Issue #85: block until a surface is *ready* — its screen shows a
    /// recognised prompt (or an agent) AND its PTY has a running
    /// process-tree child — or `timeout_ms` elapses. Read-only
    /// observation: it never writes to the pane or mutates mux state.
    ///
    /// The reply is always `ok:true` with a structured payload (see
    /// [`wait_ready_json`]); a timeout is `{"ready": false, ...}`, NOT
    /// an error, so a headless orchestrator can read the JSON and
    /// decide. The CLI maps `ready:false` to a nonzero exit (AC2).
    /// `timeout_ms` defaults to [`DEFAULT_WAIT_READY_MS`] when absent
    /// (backward compat: a pre-#85 daemon hits serde's unknown-variant
    /// path) and is capped at [`MAX_AGENT_WAIT_MS`] so a leaked waiter
    /// cannot park on its connection thread forever.
    WaitReady {
        surface: SurfaceId,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    /// Rename THIS daemon's session (issue #63): atomically move its
    /// `.sock`/`.pid` to the new name, update the logical session name,
    /// and best-effort reparent the persisted snapshot file. The listener
    /// keeps accepting at the NEW path — `rename(2)` on a bound `AF_UNIX`
    /// socket reparents the dirent while the kernel keeps the listener
    /// bound to the inode (pinned by the `unix_socket_survives_rename`
    /// unit test), so the daemon never rebinds. Carries only `new_name`:
    /// the daemon is authoritative about its own identity. Issued by
    /// `mtyx rename-session --old X --new Y` after the CLI has connected
    /// to the old socket. Backward compatible (no protocol-version bump):
    /// old servers hit serde's unknown-variant path; the attach client
    /// never emits it. Response:
    /// `{"session":"bar","socket_path":"...","pid":<daemon-pid>}`.
    RenameSession {
        new_name: String,
    },
    /// Issue #76: export one workspace's tab/pane/agent-argv topology as
    /// a versioned `LayoutDocument` (the response `data` IS the document).
    /// `workspace` resolves name-first, then numeric workspace id; an
    /// omitted field means the active workspace.
    LayoutExport {
        #[serde(default)]
        workspace: Option<String>,
    },
    /// Issue #76: export every workspace in the session, as
    /// `{"files":[{"filename":"<sanitized>.json","document":{...}}]}`
    /// for the CLI's `--output-dir` fan-out.
    LayoutExportAll,
    /// Issue #76: replay a layout document under `workspace` (created if
    /// missing, AC2). The document is structurally parsed by serde (parse
    /// errors propagate as `bad request`); `validate()` then hard-fails
    /// any schema/geometry drift (AC7) before a single pane is spawned.
    LayoutApply {
        workspace: String,
        document: crate::layout_doc::LayoutDocument,
    },
}

#[derive(Serialize)]
struct Response {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// Issue #88: stable machine-readable error code, present only when
    /// the handler failed with a [`ServerError`] (e.g. `oversized_input`,
    /// `input_ack_timeout`). Old clients ignore the extra field.
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    zoomed: Option<Value>,
}

/// Line-oriented shared writer: responses and event streams interleave
/// whole lines.
#[derive(Clone)]
struct LineWriter(Arc<Mutex<Box<dyn transport::Stream>>>);

impl LineWriter {
    fn send(&self, value: &Value) -> std::io::Result<()> {
        let mut bytes = serde_json::to_vec(value)?;
        bytes.push(b'\n');
        let mut stream = self.0.lock().unwrap();
        stream.write_all(&bytes)
    }
}

/// Issue #86: `std::fs::create_dir_all` that reports whether it actually
/// created the leaf directory (vs. finding it already present). Needed so
/// the bind path can distinguish "a dir we just made" (safe to chmod
/// 0700) from "someone else's pre-existing dir" (e.g. `/tmp`).
///
/// Issue #199: deliberately NOT symlink-aware, and safe by delegation
/// rather than by luck. `is_dir()` follows a link, so a leaf that is a
/// symlink to an existing directory reads as "already present" and this
/// returns `Ok(false)` — correct: nothing was created, so the `created`
/// flag never justifies a chmod on it. Every symlink decision is then
/// taken by the two lstat-based gates in [`serve`]:
/// [`check_default_runtime_dir`] resolves the *default* runtime dir on
/// purpose (#197: a user may redirect `mtyx-<uid>` through a link they
/// own) and refuses anything it cannot vouch for, while
/// [`dir_owned_by_us`] keeps the explicit-`--socket` branch from chmod'ing
/// through a link. Refusing a link here would fight the first gate and
/// re-break #197 (`serve_binds_default_runtime_dir_symlinked_to_owned_target`).
/// The remaining link shapes fail closed on their own: a dangling link or
/// a non-directory at the leaf makes `create_dir_all` answer `EEXIST`,
/// which `serve` propagates. Pinned by `create_dir_all_tracked_symlink_shapes`.
fn create_dir_all_tracked(dir: &Path) -> std::io::Result<bool> {
    if dir.is_dir() {
        return Ok(false);
    }
    std::fs::create_dir_all(dir)?;
    Ok(true)
}

/// Issue #86: does this process own `dir` (same uid as the daemon)?
/// Used to decide whether restricting the directory to 0700 is a
/// legitimate hardening step or an intrusion into someone else's tree.
/// Deliberately lstat-only: a symlink is never "ours" here, which is
/// what keeps an explicit `--socket` under a symlinked dir on the
/// warn-and-leave-permissions-alone path. The default runtime dir goes
/// through [`check_default_runtime_dir`] instead, which resolves the
/// link (issue #197).
/// Non-unix: always false (no uid concept; `restrict_permissions` is a
/// no-op there anyway).
#[cfg(unix)]
fn dir_owned_by_us(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::symlink_metadata(dir) else { return false };
    if meta.file_type().is_symlink() {
        return false;
    }
    meta.uid() == unsafe { libc::getuid() }
}

#[cfg(not(unix))]
fn dir_owned_by_us(_dir: &Path) -> bool {
    false
}

/// Issue #197: gate for the *default* runtime directory
/// (`$XDG_RUNTIME_DIR/mtyx-<uid>`), which a user may legitimately point
/// at a directory they own through a symlink (`mtyx-<uid>` redirected).
/// Refusing any symlink outright left those users with a daemon that
/// could not start at all.
///
/// Resolves `dir` and gates on the ownership of the *resolved* directory:
///
/// - `Ok(None)` — a plain directory owned by `uid`: bind, as before.
/// - `Ok(Some(resolved))` — `dir` is a symlink whose canonical target is
///   a directory owned by `uid`: bind, and the caller must name
///   `resolved` in a warning (a link is never followed silently) and put
///   the 0700 on that target — `restrict_permissions` refuses the link
///   itself.
/// - `Err` — the resolved directory is someone else's, or the link does
///   not resolve: refuse to bind, exactly as for a foreign plain dir.
///
/// `uid` is a parameter only so tests can pose as another user without
/// root; the bind path passes `libc::getuid()`.
#[cfg(unix)]
fn check_default_runtime_dir(dir: &Path, uid: u32) -> anyhow::Result<Option<PathBuf>> {
    use std::os::unix::fs::MetadataExt;
    let refuse_uninspectable = |e: std::io::Error| {
        anyhow::anyhow!(
            "runtime directory {} cannot be inspected ({}); refusing to bind",
            dir.display(),
            e
        )
    };
    let meta = std::fs::symlink_metadata(dir).map_err(refuse_uninspectable)?;
    // Only a symlink needs resolving: for a plain directory the lstat
    // above already describes the directory we would bind in.
    let resolved = if meta.file_type().is_symlink() {
        Some(std::fs::canonicalize(dir).map_err(|e| {
            anyhow::anyhow!(
                "runtime directory {} is a symlink that cannot be resolved ({}); refusing to bind",
                dir.display(),
                e
            )
        })?)
    } else {
        None
    };
    // `metadata` is right for both arms: `dir` is known not to be a
    // symlink, and a canonical path has none left in it.
    let target =
        std::fs::metadata(resolved.as_deref().unwrap_or(dir)).map_err(refuse_uninspectable)?;
    if target.is_dir() && target.uid() == uid {
        return Ok(resolved);
    }
    match resolved {
        Some(resolved) => anyhow::bail!(
            "runtime directory {} is a symlink to {}, which is not a directory owned by this user; \
             refusing to bind",
            dir.display(),
            resolved.display()
        ),
        None => anyhow::bail!(
            "runtime directory {} is not a directory owned by this user; refusing to bind",
            dir.display()
        ),
    }
}

/// Bind the socket and serve connections on background threads.
pub fn serve(mux: Arc<Mux>, path: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    let explicit = path.is_some();
    let path = path.unwrap_or_else(|| default_socket_path(&mux.session_name()));
    if let Some(dir) = path.parent() {
        // Issue #86 bind-path guard: only chmod a parent directory we own.
        // `create_dir_all` is tracked so "did we just create it" is known;
        // for an explicit `--socket /tmp/x.sock` the parent (/tmp) already
        // exists and is NOT ours, so chmod'ing it 0700 would be a
        // system-breaking side effect. In that case we best-effort the
        // restrict (ignore failure) and warn instead of hard-failing; the
        // socket itself is still chmod 0600 below and peer-authed above.
        let created = create_dir_all_tracked(dir)?;
        let default_runtime_dir = !explicit;
        // Issue #197: the default runtime dir may be a symlink to a
        // directory this user owns. The gate below resolves it and keys
        // on the RESOLVED directory's ownership; a link it followed comes
        // back as `Some(resolved)` so the warning names the target and
        // the 0700 lands there — never on the link. The explicit-socket
        // branch (`else` below) is untouched: it never resolves links.
        #[cfg(unix)]
        let followed_link = if default_runtime_dir {
            check_default_runtime_dir(dir, unsafe { libc::getuid() })?
        } else {
            None
        };
        #[cfg(not(unix))]
        let followed_link: Option<PathBuf> = None;
        if let Some(resolved) = followed_link {
            eprintln!(
                "mtyx: warning: runtime directory {} is a symlink to {} (owned by this user); \
                 binding in the target",
                dir.display(),
                resolved.display()
            );
            platform::restrict_directory(&resolved)?;
        } else if created || dir_owned_by_us(dir) {
            platform::restrict_directory(dir)?;
        } else {
            if default_runtime_dir {
                platform::restrict_directory(dir)?;
            } else {
                eprintln!(
                    "mtyx: warning: {dir} was not created by this process; leaving its \
                     permissions alone (socket keeps 0600)",
                    dir = dir.display()
                );
                let _ = platform::restrict_directory(dir);
            }
        }
    }
    let pid_p = pid_path(&path);
    // Refuse to clobber a live socket; remove a stale one (including dangling symlinks).
    if std::fs::symlink_metadata(&path).is_ok() || std::fs::symlink_metadata(&pid_p).is_ok() {
        if is_session_socket_live(&path) {
            anyhow::bail!(
                "session socket {} is already in use (another instance running?)",
                path.display()
            );
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&pid_p);
    }
    let listener = transport::listen(&path)?;
    // Record the bound socket path as the single source of truth the rename
    // handler mutates and that cleanup/spawn read (issue #63). Set before
    // the accept thread spawns so it is visible to any client connection.
    mux.set_socket_path(path.clone());
    platform::restrict_file(&path)?;

    let _ = std::fs::remove_file(&pid_p);
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut pid_file = opts.open(&pid_p)?;
        writeln!(pid_file, "{}", std::process::id())?;
    }
    platform::restrict_file(&pid_p)?;

    // Issue #89 shutdown-join audit: the accept thread and each per-conn
    // `mux-conn` thread are DETACHED, and this is deliberate rather than
    // an oversight. A clean join is not feasible without a redesign:
    //
    // - The listener is moved into the accept thread, so nothing outside
    //   it can unblock a blocking `accept()`; a shutdown flag alone does
    //   not wake the thread. Closing it needs either a self-connect to
    //   release the syscall or a switch to non-blocking accept with a
    //   poll timeout — a real behavioural change to connection latency.
    // - Per-conn threads live only for one connection and are never
    //   registered anywhere, so there is no handle list to join. Adding
    //   one means a shared registry + a join at shutdown, and a long-lived
    //   connection (a streaming `mux watch`) would block that join
    //   indefinitely unless each conn also grew a cancellation path.
    // - The process is already torn down by `Mux::shutdown`/process exit;
    //   the OS reclaims the threads. Detaching keeps `serve()` returning
    //   promptly, which the daemon start path depends on.
    //
    // Recording the audit outcome here so the next reader does not
    // "fix" it into a shutdown hang. See PORT-PLAN #89.
    std::thread::Builder::new().name("mux-server".into()).spawn(move || loop {
        let Ok(stream) = listener.accept() else { continue };
        let mux = mux.clone();
        let _ = std::thread::Builder::new()
            .name("mux-conn".into())
            .spawn(move || handle_connection(mux, stream));
    })?;
    Ok(path)
}

/// Issue #213: render `title` as the OSC 0 + OSC 2 sequence a frontend
/// writes to its controlling stdout to set the host terminal window
/// title (`clear-window-title` passes `""`). C0 controls and DEL are
/// replaced with spaces so a title can never terminate the OSC string
/// early (`ESC`, `BEL`) or inject other control sequences.
pub fn window_title_osc(title: &str) -> Vec<u8> {
    let title = sanitize_window_title(title);
    format!("\x1b]0;{title}\x07\x1b]2;{title}\x07").into_bytes()
}

fn sanitize_window_title(title: &str) -> String {
    title
        .chars()
        .map(|ch| match ch {
            '\u{00}'..='\u{1f}' | '\u{7f}' => ' ',
            _ => ch,
        })
        .collect()
}

/// Issue #86: the exact JSON denial written on a rejected control
/// connection, or `None` when the decision is not a rejection (accept no
/// response, unsupported falls through to the filesystem boundary).
///
/// Kept as one pure function so the wire shape is pinned by a test and the
/// handler cannot drift from it. `id` is explicitly `null` (unlike
/// [`Response`], which omits a `None` id) because the plan specifies
/// `{"id":null,"ok":false,"error":"peer uid <N> rejected"}` exactly.
pub fn peer_auth_denial_json(decision: &platform::PeerAuthDecision) -> Option<Value> {
    match decision {
        platform::PeerAuthDecision::RejectForeign { uid } => Some(json!({
            "id": Value::Null,
            "ok": false,
            "error": format!("peer uid {uid} rejected"),
        })),
        platform::PeerAuthDecision::RejectLookupError => Some(json!({
            "id": Value::Null,
            "ok": false,
            "error": "peer authentication failed".to_string(),
        })),
        platform::PeerAuthDecision::Accept | platform::PeerAuthDecision::Unsupported => None,
    }
}

fn handle_connection(mux: Arc<Mux>, stream: Box<dyn transport::Stream>) {
    let Ok(write_half) = stream.try_clone_box() else { return };
    let writer = LineWriter(Arc::new(Mutex::new(write_half)));

    // Issue #86: peer-authenticate BEFORE any Request is parsed. The
    // decision itself is pure (`platform::peer_auth_decision`); all we do
    // here is gather the inputs and execute its verdict.
    let peer = stream.peer_uid();
    let decision = platform::peer_auth_decision(
        peer.as_ref().map(|uid| *uid),
        platform::daemon_uid(),
        platform::transport_supports_peer_creds(),
    );
    let denial = peer_auth_denial_json(&decision);
    match decision {
        platform::PeerAuthDecision::Accept => {}
        platform::PeerAuthDecision::RejectForeign { uid } => {
            eprintln!("mtyx: rejected control connection from peer uid {uid}");
            if let Some(denial) = &denial {
                let _ = writer.send(denial);
            }
            return;
        }
        platform::PeerAuthDecision::RejectLookupError => {
            let detail = match &peer {
                Ok(_) => "no daemon uid available".to_string(),
                Err(e) => e.to_string(),
            };
            eprintln!(
                "mtyx: rejected control connection: peer-credential lookup failed ({detail})"
            );
            if let Some(denial) = &denial {
                let _ = writer.send(denial);
            }
            return;
        }
        platform::PeerAuthDecision::Unsupported => {
            // Documented interim: no peer-cred surface on this transport
            // (Windows named pipes / non-Linux unix). Fall back to the
            // filesystem-permissions boundary (runtime dir 0700, socket
            // 0600) and say so exactly once.
            static LOGGED: std::sync::Once = std::sync::Once::new();
            LOGGED.call_once(|| {
                eprintln!(
                    "mtyx: warning: peer-credential authentication is unavailable on this \
                     transport; relying on filesystem permissions (runtime dir 0700, socket 0600)"
                );
            });
        }
    }

    let reader = BufReader::new(stream);
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Request>(&line) {
            Ok(req) => {
                let id = req.id.clone();
                match handle_command(&mux, req.cmd, &writer, peer.as_ref().ok().copied()) {
                    Ok(data) => {
                        let zoomed = data.get("zoomed").cloned();
                        Response {
                            id,
                            ok: true,
                            data: Some(data),
                            error: None,
                            code: None,
                            zoomed,
                        }
                    }
                    // Issue #88: a structured ServerError also carries its
                    // code on the wire (see Response::code).
                    Err(e) => Response {
                        code: e.downcast_ref::<ServerError>().map(|se| se.code.to_string()),
                        id,
                        ok: false,
                        data: None,
                        error: Some(e.to_string()),
                        zoomed: None,
                    },
                }
            }
            Err(e) => {
                // Preserve the caller's request `id` when the outer JSON object
                // carried one (e.g. an unknown command or schema drift), so
                // multiplexing clients route the error immediately instead of
                // timing out waiting for a matching id.
                let id = serde_json::from_str::<Value>(&line)
                    .ok()
                    .and_then(|v| v.get("id").cloned());
                Response {
                    id,
                    ok: false,
                    data: None,
                    error: Some(format!("bad request: {e}")),
                    code: None,
                    zoomed: None,
                }
            }
        };
        let Ok(value) = serde_json::to_value(&response) else { break };
        if writer.send(&value).is_err() {
            break;
        }
    }
}

/// Issue #92: one durable notification as a subscribe-stream event. The
/// same `notification` event shape is used for replay and for any future
/// live durable push, so a client has one parse path.
fn notification_json(record: crate::notify::NotificationRecord) -> Value {
    json!({
        "event": "notification",
        "surface": record.surface,
        "id": record.id,
        "title": record.title,
        "body": record.body,
        "timestamp_ms": record.timestamp_ms,
    })
}

/// Optional server-side filter attached to a `subscribe` stream.
/// When `events` is `Some`, only events whose JSON `"event"` name is in the
/// set are delivered. When `surfaces` is `Some`, only events belonging to a
/// surface in the set are delivered. When both are `Some`, both must match.
struct SubscribeFilter {
    events: Option<HashSet<String>>,
    surfaces: Option<HashSet<SurfaceId>>,
}

impl SubscribeFilter {
    fn new(events: Option<Vec<String>>, surfaces: Option<Vec<SurfaceId>>) -> Self {
        Self {
            events: events.map(|list| list.into_iter().collect()),
            surfaces: surfaces.map(|list| list.into_iter().collect()),
        }
    }

    fn matches_parts(&self, event_name: &str, surface: Option<SurfaceId>) -> bool {
        if let Some(allowed_events) = &self.events {
            if !allowed_events.contains(event_name) {
                return false;
            }
        }
        if let Some(allowed_surfaces) = &self.surfaces {
            let Some(sid) = surface else {
                return false;
            };
            if !allowed_surfaces.contains(&sid) {
                return false;
            }
        }
        true
    }

    fn matches_json(&self, value: &Value) -> bool {
        if self.events.is_none() && self.surfaces.is_none() {
            return true;
        }
        let event_name = value.get("event").and_then(Value::as_str).unwrap_or("");
        let surface = value.get("surface").and_then(Value::as_u64);
        self.matches_parts(event_name, surface)
    }

    fn matches_mux_event(&self, event: &MuxEvent) -> bool {
        if self.events.is_none() && self.surfaces.is_none() {
            return true;
        }
        let (event_name, surface) = mux_event_filter_key(event);
        self.matches_parts(event_name, surface)
    }
}

fn mux_event_filter_key(event: &MuxEvent) -> (&'static str, Option<SurfaceId>) {
    match event {
        MuxEvent::SurfaceOutput(id) => ("surface-output", Some(*id)),
        MuxEvent::SurfaceResized { surface, .. } => ("surface-resized", Some(*surface)),
        MuxEvent::SurfaceExited(id) => ("surface-exited", Some(*id)),
        MuxEvent::TitleChanged(id) => ("title-changed", Some(*id)),
        MuxEvent::Bell(id) => ("bell", Some(*id)),
        MuxEvent::Flash { surface, .. } => ("flash", *surface),
        MuxEvent::Status(_) => ("status", None),
        MuxEvent::ConfigReloadRequested => ("config-reload-requested", None),
        MuxEvent::WindowTitleRequested(_) => ("window-title-requested", None),
        MuxEvent::ScrollChanged { surface, .. } => ("scroll-changed", Some(*surface)),
        MuxEvent::TreeChanged => ("tree-changed", None),
        MuxEvent::Empty => ("empty", None),
        MuxEvent::AgentStateChanged { surface, .. } => ("agent-state-changed", Some(*surface)),
        MuxEvent::OscNotification { surface, .. } => ("osc-notification", Some(*surface)),
        MuxEvent::ClipboardStore { surface, .. } => ("clipboard-store", Some(*surface)),
    }
}

fn mux_event_json(event: &MuxEvent) -> Value {
    match event {
        MuxEvent::SurfaceOutput(id) => {
            json!({"event": "surface-output", "surface": id})
        }
        MuxEvent::SurfaceResized { surface, cols, rows } => {
            json!({
                "event": "surface-resized",
                "surface": surface,
                "cols": cols,
                "rows": rows,
            })
        }
        MuxEvent::SurfaceExited(id) => {
            json!({"event": "surface-exited", "surface": id})
        }
        MuxEvent::TitleChanged(id) => {
            json!({"event": "title-changed", "surface": id})
        }
        MuxEvent::Bell(id) => json!({"event": "bell", "surface": id}),
        MuxEvent::Flash { workspace, surface } => json!({
            "event": "flash",
            "workspace": workspace,
            "surface": surface,
        }),
        MuxEvent::Status(message) => {
            json!({"event": "status", "message": message})
        }
        MuxEvent::ConfigReloadRequested => {
            json!({"event": "config-reload-requested"})
        }
        MuxEvent::WindowTitleRequested(title) => {
            json!({"event": "window-title-requested", "title": title})
        }
        MuxEvent::ScrollChanged { surface, offset, at_bottom } => json!({
            "event": "scroll-changed",
            "surface": surface,
            "offset": offset,
            "at_bottom": at_bottom,
        }),
        MuxEvent::TreeChanged => json!({"event": "tree-changed"}),
        MuxEvent::Empty => json!({"event": "empty"}),
        MuxEvent::AgentStateChanged { surface, previous, report } => json!({
            "event": "agent-state-changed",
            "surface": surface,
            "previous": previous.map(|s| s.as_str()),
            "state": report.state.as_str(),
            "source": report.source.as_str(),
            "session": report.session,
            "agent": report.agent,
            "message": report.message,
            "updated_at_ms": report.updated_at_ms,
            "state_seq": report.state_seq,
        }),
        MuxEvent::OscNotification { surface, title, body } => json!({
            "event": "osc-notification",
            "surface": surface,
            "title": title,
            "body": body,
        }),
        MuxEvent::ClipboardStore { surface, text } => json!({
            "event": "clipboard-store",
            "surface": surface,
            "text": text,
        }),
    }
}

fn node_json(node: &Node) -> Value {
    match node {
        Node::Leaf(id) => json!({ "type": "leaf", "pane": id }),
        Node::Split { dir, ratio, a, b } => json!({
            "type": "split",
            "dir": match dir { SplitDir::Right => "right", SplitDir::Down => "down" },
            "ratio": ratio,
            "a": node_json(a),
            "b": node_json(b),
        }),
    }
}

fn pane_json(state: &State, id: PaneId, short_ids: &HashMap<u64, String>) -> Value {
    let Some(pane) = state.panes.get(&id) else {
        return json!({ "id": id, "dead": true });
    };
    json!({
        "id": id,
        "short_id": short_ids.get(&id).cloned().unwrap_or_default(),
        "name": pane.name,
        "active_tab": pane.active_tab,
        "worktrees": pane.worktrees.iter().map(worktree_record_json).collect::<Vec<_>>(),
        "tabs": pane.tabs.iter().map(|sid| {
            let surface = state.surfaces.get(sid);
            json!({
                "surface": sid,
                "short_id": short_ids.get(sid).cloned().unwrap_or_default(),
                "kind": surface.map(|s| s.kind().as_str()).unwrap_or("pty"),
                "browser_source": surface.and_then(|s| s.browser_source().map(|source| source.as_str())),
                "browser_status": surface.and_then(|s| s.browser_status().map(|status| status.as_str())),
                "browser_error": surface.and_then(|s| s.browser_status().and_then(|status| status.error())),
                "browser_frames_stalled": surface.and_then(|s| s.browser_frames_stalled()),
                "name": surface.and_then(|s| s.name()),
                "title": surface.map(|s| s.title()).unwrap_or_default(),
                "cwd": surface.and_then(|s| s.cwd()),
                "agent_state": surface.and_then(|s| s.agent_report()).map(|r| r.state.as_str()),
                // Issue #140 AC6: the applied report's source tier
                // ("heuristic"/"detected"/"socket"/"hook"), nullable like
                // `agent_state` so consumers can render hook-grade and
                // heuristic-grade state distinctly.
                "agent_source": surface.and_then(|s| s.agent_report()).map(|r| r.source.as_str()),
                "agent_session": surface.and_then(|s| s.agent_report()).and_then(|r| r.session.clone()),
                // Issue #78: the last ambient detection result (name +
                // confidence), cached by `detect-agent`/`detect-agents`. A
                // cached `unknown` detection reports as null so dashboards
                // can distinguish "never detected" from "detected unknown".
                "agent_name": surface
                    .and_then(|s| s.detected_agent())
                    .filter(|d| !d.is_unknown())
                    .map(|d| d.agent),
                "agent_confidence": surface
                    .and_then(|s| s.detected_agent())
                    .filter(|d| !d.is_unknown())
                    .and_then(|d| d.confidence)
                    .map(|c| c.as_str()),
                // Issue #75 AC6: `agent_status` is always a string
                // (default "unknown" for bare panes), unlike the
                // nullable back-compat `agent_state` above.
                "agent_status": surface
                    .and_then(|s| s.agent_report())
                    .map(|r| r.state.as_str())
                    .unwrap_or("unknown"),
                "agent_message": surface.and_then(|s| s.agent_report()).and_then(|r| r.message.clone()),
                "agent_updated_at_ms": surface.and_then(|s| s.agent_report()).map(|r| r.updated_at_ms),
                "size": surface.map(|s| {
                    let (c, r) = s.size();
                    json!({"cols": c, "rows": r})
                }),
                "dead": surface.map(|s| s.is_dead()).unwrap_or(true),
            })
        }).collect::<Vec<_>>(),
    })
}

fn screen_json(
    state: &State,
    screen: &Screen,
    active: bool,
    short_ids: &HashMap<u64, String>,
) -> Value {
    let mut pane_ids = Vec::new();
    screen.root.pane_ids(&mut pane_ids);
    json!({
        "id": screen.id,
        "short_id": short_ids.get(&screen.id).cloned().unwrap_or_default(),
        "name": screen.name,
        "active": active,
        "active_pane": screen.active_pane,
        "zoomed": screen.zoomed,
        "layout": node_json(&screen.root),
        "panes": pane_ids.iter().map(|id| pane_json(state, *id, short_ids)).collect::<Vec<_>>(),
    })
}

fn workspaces_json(state: &State) -> Value {
    let ids = state
        .workspaces
        .iter()
        .flat_map(|ws| {
            let mut ids = vec![ws.id];
            for screen in &ws.screens {
                ids.push(screen.id);
                screen.root.pane_ids(&mut ids);
            }
            ids
        })
        .chain(state.surfaces.keys().copied());
    let short_ids = assign_short_ids(ids);
    json!({
        "workspaces": state.workspaces.iter().enumerate().map(|(i, ws)| {
            json!({
                "id": ws.id,
                "short_id": short_ids.get(&ws.id).cloned().unwrap_or_default(),
                "name": ws.name,
                "color": ws.color.map(|c| format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b)),
                "icon": ws.icon.as_ref().map(|icon| icon.as_str()),
                "active": i == state.active_workspace,
                "screens": ws.screens.iter().enumerate().map(|(s, screen)| {
                    screen_json(state, screen, s == ws.active_screen, &short_ids)
                }).collect::<Vec<_>>(),
            })
        }).collect::<Vec<_>>(),
    })
}

/// Shell-aware input sanitisation for `send` (issue #35).
///
/// Some shells (fish especially) interpret a leading `$`, `!` or an
/// unterminated quote in a pasted input buffer, so a `mtyx send --text
/// '$ pwd\n'` can corrupt a pane. When a known shell is selected
/// (explicitly or via `auto`) we prefix a single `\n` to reset the
/// line editor's buffer when the text could be mis-parsed. `raw` (the
/// default) writes bytes verbatim — unchanged from pre-#35 behaviour.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ShellMode {
    Auto,
    Fish,
    Bash,
    Zsh,
    Sh,
    Nu,
    Raw,
}

impl ShellMode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "fish" => Some(Self::Fish),
            "bash" => Some(Self::Bash),
            "zsh" => Some(Self::Zsh),
            "sh" => Some(Self::Sh),
            "nu" => Some(Self::Nu),
            "raw" => Some(Self::Raw),
            _ => None,
        }
    }
}

/// Resolve the `shell` request field to a concrete mode. Unknown values
/// are a protocol error; `auto` resolves against the pane's child pid.
fn resolve_shell_mode(shell: Option<&str>, child_pid: Option<u32>) -> anyhow::Result<ShellMode> {
    match shell {
        None => Ok(ShellMode::Raw),
        Some(name) => match ShellMode::parse(name) {
            Some(ShellMode::Auto) => Ok(detect_shell_from_child(child_pid)),
            Some(mode) => Ok(mode),
            None => {
                anyhow::bail!("bad shell {name:?} (want auto, fish, bash, zsh, sh, nu, or raw)")
            }
        },
    }
}

/// Detect the pane's shell from its PTY child process.
///
/// Linux: reads `/proc/<pid>/cmdline` and matches the argv[0] basename
/// (minus a leading `-` for login shells). Windows: matches the
/// child's exe image name via a Toolhelp32 snapshot (no argv is
/// visible), falling back to `$COMSPEC`. Falls back to `raw` on any
/// lookup failure, so `--shell auto` never errors.
fn detect_shell_from_child(child_pid: Option<u32>) -> ShellMode {
    #[cfg(target_os = "linux")]
    {
        let Some(pid) = child_pid else { return ShellMode::Raw };
        let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            return ShellMode::Raw;
        };
        // argv[0] is the first NUL-terminated element (cmdline is
        // NUL-separated); a login shell may be invoked with a leading `-`.
        let argv0 = cmdline
            .split(|&b| b == 0)
            .next()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .unwrap_or_default();
        let name = argv0.trim_start_matches('-').rsplit('/').next().unwrap_or("");
        match name {
            "fish" => ShellMode::Fish,
            "bash" => ShellMode::Bash,
            "zsh" => ShellMode::Zsh,
            "sh" | "dash" => ShellMode::Sh,
            "nu" | "nushell" => ShellMode::Nu,
            _ => ShellMode::Raw,
        }
    }
    #[cfg(windows)]
    {
        // No /proc: match the child's exe image name from a Toolhelp32
        // snapshot, falling back to $COMSPEC's basename — the closest
        // analogue to the unix "what shell did the pane spawn" probe.
        // PowerShell maps to Raw on purpose: its quoting rules differ
        // from every mode in the issue #35 table, so no transformation
        // is the safe default. Anything else is Raw too, keeping the
        // never-error contract of the linux path's fallback.
        let Some(pid) = child_pid else { return ShellMode::Raw };
        let name = crate::win::process_image_name(pid)
            .or_else(|| {
                std::env::var_os("COMSPEC").map(|c| {
                    let c = c.to_string_lossy().into_owned();
                    c.rsplit(['\\', '/']).next().unwrap_or("").to_lowercase()
                })
            })
            .unwrap_or_default();
        let name = name.trim_end_matches(".exe");
        match name {
            "fish" => ShellMode::Fish,
            "bash" => ShellMode::Bash,
            "zsh" => ShellMode::Zsh,
            "sh" | "dash" => ShellMode::Sh,
            "nu" | "nushell" => ShellMode::Nu,
            _ => ShellMode::Raw,
        }
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        let _ = child_pid;
        ShellMode::Raw
    }
}

/// True when `text` has an unbalanced single or double quote, which a
/// shell line editor would keep waiting on (holding the input buffer).
fn has_unclosed_quote(text: &str) -> bool {
    let mut single = false;
    let mut double = false;
    for c in text.chars() {
        match c {
            '\'' => single = !single,
            '"' => double = !double,
            _ => {}
        }
    }
    single || double
}

/// Issue #35's table: a leading shell metacharacter (`$`, `!`, a quote,
/// a bracket, `~`, `#`) or an unclosed quote needs a buffer reset.
/// `sh` is not in the table (no transformation); `nu` only resets for
/// unclosed quotes.
fn needs_buffer_reset(mode: ShellMode, text: &str) -> bool {
    match mode {
        ShellMode::Raw | ShellMode::Sh | ShellMode::Auto => false,
        ShellMode::Nu => has_unclosed_quote(text),
        ShellMode::Fish | ShellMode::Bash | ShellMode::Zsh => {
            has_unclosed_quote(text)
                || text.starts_with('$')
                || text.starts_with('!')
                || text.starts_with('\'')
                || text.starts_with('"')
                || text.starts_with('(')
                || text.starts_with('[')
                || text.starts_with('{')
                || text.starts_with('~')
                || text.starts_with('#')
        }
    }
}

/// Apply issue #35's sanitisation: prefix a single `\n` when the text
/// could be mis-parsed by the selected shell. `raw` passes through.
fn sanitise_text(mode: ShellMode, text: &str) -> String {
    if needs_buffer_reset(mode, text) {
        let mut out = String::with_capacity(text.len() + 1);
        out.push('\n');
        out.push_str(text);
        out
    } else {
        text.to_string()
    }
}

/// Issue #76: the socket `command`/`env` spawn fields → `SpawnOverrides`
/// (agent start). `None` when neither is present keeps the legacy spawn.
fn spawn_overrides(
    command: Option<Vec<String>>,
    env: Option<BTreeMap<String, String>>,
) -> Option<crate::SpawnOverrides> {
    if command.is_none() && env.is_none() {
        return None;
    }
    Some(crate::SpawnOverrides {
        command,
        extra_env: env.map(|m| m.into_iter().collect()).unwrap_or_default(),
        cwd: None,
    })
}

fn get_surface(mux: &Mux, id: SurfaceId) -> anyhow::Result<Arc<crate::Surface>> {
    mux.surface(id).ok_or_else(|| anyhow::anyhow!("unknown surface {id}"))
}

/// Last `n` lines of `text`, ignoring trailing blank rows the VT plain
/// formatter can leave below the cursor (issue #75's `agent-read --lines`).
fn tail_lines(text: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let mut lines: Vec<&str> = text.lines().collect();
    while matches!(lines.last(), Some(last) if last.trim().is_empty()) {
        lines.pop();
    }
    if lines.len() > n {
        lines.drain(..lines.len() - n);
    }
    lines.join("\n")
}

/// Upper bound for `wait-agent-status` timeouts (10 minutes): the
/// server parks one connection thread per waiter, so an unbounded
/// timeout would let leaked waiters accumulate forever (plan §5.4).
const MAX_AGENT_WAIT_MS: u64 = 600_000;

/// Issue #85: default `wait-ready` timeout when the request omits
/// `timeout_ms`. 5 s is long enough for a login shell/first prompt on a
/// cold pane and short enough that a caller that forgot the flag does
/// not hang; explicit callers should pass their own budget.
pub const DEFAULT_WAIT_READY_MS: u64 = 5_000;

/// Issue #85: resolve + cap a `wait-ready` timeout. Absent falls back to
/// [`DEFAULT_WAIT_READY_MS`]; `0` is a legal single immediate check
/// (mirrors `wait-agent-status`), anything over [`MAX_AGENT_WAIT_MS`]
/// is rejected. Extracted so a table test can pin it.
fn validate_wait_ready_timeout(timeout_ms: Option<u64>) -> anyhow::Result<u64> {
    let timeout_ms = timeout_ms.unwrap_or(DEFAULT_WAIT_READY_MS);
    if timeout_ms > MAX_AGENT_WAIT_MS {
        anyhow::bail!("timeout {timeout_ms}ms exceeds the {MAX_AGENT_WAIT_MS}ms cap");
    }
    Ok(timeout_ms)
}

/// Issue #93: resolve + cap a `send --wait` observed-activity timeout. `0`
/// is a legal single immediate check (mirrors `wait-agent-status`); the
/// absent case never reaches here (the field being present is what turns
/// the wait on), so `0` here means exactly one observation attempt.
/// Anything over [`MAX_AGENT_WAIT_MS`] is rejected before any wait, so a
/// leaked waiter cannot park a connection thread forever.
fn validate_wait_activity_timeout(timeout_ms: u64) -> anyhow::Result<u64> {
    if timeout_ms > MAX_AGENT_WAIT_MS {
        anyhow::bail!("timeout {timeout_ms}ms exceeds the {MAX_AGENT_WAIT_MS}ms cap");
    }
    Ok(timeout_ms)
}

/// Issue #93: block until the surface's agent is observed to transition
/// (its `state_seq` strictly exceeds `started_seq`) into `working` or
/// `blocked`, or `timeout` elapses.
///
/// Returns the observed state on success, or `None` on timeout. A cached
/// report whose sequence predates `started_seq` (e.g. the agent was
/// already `working` before the caller's send) does NOT satisfy this —
/// success requires an *observed* transition at/after the call's start,
/// which is the whole point of `--wait`.
///
/// A pane whose surface exited mid-wait errors immediately (it can never
/// produce the transition), mirroring `wait-agent-status`'s review F2.
fn wait_for_agent_activity(
    mux: &Arc<Mux>,
    surface: &Arc<crate::Surface>,
    started_seq: u64,
    timeout: std::time::Duration,
) -> anyhow::Result<Option<crate::AgentState>> {
    let surface_id = surface.id;
    // Subscribe BEFORE the immediate check so a report landing between
    // the two is still observed (the channel is unbounded).
    let events = mux.subscribe();
    let immediate = surface.agent_report().filter(|report| {
        report.state_seq > started_seq
            && matches!(report.state, crate::AgentState::Working | crate::AgentState::Blocked)
    });
    if let Some(report) = immediate {
        return Ok(Some(report.state));
    }
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        match events.recv_timeout(remaining) {
            Ok(MuxEvent::AgentStateChanged { surface: s, report, .. })
                if s == surface_id
                    && report.state_seq > started_seq
                    && matches!(
                        report.state,
                        crate::AgentState::Working | crate::AgentState::Blocked
                    ) =>
            {
                return Ok(Some(report.state));
            }
            Ok(MuxEvent::SurfaceExited(s)) if s == surface_id => {
                anyhow::bail!("surface {surface_id} exited while waiting for agent activity");
            }
            Ok(_) => continue,
            Err(_) => return Ok(None),
        }
    }
}

/// Issue #85 response payload, sent both when ready and on timeout
/// (`ready` distinguishes them). `child` is `null` until a process-tree
/// child is observed; `prompt_seen` reports the screen half on its own
/// so a caller can tell "shell up, command not yet" from "nothing yet".
fn wait_ready_json(
    surface: SurfaceId,
    readiness: &crate::mux::SurfaceReadiness,
    elapsed_ms: u64,
) -> Value {
    json!({
        "ready": readiness.is_ready(),
        "surface": surface,
        "prompt_seen": readiness.prompt_seen,
        "child": readiness.child.as_ref().map(|child| json!({
            "pid": child.pid,
            "comm": child.comm,
        })),
        "elapsed_ms": elapsed_ms,
    })
}

/// Shared validation for `wait-agent-status` (issue #75): the state
/// string and the timeout cap. Extracted from the handler so the table
/// test can pin both rejections.
fn validate_wait_request(state: &str, timeout_ms: u64) -> anyhow::Result<crate::AgentState> {
    let wanted = crate::AgentState::parse(state).ok_or_else(|| {
        anyhow::anyhow!("bad state {state:?} (want idle, working, blocked, done, or unknown)")
    })?;
    if timeout_ms > MAX_AGENT_WAIT_MS {
        anyhow::bail!("timeout {timeout_ms}ms exceeds the {MAX_AGENT_WAIT_MS}ms cap");
    }
    Ok(wanted)
}

/// Issue #88: resolve + validate a confirmed send's `timeout_ms`.
/// Absent means [`DEFAULT_INPUT_ACK_TIMEOUT_MS`]; `0` and anything over
/// [`MAX_INPUT_ACK_TIMEOUT_MS`] are rejected before any bytes are written
/// (extracted from the handler so the table test can pin it).
fn validate_input_ack_timeout(timeout_ms: Option<u64>) -> anyhow::Result<u64> {
    let timeout_ms = timeout_ms.unwrap_or(DEFAULT_INPUT_ACK_TIMEOUT_MS);
    if timeout_ms == 0 || timeout_ms > MAX_INPUT_ACK_TIMEOUT_MS {
        anyhow::bail!("timeout {timeout_ms}ms must be between 1 and {MAX_INPUT_ACK_TIMEOUT_MS}ms");
    }
    Ok(timeout_ms)
}

/// Success payload for `wait-agent-status`: the matched report plus the
/// surface's current plain-text snapshot (the "read payload").
fn wait_agent_status_json(
    surface: &crate::Surface,
    surface_id: SurfaceId,
    report: &crate::AgentReport,
    elapsed_ms: u64,
) -> Value {
    // The read payload is auxiliary to a MATCHED wait: `agent-read`
    // propagates terminal-read errors (`??`), but failing an already-
    // matched wait because a best-effort text snapshot failed would be
    // worse, so an empty payload is the deliberate fallback here.
    let text =
        surface.try_with_terminal(|t| t.plain_text()).ok().and_then(|r| r.ok()).unwrap_or_default();
    json!({
        "matched": true,
        "surface": surface_id,
        "state": report.state.as_str(),
        "agent": report.agent,
        "message": report.message,
        "updated_at_ms": report.updated_at_ms,
        "elapsed_ms": elapsed_ms,
        "text": text,
    })
}

fn agent_report_json(surface: SurfaceId, report: &crate::AgentReport) -> Value {
    json!({
        "surface": surface,
        "state": report.state.as_str(),
        "source": report.source.as_str(),
        "session": report.session,
        "agent": report.agent,
        "message": report.message,
        "updated_at_ms": report.updated_at_ms,
        // Issue #93: monotonic per-surface state-change sequence.
        "state_seq": report.state_seq,
    })
}

/// Issue #78 AC1 response: agent name + confidence + the evidence line
/// that triggered the match. Issue #96 adds `state`: the screen-derived
/// lifecycle classification. Issue #140 adds `source`: the tier the
/// classification publishes at — always "heuristic", the screen
/// classifier being the heuristic layer (see `AgentStateSource`).
fn detection_json(surface: SurfaceId, detection: &crate::agent_detect::Detection) -> Value {
    json!({
        "surface": surface,
        "agent": detection.agent,
        "confidence": detection.confidence.map(|c| c.as_str()),
        "evidence": detection.evidence,
        "state": detection.screen_state.as_str(),
        "source": crate::AgentStateSource::Heuristic.as_str(),
    })
}

fn agent_pattern_json(pattern: &crate::agent_detect::AgentPattern) -> Value {
    json!({
        "name": pattern.name,
        "kind": pattern.kind.as_str(),
        "pattern": pattern.pattern,
        "confidence": pattern.confidence.as_str(),
        "case_insensitive": pattern.case_insensitive,
    })
}

/// One surviving worktree child in `close-workspace` JSON (issue #100).
fn worktree_child_json(child: &crate::mux::WorktreeChild) -> Value {
    json!({
        "workspace": child.workspace,
        "name": child.name,
        "worktree_path": child.worktree_path,
        "worktree_branch": child.worktree_branch,
        "running_agent": child.running_agent,
    })
}

/// One pane worktree record in wire/`list-workspaces` JSON (issue #77).
fn worktree_record_json(record: &crate::worktree::WorktreeRecord) -> Value {
    json!({
        "branch": record.branch,
        "path": record.path,
        "label": record.label,
        "created_at_ms": record.created_at_ms,
    })
}

fn require_pty(surface: &crate::Surface) -> anyhow::Result<()> {
    if surface.kind() == SurfaceKind::Pty {
        Ok(())
    } else {
        anyhow::bail!("browser surface does not support PTY/VT socket commands")
    }
}

fn require_browser(surface: &crate::Surface) -> anyhow::Result<()> {
    if surface.kind() == SurfaceKind::Browser {
        Ok(())
    } else {
        anyhow::bail!("PTY surface is not a browser surface")
    }
}

pub(crate) fn parse_hex_color(value: &str) -> anyhow::Result<Rgb> {
    let bytes = value.as_bytes();
    if bytes.len() != 7 || bytes[0] != b'#' {
        anyhow::bail!("bad color {value:?} (want \"#rrggbb\")");
    }
    let nibble = |b: u8| -> anyhow::Result<u8> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => anyhow::bail!("bad color {value:?} (want \"#rrggbb\")"),
        }
    };
    let hex = |idx: usize| -> anyhow::Result<u8> {
        Ok((nibble(bytes[idx])? << 4) | nibble(bytes[idx + 1])?)
    };
    Ok(Rgb { r: hex(1)?, g: hex(3)?, b: hex(5)? })
}

pub fn parse_workspace_color(value: &str) -> anyhow::Result<Rgb> {
    let hex = match value.to_ascii_lowercase().as_str() {
        "red" => "#ff0000",
        "orange" => "#ff8800",
        "yellow" => "#ffff00",
        "green" => "#00ff00",
        "blue" => "#0000ff",
        "purple" => "#800080",
        "pink" => "#ff00ff",
        "cyan" => "#00ffff",
        "grey" | "gray" => "#808080",
        _ => value,
    };
    parse_hex_color(hex).map_err(|_| {
        anyhow::anyhow!("bad workspace color {value:?} (want \"#rrggbb\" or a named preset)")
    })
}

pub fn parse_workspace_icon(value: &str) -> anyhow::Result<IconName> {
    let glyph = match value.to_ascii_lowercase().as_str() {
        "folder" => "📁".to_string(),
        "robot" => "🤖".to_string(),
        "eye" => "👁".to_string(),
        "gear" => "⚙".to_string(),
        "search" | "magnifier" => "🔍".to_string(),
        "lock" => "🔒".to_string(),
        "check" => "✓".to_string(),
        _ if value.starts_with("\\u{") && value.ends_with('}') => {
            let hex = &value[3..value.len() - 1];
            let code = u32::from_str_radix(hex, 16).ok();
            code.and_then(char::from_u32).map(|c| c.to_string()).ok_or_else(|| {
                anyhow::anyhow!("unknown workspace icon {value:?}")
            })?
        }
        _ if value.chars().count() == 1 => value.to_string(),
        _ => anyhow::bail!(
            "unknown workspace icon {value:?}; expected folder, robot, eye, gear, search, magnifier, lock, check, or one Unicode character"
        ),
    };
    Ok(IconName::new(glyph))
}

fn browser_state_json(
    surface: SurfaceId,
    state: &crate::BrowserAttachState,
    include_frame: bool,
) -> Value {
    let mut value = json!({
        "event": "browser-state",
        "surface": surface,
        "cols": state.cols,
        "rows": state.rows,
        "url": state.url,
        "title": state.title,
        "status": state.status.as_str(),
        "error": state.status.error(),
        "frames_stalled": state.frames_stalled,
    });
    if include_frame {
        value["frame"] = match state.frame.as_ref() {
            Some(frame) => json!({
                "seq": frame.seq,
                "width": frame.css_width,
                "height": frame.css_height,
                "data": frame.data_b64,
            }),
            None => Value::Null,
        };
    }
    value
}

/// Resolve a `layout-export` workspace selector: exact name first, then
/// numeric workspace id (ids are session-local; names are the stable
/// fleet identity — issue #76 builder decision D2). `None` selects the
/// active workspace.
fn resolve_workspace_index(mux: &Mux, selector: Option<&str>) -> anyhow::Result<usize> {
    mux.with_state(|s| {
        if s.workspaces.is_empty() {
            anyhow::bail!("no workspaces in this session");
        }
        match selector {
            None => Ok(s.active_workspace),
            Some(sel) => s
                .workspaces
                .iter()
                .position(|ws| ws.name == sel)
                .or_else(|| {
                    sel.parse::<u64>()
                        .ok()
                        .and_then(|id| s.workspaces.iter().position(|ws| ws.id == id))
                })
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "unknown workspace {sel:?} (matched neither a name nor a numeric id)"
                    )
                }),
        }
    })
}

fn handle_command(
    mux: &Arc<Mux>,
    cmd: Command,
    writer: &LineWriter,
    peer_uid: Option<u32>,
) -> anyhow::Result<Value> {
    match cmd {
        Command::Identify => Ok(json!({
            "app": "mtyx",
            "version": crate::VERSION,
            "protocol": PROTOCOL_VERSION,
            // Issue #88 capability record: a client wanting confirmed
            // (receipted) send gates on this before sending `confirm:true`
            // (see require_input_ack_capability). Issue #176: the
            // additive `osc7501` capability names OSC 7501 in-band
            // agent-status capture (F2: no PROTOCOL_VERSION bump).
            "capabilities": {
                CAP_INPUT_ACK: true,
                CAP_OSC_7501: true,
                CAP_RELOAD_CONFIG: true,
                CAP_WINDOW_TITLE: true,
                CAP_SCROLL_CHANGED: true,
                CAP_RESPAWN: true,
                CAP_LIST_NOTIFICATIONS: true,
                CAP_FILTERED_SUBSCRIBE: true,
            },
            "session": mux.session_name(),
            "pid": std::process::id(),
            // Issue #195: events the broadcaster dropped for stalled
            // subscribers since daemon start (additive reply key, no
            // protocol bump). Non-zero means some subscriber's bounded
            // queue overflowed; each such subscriber is also told on its
            // own stream (see `Mux::emit`).
            "dropped_events": mux.dropped_events(),
        })),
        Command::Ping => Ok(json!({
            "ok": true,
            "version": crate::VERSION,
            "protocol": PROTOCOL_VERSION,
        })),
        Command::ReloadConfig => {
            mux.emit(MuxEvent::ConfigReloadRequested);
            Ok(json!({
                "reloaded": true,
                "path": platform::config_path().map(|path| path.display().to_string()),
            }))
        }
        Command::SetWindowTitle { title } => {
            mux.emit(MuxEvent::WindowTitleRequested(title));
            Ok(json!({}))
        }
        Command::ClearWindowTitle => {
            mux.emit(MuxEvent::WindowTitleRequested(String::new()));
            Ok(json!({}))
        }
        Command::ListWorkspaces => Ok(mux.with_state(workspaces_json)),
        Command::GetResolvedConfig => Ok(mux.resolved_chrome().unwrap_or_else(|| json!({}))),
        Command::Send {
            surface,
            text,
            bytes,
            send_cr,
            shell,
            confirm,
            timeout_ms,
            force,
            wait_activity_ms,
        } => {
            let surface = get_surface(mux, surface)?;
            require_pty(&surface)?;
            // Issue #93: blocked-send gate. Refuse to write ANY bytes into
            // a pane whose effective agent state is `Blocked` (any source
            // tier — see `Mux::effective_agent_state`), so an orchestrator
            // cannot blow through an approval dialog. `force` restores the
            // pre-#93 raw behaviour. `Unknown` is deliberately NOT gated:
            // a plain shell pane has no report and classifies `Unknown`,
            // and gating it would break every existing `send` caller (the
            // plan's "unknown" gating is not workable against the live
            // code — see the issue report).
            //
            // Spawn-readiness (issue #85) is the sibling half of this
            // lifecycle contract: `wait-ready` (see `Command::WaitReady`)
            // is the post-spawn health signal an orchestrator gates on
            // BEFORE its first send, so the gate below is only ever
            // reached once the pane is known to be up.
            let started_seq = surface.agent_state_seq();
            if !force.unwrap_or(false) {
                let (state, source, _) = mux.effective_agent_state(&surface);
                if state == crate::AgentState::Blocked {
                    return Err(ServerError::new(
                        "agent_blocked",
                        format!(
                            "surface {} is blocked by an agent approval/dialog \
                             (effective state via {source}); no input was sent. \
                             Resolve the prompt in the pane, or pass --force to send anyway.",
                            surface.id
                        ),
                    )
                    .into());
                }
            }
            // Issue #35: shell-aware sanitisation of `text` (raw bytes
            // via `bytes` are always written verbatim). `raw` (the
            // default) keeps the pre-#35 passthrough behaviour.
            let mode = resolve_shell_mode(shell.as_deref(), surface.child_pid())?;
            // Issue #88: build the whole payload up front (text first,
            // then bytes — the pre-#88 wire order, each with its optional
            // trailing CR) so a confirmed send writes ONE ordered, sized
            // unit under the surface's input-ACK FIFO, and so a base64
            // decode error can no longer land AFTER the text half was
            // already applied (a latent pre-#88 wart: the bytes half was
            // decoded after the text half was written).
            let mut payload = Vec::new();
            if let Some(text) = text {
                let mut text_bytes = sanitise_text(mode, &text).into_bytes();
                if send_cr.unwrap_or(false) {
                    text_bytes.push(b'\r');
                }
                payload.extend_from_slice(&text_bytes);
            }
            if let Some(b64) = bytes {
                let mut raw = base64::engine::general_purpose::STANDARD.decode(b64)?;
                if send_cr.unwrap_or(false) {
                    raw.push(b'\r');
                }
                payload.extend_from_slice(&raw);
            }
            if confirm.unwrap_or(false) {
                // Bounded input: reject before writing rather than hold
                // receipt backpressure over an unbounded payload.
                if payload.len() > MAX_CONFIRMED_SEND_BYTES {
                    return Err(ServerError::new(
                        "oversized_input",
                        format!(
                            "confirmed send payload is {} bytes; the cap is \
                             {MAX_CONFIRMED_SEND_BYTES} bytes (MAX_CONFIRMED_SEND_BYTES)",
                            payload.len()
                        ),
                    )
                    .into());
                }
                let timeout =
                    std::time::Duration::from_millis(validate_input_ack_timeout(timeout_ms)?);
                match surface.write_bytes_confirmed(&payload, timeout) {
                    Ok(()) => {}
                    Err(crate::ConfirmedSendError::AckTimeout { waited_ms }) => {
                        return Err(ServerError::new(
                            "input_ack_timeout",
                            format!(
                                "no input receipt (surface output or child-drain) within \
                                 {waited_ms}ms; bytes were written to the pty but consumption \
                                 was not observed"
                            ),
                        )
                        .into())
                    }
                    Err(crate::ConfirmedSendError::QueueTimeout { waited_ms }) => {
                        return Err(ServerError::new(
                            "input_ack_timeout",
                            format!(
                                "confirmed-input queue for this surface did not reach this \
                                 send within {waited_ms}ms; nothing was written (earlier \
                                 confirmed sends hold the queue)"
                            ),
                        )
                        .into())
                    }
                    Err(crate::ConfirmedSendError::Io(err)) => return Err(err.into()),
                };
            } else {
                // Unconfirmed (pre-#88) path: same byte sequence to the
                // pty, no receipt wait, no size cap.
                surface.write_bytes(&payload)?;
            }
            // Issue #93: observed-transition success. Only report success
            // after the target agent is seen to enter working/blocked at
            // or after this send — a pre-existing cached working/blocked
            // state (sequenced before `started_seq`) does NOT satisfy the
            // wait.
            match wait_activity_ms {
                Some(ms) => {
                    let timeout = validate_wait_activity_timeout(ms)?;
                    let observed = wait_for_agent_activity(
                        mux,
                        &surface,
                        started_seq,
                        std::time::Duration::from_millis(timeout),
                    )?;
                    Ok(json!({
                        "confirmed": confirm.unwrap_or(false),
                        "activity_observed": observed.is_some(),
                        "state": observed.map(|state| state.as_str()),
                    }))
                }
                None if confirm.unwrap_or(false) => Ok(json!({ "confirmed": true })),
                None => Ok(json!({})),
            }
        }
        Command::WriteBytes { surface, bytes, origin } => {
            let surface = match surface {
                Some(id) => get_surface(mux, id)?,
                None => mux
                    .active_surface_handle()
                    .ok_or_else(|| ServerError::new("no_active_surface", "no active surface in session"))?,
            };
            require_pty(&surface)?;
            let raw = base64::engine::general_purpose::STANDARD.decode(bytes)?;

            // PR #127 review: audit trail for bypassing the #93 blocked-send
            // gate. Attestation only — the call is never refused here, so the
            // pre-existing bypass behaviour (and its lifecycle test) is
            // unchanged. Only emit an audit line when the target surface is
            // actually `Blocked` so normal interactive typing on unblocked
            // panes does not spam daemon stderr.
            //
            // Fast path: an explicit `agent_report()` (hooks / OSC / cached
            // detection) settles blocked state with a single lock. When no
            // report exists, skip the expensive screen/pattern scan for
            // `operator-hatch` callers (the per-keystroke TUI hot path) so
            // plain-shell typing stays scan-free, while unattested callers
            // still fall back to `effective_agent_state`.
            let surface_blocked = match surface.agent_report() {
                Some(report) => report.state == crate::AgentState::Blocked,
                None if origin.as_deref() == Some("operator-hatch") => false,
                None => mux.effective_agent_state(&surface).0 == crate::AgentState::Blocked,
            };
            match classify_write_bytes_audit(
                surface_blocked,
                origin.as_deref(),
                peer_uid,
                platform::daemon_uid(),
                platform::transport_supports_peer_creds(),
            ) {
                WriteBytesAudit::NotBypassed => {}
                WriteBytesAudit::Attested { uid } => {
                    eprintln!("mtyx: write-bytes bypass invoked by peer uid={uid} (operator-hatch)");
                }
                WriteBytesAudit::Unattested => {
                    eprintln!("mtyx: warning: write-bytes bypass-origin-unattested");
                }
            }

            surface.write_bytes(&raw)?;
            Ok(json!({}))
        }
        Command::ReadScreen { surface } => {
            let surface = get_surface(mux, surface)?;
            require_pty(&surface)?;
            let text = surface.try_with_terminal(|t| t.plain_text())??;
            Ok(json!({ "text": text }))
        }
        Command::WaitFor { surface, pattern, timeout_ms, new_only } => {
            let surface = get_surface(mux, surface)?;
            require_pty(&surface)?;
            let re = regex::Regex::new(&pattern).map_err(|e| anyhow::anyhow!("bad regex: {e}"))?;
            // Issue #212: snapshot the screen BEFORE the first poll so the
            // match can be restricted to output produced after this call
            // started. `timeout_ms: 0` therefore only ever matches output
            // that lands between the snapshot and the single check.
            let baseline = if new_only.unwrap_or(false) {
                Some(surface.try_with_terminal(|t| {
                    Ok::<_, anyhow::Error>(ScreenBaseline::capture(
                        &t.plain_text()?,
                        t.scrollback_rows(),
                    ))
                })??)
            } else {
                None
            };
            let start = std::time::Instant::now();
            let timeout = std::time::Duration::from_millis(timeout_ms);
            loop {
                let (text, history_rows) = surface.try_with_terminal(|t| {
                    Ok::<_, anyhow::Error>((t.plain_text()?, t.scrollback_rows()))
                })??;
                let matched = match &baseline {
                    // Only the suffix new since the snapshot is searched,
                    // and that suffix is what `text` reports.
                    Some(baseline) => baseline
                        .new_output(&text, history_rows)
                        .filter(|scope| re.is_match(scope))
                        .map(str::to_owned),
                    None => re.is_match(&text).then(|| text.clone()),
                };
                if let Some(text) = matched {
                    let mut reply = json!({
                        "matched": true,
                        "text": text,
                        "elapsed_ms": start.elapsed().as_millis() as u64,
                    });
                    // Additive reply key, so a client can tell a daemon that
                    // honoured `new_only` from a pre-#212 one that ignored it.
                    if baseline.is_some() {
                        reply["new_only"] = json!(true);
                    }
                    return Ok(reply);
                }
                let elapsed = start.elapsed();
                if elapsed >= timeout {
                    anyhow::bail!("timeout waiting for pattern");
                }
                let remaining = timeout - elapsed;
                let sleep_dur = remaining.min(std::time::Duration::from_millis(25));
                std::thread::sleep(sleep_dur);
            }
        }
        Command::Run {
            argv,
            command,
            cwd,
            pane,
            new_workspace,
            name,
            cols,
            rows,
            env,
        } => {
            let is_new_ws = new_workspace.unwrap_or(false);
            if pane.is_some() && is_new_ws {
                anyhow::bail!("pane and new_workspace are mutually exclusive");
            }
            let child_argv = match (argv, command) {
                (Some(argv), None) => {
                    if argv.is_empty() {
                        anyhow::bail!("argv or command is required");
                    }
                    argv
                }
                (None, Some(cmd)) => {
                    vec![crate::platform::default_shell(), "-lc".to_string(), cmd]
                }
                (Some(_), Some(_)) => anyhow::bail!("argv and command are mutually exclusive"),
                (None, None) => anyhow::bail!("argv or command is required"),
            };
            let overrides = crate::SpawnOverrides {
                command: Some(child_argv),
                // Issue #211: the injected env reaches this child only —
                // `spawn_surface` layers overrides onto a per-spawn clone.
                extra_env: env.map(|m| m.into_iter().collect()).unwrap_or_default(),
                cwd: cwd.clone(),
            };
            let size = match (cols, rows) {
                (Some(c), Some(r)) => Some((c, r)),
                (None, None) => None,
                _ => anyhow::bail!("cols and rows must be supplied together"),
            };
            let (surface, pane_id, screen_id, workspace_id) = if is_new_ws {
                let (surf, p_id, s_id, w_id) =
                    mux.new_workspace_topology_with_overrides(name.clone(), None, size, Some(&overrides))?;
                if let Some(ref n) = name {
                    let _ = mux.rename_surface(surf.id, n.clone());
                }
                (surf, p_id, s_id, w_id)
            } else {
                let (surf, p_id, s_id, w_id) =
                    mux.new_tab_topology_with_overrides(pane, cwd, size, Some(&overrides), None)?;
                if let Some(ref n) = name {
                    let _ = mux.rename_surface(surf.id, n.clone());
                }
                (surf, p_id, s_id, w_id)
            };

            Ok(json!({
                "surface": surface.id,
                "pane": pane_id,
                "screen": screen_id,
                "workspace": workspace_id,
            }))
        }
        Command::VtState { surface } => {
            let surface = get_surface(mux, surface)?;
            require_pty(&surface)?;
            let (cols, rows, replay) = surface.try_with_terminal(|t| {
                t.vt_replay().map(|replay| (t.cols(), t.rows(), replay))
            })??;
            Ok(json!({
                "cols": cols,
                "rows": rows,
                "data": base64::engine::general_purpose::STANDARD.encode(replay),
            }))
        }
        Command::NewTab { pane, cwd, cols, rows, command, env, branch, label } => {
            // Issue #77 AC4: when `branch` is set, create the worktree
            // BEFORE spawning so the pane starts inside the branch by
            // construction. Issue #76 overrides layer on top.
            let surface = if let Some(branch) = branch {
                mux.new_tab_with_worktree(pane, cwd, cols.zip(rows), &branch, label)?.0
            } else {
                let overrides = spawn_overrides(command, env);
                mux.new_tab_with_overrides(pane, cwd, cols.zip(rows), overrides.as_ref(), None)?
            };
            Ok(json!({ "surface": surface.id }))
        }
        Command::NewBrowserTab { url, pane, cols, rows } => {
            let surface = mux.new_browser_tab(url, pane, cols.zip(rows))?;
            Ok(json!({ "surface": surface.id }))
        }
        Command::SetCellPixels { width_px, height_px } => {
            mux.set_cell_pixel_size(width_px, height_px);
            Ok(json!({}))
        }
        Command::BrowserMouse { surface, kind, x_px, y_px, button, click_count } => {
            let surface = get_surface(mux, surface)?;
            require_browser(&surface)?;
            let event_type = match kind.as_str() {
                "down" => "mousePressed",
                "up" => "mouseReleased",
                "move" => "mouseMoved",
                other => anyhow::bail!("bad browser mouse kind {other:?}"),
            };
            surface.browser_mouse_event(event_type, x_px, y_px, button.as_deref(), click_count)?;
            Ok(json!({}))
        }
        Command::BrowserWheel { surface, x_px, y_px, delta_y_px } => {
            let surface = get_surface(mux, surface)?;
            require_browser(&surface)?;
            surface.browser_wheel(x_px, y_px, delta_y_px)?;
            Ok(json!({}))
        }
        Command::BrowserKey {
            surface,
            kind,
            key,
            code,
            windows_virtual_key_code,
            modifiers,
            text,
        } => {
            let surface = get_surface(mux, surface)?;
            require_browser(&surface)?;
            let event_type = match kind.as_str() {
                "down" => "keyDown",
                "up" => "keyUp",
                other => anyhow::bail!("bad browser key kind {other:?}"),
            };
            surface.browser_key_event(
                event_type,
                &key,
                &code,
                windows_virtual_key_code,
                modifiers,
                text.as_deref(),
            )?;
            Ok(json!({}))
        }
        Command::BrowserInsertText { surface, text } => {
            let surface = get_surface(mux, surface)?;
            require_browser(&surface)?;
            surface.browser_insert_text(&text)?;
            Ok(json!({}))
        }
        Command::BrowserNavigate { surface, url } => {
            let surface = get_surface(mux, surface)?;
            require_browser(&surface)?;
            surface.browser_navigate(&url)?;
            Ok(json!({}))
        }
        Command::BrowserBack { surface } => {
            let surface = get_surface(mux, surface)?;
            require_browser(&surface)?;
            surface.browser_back()?;
            Ok(json!({}))
        }
        Command::BrowserForward { surface } => {
            let surface = get_surface(mux, surface)?;
            require_browser(&surface)?;
            surface.browser_forward()?;
            Ok(json!({}))
        }
        Command::BrowserReload { surface } => {
            let surface = get_surface(mux, surface)?;
            require_browser(&surface)?;
            surface.browser_reload()?;
            Ok(json!({}))
        }
        Command::BrowserActivate { surface } => {
            let surface = get_surface(mux, surface)?;
            require_browser(&surface)?;
            surface.browser_activate()?;
            Ok(json!({}))
        }
        Command::NewWorkspace { name, cols, rows } => {
            let surface = mux.new_workspace(name, cols.zip(rows))?;
            Ok(json!({ "surface": surface.id }))
        }
        Command::NewRemoteWorkspace {
            host,
            slot,
            session_id,
            local_binary_path,
            name,
            cols,
            rows,
        } => {
            let spec = crate::remote_pty::RemoteSpec {
                host,
                slot,
                session_id,
                local_binary_path: local_binary_path.into(),
            };
            let surface = mux.new_remote_workspace(spec, name, cols.zip(rows))?;
            Ok(json!({ "surface": surface.id }))
        }
        Command::NewScreen { workspace, cols, rows } => {
            let surface = mux.new_screen(workspace, cols.zip(rows))?;
            Ok(json!({ "surface": surface.id }))
        }
        Command::Split { pane, dir, cols, rows, command, env, branch, label } => {
            let dir = match dir.as_str() {
                "right" => SplitDir::Right,
                "down" => SplitDir::Down,
                other => anyhow::bail!("bad dir {other:?} (want \"right\" or \"down\")"),
            };
            let surface = if let Some(branch) = branch {
                mux.split_with_worktree(pane, dir, cols.zip(rows), &branch, label)?.0
            } else {
                let overrides = spawn_overrides(command, env);
                mux.split_with_overrides(pane, dir, cols.zip(rows), overrides.as_ref(), None)?
            };
            Ok(json!({ "surface": surface.id }))
        }
        Command::SetRatio { pane, dir, ratio } => {
            let dir = match dir.as_str() {
                "right" => SplitDir::Right,
                "down" => SplitDir::Down,
                other => anyhow::bail!("bad dir {other:?} (want \"right\" or \"down\")"),
            };
            if !mux.set_ratio(pane, dir, ratio) {
                anyhow::bail!("unknown pane/split {pane}");
            }
            Ok(json!({}))
        }
        Command::MoveTab { surface, pane, index } => {
            let valid = mux.with_state(|state| {
                state.surfaces.contains_key(&surface)
                    && state.panes.contains_key(&pane)
                    && state.pane_of(surface).is_some()
            });
            if !valid {
                anyhow::bail!("unknown surface/pane");
            }
            mux.move_tab(surface, pane, index);
            Ok(json!({}))
        }
        Command::MoveWorkspace { workspace, index } => {
            if !mux.with_state(|state| state.workspaces.iter().any(|ws| ws.id == workspace)) {
                anyhow::bail!("unknown workspace");
            }
            mux.move_workspace(workspace, index);
            Ok(json!({}))
        }
        Command::SetDefaultColors { fg, bg } => {
            let current = mux.default_colors();
            let colors = DefaultColors {
                fg: match fg {
                    Some(value) => Some(parse_hex_color(&value)?),
                    None => current.fg,
                },
                bg: match bg {
                    Some(value) => Some(parse_hex_color(&value)?),
                    None => current.bg,
                },
            };
            mux.set_default_colors(colors);
            Ok(json!({}))
        }
        Command::CloseSurface { surface } => {
            get_surface(mux, surface)?;
            mux.close_surface(surface);
            Ok(json!({}))
        }
        Command::ClosePane { pane } => {
            if !mux.with_state(|s| s.panes.contains_key(&pane)) {
                anyhow::bail!("unknown pane {pane}");
            }
            mux.close_pane(pane);
            Ok(json!({}))
        }
        Command::Respawn { pane, force } => {
            // Issue #214: resolve the pane's active surface, then gate on
            // the zombie-aware liveness probe (`process::is_alive`) so a
            // live pane is refused without `force` (tmux `respawn-pane -k`
            // semantics). The mutation itself lives in `Mux::respawn_pane`.
            let surface_id =
                mux.with_state(|s| s.panes.get(&pane).and_then(|p| p.active_surface()));
            let Some(surface_id) = surface_id else {
                if !mux.with_state(|s| s.panes.contains_key(&pane)) {
                    anyhow::bail!("unknown pane {pane}");
                }
                anyhow::bail!("pane {pane} has no active tab");
            };
            let surface = get_surface(mux, surface_id)?;
            require_pty(&surface)?;
            // Liveness by authority, not by OS probe: the daemon's reaper
            // thread records the direct child's exit (`child_exited`) —
            // immune to pid reuse (macOS) and to non-Linux zombie
            // blindness. PipeTransport children (no OS pid) fall back to
            // the reader thread's EOF flag (`is_dead`).
            let live = match surface.child_pid() {
                Some(_) => !surface.child_exited(),
                None => !surface.is_dead(),
            };
            if live && !force.unwrap_or(false) {
                return Err(ServerError::new(
                    "pane_alive",
                    format!(
                        "pane {pane} is alive (surface {}); pass --force to kill and re-run it",
                        surface.id
                    ),
                )
                .into());
            }
            let surface = mux.respawn_pane(pane)?;
            Ok(json!({ "surface": surface.id, "pane": pane }))
        }
        Command::CloseScreen { screen } => {
            if !mux.close_screen(screen) {
                anyhow::bail!("unknown screen {screen}");
            }
            Ok(json!({}))
        }
        Command::CloseWorkspace { workspace, group } => {
            let Some(report) = mux.close_workspace_reported(workspace, group) else {
                anyhow::bail!("unknown workspace {workspace}");
            };
            Ok(json!({
                "closed": report
                    .closed
                    .iter()
                    .map(|(id, name)| json!({ "id": id, "name": name }))
                    .collect::<Vec<_>>(),
                "survivors": report
                    .survivors
                    .iter()
                    .map(worktree_child_json)
                    .collect::<Vec<_>>(),
            }))
        }
        Command::RenamePane { pane, name } => {
            if !mux.rename_pane(pane, name) {
                anyhow::bail!("unknown pane {pane}");
            }
            Ok(json!({}))
        }
        Command::RenameSurface { surface, name } => {
            if !mux.rename_surface(surface, name) {
                anyhow::bail!("unknown surface {surface}");
            }
            Ok(json!({}))
        }
        Command::RenameScreen { screen, name } => {
            if !mux.rename_screen(screen, name) {
                anyhow::bail!("unknown screen {screen}");
            }
            Ok(json!({}))
        }
        Command::RenameWorkspace { workspace, name } => {
            if !mux.rename_workspace(workspace, name) {
                anyhow::bail!("unknown workspace {workspace}");
            }
            Ok(json!({}))
        }
        Command::SetWorkspaceColor { workspace, colour } => {
            let color = match colour {
                Some(value) => Some(parse_workspace_color(&value)?),
                None => None,
            };
            if !mux.set_workspace_color(workspace, color) {
                anyhow::bail!("unknown workspace {workspace}");
            }
            Ok(json!({}))
        }
        Command::SetStatus { workspace, icon } => {
            let workspace = workspace.or_else(|| {
                mux.with_state(|state| state.workspaces.get(state.active_workspace).map(|ws| ws.id))
            });
            let workspace = workspace.ok_or_else(|| anyhow::anyhow!("no active workspace"))?;
            let icon = parse_workspace_icon(&icon)?;
            if !mux.set_workspace_icon(workspace, Some(icon)) {
                anyhow::bail!("unknown workspace {workspace}");
            }
            Ok(json!({}))
        }
        Command::WorkspaceColor { name, color } => {
            let color = parse_workspace_color(&color)?;
            let workspace = mux.with_state(|state| {
                state.workspaces.iter().find(|ws| ws.name == name).map(|ws| ws.id)
            });
            let workspace = match workspace {
                Some(id) => id,
                None => {
                    mux.new_workspace(Some(name), None)?;
                    mux.with_state(|state| state.workspaces.last().unwrap().id)
                }
            };
            mux.set_workspace_color(workspace, Some(color));
            Ok(json!({}))
        }
        Command::TriggerFlash { workspace, surface } => {
            if !mux.trigger_flash(workspace, surface) {
                anyhow::bail!("unknown workspace {workspace}");
            }
            Ok(json!({}))
        }
        Command::ResizeSurface { surface, cols, rows } => {
            mux.resize_surface(surface, cols, rows)?;
            Ok(json!({}))
        }
        Command::FocusPane { pane } => {
            if !mux.focus_pane(pane) {
                anyhow::bail!("unknown pane {pane}");
            }
            Ok(json!({}))
        }
        Command::ZoomPane { pane } => {
            let _ = mux.toggle_zoom(pane)?;
            let zoomed = mux.with_state(|s| {
                let target = pane.or_else(|| s.active_pane())?;
                let (wi, si) = s.screen_of(target)?;
                s.workspaces.get(wi)?.screens.get(si)?.zoomed
            });
            Ok(json!({ "zoomed": zoomed }))
        }
        Command::SelectTab { pane, index, delta } => {
            mux.select_tab(pane, index, delta);
            Ok(json!({}))
        }
        Command::SelectScreen { index, delta } => {
            mux.select_screen(index, delta);
            Ok(json!({}))
        }
        Command::SelectWorkspace { index, delta } => {
            mux.select_workspace(index, delta);
            Ok(json!({}))
        }
        Command::ScrollSurface { surface, delta } => {
            let surface = get_surface(mux, surface)?;
            require_pty(&surface)?;
            surface.scroll_delta(delta)?;
            Ok(json!({}))
        }
        Command::ReportAgent { surface, state, source, session, agent, message } => {
            get_surface(mux, surface)?;
            let state = crate::AgentState::parse(&state)
                .ok_or_else(|| anyhow::anyhow!("bad state {state:?}"))?;
            let source = crate::AgentStateSource::parse(source.as_deref().unwrap_or("socket"))
                .ok_or_else(|| anyhow::anyhow!("bad source {source:?}"))?;
            let report = mux
                .report_agent(surface, state, source, session, agent, message)
                .ok_or_else(|| anyhow::anyhow!("surface {surface} does not support agent state"))?;
            Ok(agent_report_json(surface, &report))
        }
        Command::ListAgents { surface, state } => {
            let state = state
                .map(|s| {
                    crate::AgentState::parse(&s).ok_or_else(|| anyhow::anyhow!("bad state {s:?}"))
                })
                .transpose()?;
            let agents = mux
                .list_agents(surface, state)
                .iter()
                .map(|(id, report)| agent_report_json(*id, report))
                .collect::<Vec<_>>();
            Ok(json!({ "agents": agents }))
        }
        Command::AgentRegister { surface, agent } => {
            let surface_ref = get_surface(mux, surface)?;
            if agent.is_empty() || agent.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ServerError::new(
                    "agent_name_invalid",
                    format!(
                        "agent name {agent:?} is invalid: names must be non-empty and not \
                         all digits (an all-digit name would be ambiguous with a surface \
                         id in the name-addressed agent verbs)"
                    ),
                )
                .into());
            }
            // Uniqueness is enforced server-side (scan the live
            // registry) so two concurrent `agent start` callers cannot
            // both win a name — a silent second registration would make
            // `resolve_agent_target` ambiguous for every later verb.
            for (id, report) in mux.list_agents(None, None) {
                if id != surface && report.agent.as_deref() == Some(agent.as_str()) {
                    return Err(ServerError::new(
                        "agent_name_taken",
                        format!(
                            "agent name {agent:?} is already registered to surface {id}; \
                             agent names must be unique per session — close that pane or \
                             pick another name"
                        ),
                    )
                    .into());
                }
            }
            // Idempotent re-registration (same surface, same name,
            // already at hook authority): return the current report
            // unchanged — no state_seq bump, so a waiter's
            // `--require-transition` cannot be satisfied by a re-register.
            if let Some(report) = surface_ref.agent_report() {
                if report.agent.as_deref() == Some(agent.as_str())
                    && report.source == crate::AgentStateSource::Hook
                {
                    return Ok(agent_report_json(surface, &report));
                }
            }
            // Register at HOOK authority, preserving whatever a racing
            // hook already reported (state/session/message); a fresh
            // pane has no report yet, so the state starts `unknown`.
            let (state, session, message) = match surface_ref.agent_report() {
                Some(report) => (report.state, report.session.clone(), report.message.clone()),
                None => (crate::AgentState::Unknown, None, None),
            };
            let report = mux
                .report_agent(
                    surface,
                    state,
                    crate::AgentStateSource::Hook,
                    session,
                    Some(agent.clone()),
                    message,
                )
                .ok_or_else(|| anyhow::anyhow!("surface {surface} does not support agent state"))?;
            Ok(agent_report_json(surface, &report))
        }
        Command::DetectAgent { surface } => {
            let detection = mux.detect_agent(surface)?;
            Ok(detection_json(surface, &detection))
        }
        Command::DetectAgents => {
            let detections = mux.detect_all_agents()?;
            let agents: serde_json::Map<String, Value> = detections
                .iter()
                .map(|(id, detection)| (id.to_string(), Value::String(detection.agent.clone())))
                .collect();
            // Issue #140 AC3: the additive per-surface detection records
            // (name/state/source/confidence/evidence). The legacy
            // `agents` name-map above is kept verbatim so existing
            // consumers (and `cli.rs`'s human printer) see an unchanged
            // shape.
            let records: serde_json::Map<String, Value> = detections
                .into_iter()
                .map(|(id, detection)| (id.to_string(), detection_json(id, &detection)))
                .collect();
            Ok(json!({ "agents": agents, "detections": records }))
        }
        Command::AgentPatternAdd { name, pattern, kind, confidence, case_insensitive } => {
            let kind = match kind.as_deref() {
                None | Some("screen") => crate::agent_detect::PatternKind::Screen,
                Some("process") => crate::agent_detect::PatternKind::Process,
                Some(other) => anyhow::bail!("bad kind {other:?} (want \"process\" or \"screen\")"),
            };
            let confidence = match confidence.as_deref() {
                None | Some("medium") => crate::agent_detect::Confidence::Medium,
                Some(other) => crate::agent_detect::Confidence::parse(other).ok_or_else(|| {
                    anyhow::anyhow!(
                        "bad confidence {other:?} (want \"high\", \"medium\", or \"low\")"
                    )
                })?,
            };
            let pattern = crate::agent_detect::AgentPattern {
                name,
                kind,
                pattern,
                confidence,
                case_insensitive: case_insensitive.unwrap_or(false),
            };
            mux.agent_pattern_add(pattern.clone())?;
            Ok(agent_pattern_json(&pattern))
        }
        Command::AgentPatternList => {
            let patterns =
                mux.agent_pattern_list()?.iter().map(agent_pattern_json).collect::<Vec<_>>();
            Ok(json!({ "patterns": patterns }))
        }
        Command::AgentPatternRemove { name } => {
            mux.agent_pattern_remove(&name)?;
            Ok(json!({}))
        }
        Command::PaneWorktreeCreate { pane, branch, label } => {
            let record = mux.pane_worktree_create(pane, &branch, label)?;
            Ok(json!({ "pane": pane, "branch": record.branch, "path": record.path }))
        }
        Command::PaneWorktreeList { pane } => {
            let worktrees =
                mux.pane_worktree_list(pane)?.iter().map(worktree_record_json).collect::<Vec<_>>();
            Ok(json!({ "worktrees": worktrees }))
        }
        Command::PaneWorktreeRemove { pane, branch } => {
            mux.pane_worktree_remove(pane, &branch)?;
            Ok(json!({}))
        }
        Command::AgentRead { target, source, lines, force } => {
            let surface_id = mux.resolve_agent_target(&target)?;
            let surface = get_surface(mux, surface_id)?;
            require_pty(&surface)?;
            // D2.2 busy guard: an agent mid-turn renders a moving target,
            // so the read is refused unless forced. `Working` ONLY — a
            // `Blocked` pane (approval dialog) is stable and legitimately
            // readable (mirror of `send`'s `agent_blocked` gate, which
            // gates `Blocked` only).
            if !force.unwrap_or(false) {
                let (state, source, _) = mux.effective_agent_state(&surface);
                if state == crate::AgentState::Working {
                    return Err(ServerError::new(
                        "agent_not_idle",
                        format!(
                            "surface {} has an agent mid-turn (effective state working via {source}); \
                             the read was refused to avoid a mid-turn snapshot. \
                             Wait for idle/done (wait-agent-status), or pass --force to read anyway.",
                            surface.id
                        ),
                    )
                    .into());
                }
            }
            let lines = lines.unwrap_or(40);
            // Herdr's visibility ladder (review F1): `visible` reads the
            // viewport rows only; `recent`/`recent-unwrapped` read a
            // bottom-anchored window that includes SCROLLBACK (the
            // unwrapped variant re-joins soft-wrapped rows).
            let text = match source.as_deref().unwrap_or("visible") {
                "visible" => surface.try_with_terminal(|t| t.plain_text_viewport(false))??,
                "recent" => surface.try_with_terminal(|t| t.plain_text_recent(lines, false))??,
                "recent-unwrapped" => {
                    surface.try_with_terminal(|t| t.plain_text_recent(lines, true))??
                }
                other => anyhow::bail!(
                    "bad source {other:?} (want \"visible\", \"recent\", or \"recent-unwrapped\")"
                ),
            };
            Ok(json!({ "surface": surface_id, "text": tail_lines(&text, lines) }))
        }
        Command::AgentSend { target, text, shell } => {
            let surface_id = mux.resolve_agent_target(&target)?;
            let surface = get_surface(mux, surface_id)?;
            require_pty(&surface)?;
            // Same write path as `send`, minus the CR: agent-send types
            // the text and leaves submitting to the caller (AC4).
            let mode = resolve_shell_mode(shell.as_deref(), surface.child_pid())?;
            let bytes = sanitise_text(mode, &text).into_bytes();
            surface.write_bytes(&bytes)?;
            Ok(json!({ "surface": surface_id }))
        }
        Command::AgentPrompt { target, text, force } => {
            let surface_id = mux.resolve_agent_target(&target)?;
            let surface = get_surface(mux, surface_id)?;
            require_pty(&surface)?;
            // The `send` blocked-send gate, verbatim: refuse to write
            // ANY bytes into a pane whose effective agent state is
            // `Blocked`, so an orchestrator cannot blow through an
            // approval dialog; `force` restores raw behaviour.
            // `agent-send` deliberately has NO gate — `agent-prompt` is
            // the gated, CR-submitting wrapper the `mtyx agent prompt`
            // noun maps to.
            if !force.unwrap_or(false) {
                let (state, source, _) = mux.effective_agent_state(&surface);
                if state == crate::AgentState::Blocked {
                    return Err(ServerError::new(
                        "agent_blocked",
                        format!(
                            "surface {} is blocked by an agent approval/dialog \
                             (effective state via {source}); no input was sent. \
                             Resolve the prompt in the pane, or pass --force to send anyway.",
                            surface.id
                        ),
                    )
                    .into());
                }
            }
            // Text verbatim (the target is an agent REPL, not a shell
            // line editor) + a literal CR to submit it.
            let mut bytes = text.into_bytes();
            bytes.push(b'\r');
            surface.write_bytes(&bytes)?;
            Ok(json!({ "surface": surface_id }))
        }
        Command::WaitAgentStatus { target, state, timeout_ms, require_transition } => {
            let wanted = validate_wait_request(&state, timeout_ms)?;
            let surface_id = mux.resolve_agent_target(&target)?;
            let surface = get_surface(mux, surface_id)?;
            require_pty(&surface)?;
            // Issue #93: when `require_transition` is set, the wait must
            // observe a strictly-newer report (a state change at/after
            // this call), not merely find the cached state already equal
            // to the target. Snapshot the sequence BEFORE subscribing so
            // a report racing in is still counted.
            let require_transition = require_transition.unwrap_or(false);
            let started_seq = surface.agent_state_seq();
            let accepts = |report: &crate::AgentReport| {
                report.state == wanted && (!require_transition || report.state_seq > started_seq)
            };
            // Subscribe BEFORE the immediate check so a report landing
            // between the two is still observed by the loop below (the
            // channel is unbounded, so `emit` never blocks the reporter).
            let events = mux.subscribe();
            let started = std::time::Instant::now();
            if let Some(report) = surface.agent_report() {
                if accepts(&report) {
                    return Ok(wait_agent_status_json(
                        &surface,
                        surface_id,
                        &report,
                        started.elapsed().as_millis() as u64,
                    ));
                }
            }
            if timeout_ms == 0 {
                anyhow::bail!("timeout waiting for agent status {state}");
            }
            let deadline = started + std::time::Duration::from_millis(timeout_ms);
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    anyhow::bail!("timeout waiting for agent status {state}");
                }
                match events.recv_timeout(remaining) {
                    Ok(MuxEvent::AgentStateChanged { surface: s, report, .. })
                        if s == surface_id && accepts(&report) =>
                    {
                        return Ok(wait_agent_status_json(
                            &surface,
                            surface_id,
                            &report,
                            started.elapsed().as_millis() as u64,
                        ));
                    }
                    // Review F2: the pane died mid-wait (agent crashed /
                    // surface closed). It can never reach the target
                    // state, so error now instead of parking until the
                    // deadline — the K3-orchestrator "wait for the agent
                    // to finish" case wants the fast failure.
                    Ok(MuxEvent::SurfaceExited(s)) if s == surface_id => {
                        anyhow::bail!(
                            "surface {surface_id} exited while waiting for agent status {state}"
                        );
                    }
                    Ok(_) => continue,
                    Err(_) => anyhow::bail!("timeout waiting for agent status {state}"),
                }
            }
        }
        Command::WaitReady { surface, timeout_ms } => {
            // Issue #85: read-only readiness poll. Everything here only
            // observes (terminal lock + /proc); no writes, no state
            // mutation, so it is safe alongside a live orchestrator.
            let timeout_ms = validate_wait_ready_timeout(timeout_ms)?;
            // A vanished surface (child exited and the pane was reaped) is
            // reported as `ready:false`, not an error: a health verb must
            // give an orchestrator a uniform "not ready" answer rather
            // than forcing it to distinguish an exit from a timeout. An
            // id that never existed reads the same way — acceptable for a
            // probe, and the caller owns the id it just spawned.
            let started = std::time::Instant::now();
            let mut last;
            loop {
                if let Some(surface_arc) = mux.surface(surface) {
                    require_pty(&surface_arc)?;
                    last = mux.surface_readiness(&surface_arc);
                    if last.is_ready() {
                        return Ok(wait_ready_json(
                            surface,
                            &last,
                            started.elapsed().as_millis() as u64,
                        ));
                    }
                } else {
                    // Surface removed: no prompt, no child.
                    last = crate::mux::SurfaceReadiness::default();
                }
                if std::time::Instant::now()
                    >= started + std::time::Duration::from_millis(timeout_ms)
                {
                    // Timeout is a successful RPC with `ready:false` (see
                    // the Command doc); the CLI turns that into exit 1.
                    return Ok(wait_ready_json(
                        surface,
                        &last,
                        started.elapsed().as_millis() as u64,
                    ));
                }
                // Poll cadence: fine-grained enough that a prompt landing
                // just after a check is seen promptly, coarse enough not
                // to spin a core re-reading /proc + the terminal.
                let remaining = (started + std::time::Duration::from_millis(timeout_ms))
                    .saturating_duration_since(std::time::Instant::now());
                std::thread::sleep(remaining.min(std::time::Duration::from_millis(25)));
            }
        }
        Command::RenameSession { new_name } => {
            // Issue #63. Scout-plan Q4 ordering: the socket rename is the
            // commit point (only it changes reachability), so the pid moves
            // FIRST — if that fails we bail before touching the socket and
            // nothing is committed. Partial failure is self-healing (Q4).
            //
            // Q4.1: validate (server is the security authority; the CLI also
            // pre-validates for defence in depth).
            validate_session_name(&new_name)?;

            let old_name = mux.session_name();
            let old_sock = mux.socket_path().ok_or_else(|| {
                anyhow::anyhow!("rename-session issued before the socket was bound")
            })?;
            let parent = old_sock
                .parent()
                .ok_or_else(|| anyhow::anyhow!("socket path has no parent directory"))?;
            let new_sock = parent.join(format!("{new_name}.sock"));
            let old_pid = pid_path(&old_sock);
            let new_pid = pid_path(&new_sock);

            // Q4.2: resolve + clear target. Refuse a LIVE target; clobber a
            // stale one (mirrors serve()'s stale-clear policy).
            if is_session_socket_live(&new_sock) {
                anyhow::bail!("session {new_name:?} already exists");
            }
            if new_sock.exists() {
                let _ = std::fs::remove_file(&new_sock);
            }
            if new_pid.exists() {
                let _ = std::fs::remove_file(&new_pid);
            }

            // Q4.3: rename the pid file first. If this fails, bail before the
            // socket rename commits — old state stays fully intact.
            std::fs::rename(&old_pid, &new_pid)
                .map_err(|e| anyhow::anyhow!("rename failed: {e}"))?;
            // Q4.4: rename the socket — the COMMIT point. From here the daemon
            // is reachable only at new_sock (the listener, bound to the inode,
            // keeps accepting there: see unix_socket_survives_rename). If this
            // rename fails (near-impossible: same FS, adjacent syscalls) we
            // undo the pid move above so the pre-rename fs state is exactly
            // restored (old.sock bound, old.pid present, no `new.*` artefacts).
            if let Err(e) = std::fs::rename(&old_sock, &new_sock) {
                let _ = std::fs::rename(&new_pid, &old_pid);
                return Err(anyhow::anyhow!("rename failed: {e}"));
            }

            // Q4.5: update state (logical name + canonical socket path).
            mux.set_session_name(new_name.clone());
            mux.set_socket_path(new_sock.clone());

            // Q4.6: best-effort reparent of the persisted snapshot. If we only
            // flipped Mux.session, the next write_snapshot would target the
            // new path while the old file orphaned, and restore_session on a
            // fresh `bar` start would find nothing (silent data loss across
            // rename+restart). Benign race with the debounced persist writer
            // (it reads Mux.session post-update, so at worst rewrites the new
            // file with the same tree).
            let old_snap = platform::session_snapshot_path(&old_name);
            let new_snap = platform::session_snapshot_path(&new_name);
            if old_snap.exists() {
                let _ = std::fs::remove_file(&new_snap);
                let _ = std::fs::rename(&old_snap, &new_snap);
            }

            // Q4.7/Q2: response. `pid` proves the same daemon keeps serving.
            Ok(json!({
                "session": new_name,
                "socket_path": new_sock,
                "pid": std::process::id(),
            }))
        }
        Command::LayoutExport { workspace } => {
            let index = resolve_workspace_index(mux, workspace.as_deref())?;
            let doc = mux.with_state(|s| crate::layout_doc::capture_workspace(s, index))?;
            Ok(serde_json::to_value(&doc)?)
        }
        Command::LayoutExportAll => {
            let files = mux.with_state(|s| -> anyhow::Result<Vec<Value>> {
                (0..s.workspaces.len())
                    .map(|i| {
                        let doc = crate::layout_doc::capture_workspace(s, i)?;
                        let filename = format!(
                            "{}.json",
                            crate::layout_doc::sanitize_filename(&s.workspaces[i].name)
                        );
                        Ok(json!({ "filename": filename, "document": doc }))
                    })
                    .collect()
            })?;
            Ok(json!({ "files": files }))
        }
        Command::LayoutApply { workspace, document } => {
            document.validate()?;
            let summary = mux.apply_layout(&workspace, &document)?;
            Ok(json!({
                "workspace": workspace,
                "workspace_id": summary.workspace_id,
                "panes": summary.panes,
                "surfaces": summary.surfaces,
            }))
        }
        Command::Subscribe { client, events, surfaces } => {
            // Issue #95: a subscribing client is an attached client; the
            // session is live from here, so an empty tree at shutdown means
            // the user really emptied it (and the snapshot may be removed).
            mux.mark_client_attached();
            let filter = SubscribeFilter::new(events, surfaces);
            // Issue #92: durable-notification replay. Subscribe BEFORE
            // snapshotting the unread set so a notification that fires
            // concurrently is either in the snapshot or arrives live —
            // never lost. The unread list uses the client's last-read
            // high-water mark, so a second attach after `notify-ack` sees
            // nothing. Replay is written on the SAME line stream as live
            // events, before the live forwarder thread starts, so the
            // client sees all replayed records (oldest first) strictly
            // before any live event: a live OSC notification can never
            // overtake a replayed older one.
            let events_rx = mux.subscribe();
            let replay: Vec<Value> = match client.as_deref() {
                Some(client) => mux
                    .unread_notifications(client, None)
                    .into_iter()
                    .map(notification_json)
                    .filter(|v| filter.matches_json(v))
                    .collect(),
                None => Vec::new(),
            };
            for value in &replay {
                if writer.send(value).is_err() {
                    return Ok(json!({}));
                }
            }
            let writer = writer.clone();
            std::thread::Builder::new().name("mux-events-out".into()).spawn(move || {
                while let Ok(event) = events_rx.recv() {
                    if !filter.matches_mux_event(&event) {
                        continue;
                    }
                    let value = mux_event_json(&event);
                    if writer.send(&value).is_err() {
                        break;
                    }
                }
            })?;
            Ok(json!({}))
        }
        Command::NotifyAck { surface, notification_id, client } => {
            // Issue #92: advance this client's read high-water mark. The
            // reply reports what was written so a caller can tell "acked N
            // panes" from "nothing to ack" without a second round-trip.
            let client = client.unwrap_or_default();
            let applied = mux.ack_notifications(&client, surface, notification_id);
            Ok(json!({
                "client": client,
                "acked": applied
                    .iter()
                    .map(|(surface, id)| json!({"surface": surface, "notification_id": id}))
                    .collect::<Vec<_>>(),
                "unread": mux.unread_notifications(&client, surface).len(),
            }))
        }
        Command::ListNotifications { client, surface, unread_only } => {
            let client = client.as_deref().unwrap_or("");
            let notifications = mux
                .list_notifications(client, surface, unread_only)
                .into_iter()
                .map(|(record, unread)| {
                    json!({
                        "id": record.id,
                        "surface": record.surface,
                        "title": record.title,
                        "body": record.body,
                        "timestamp_ms": record.timestamp_ms,
                        "unread": unread,
                    })
                })
                .collect::<Vec<_>>();
            Ok(json!({ "notifications": notifications }))
        }
        Command::AttachSurface { surface: surface_id } => {
            // Issue #95: a direct surface attach is an attached client too.
            mux.mark_client_attached();
            let surface = get_surface(mux, surface_id)?;
            if surface.kind() == SurfaceKind::Browser {
                let (state, frames) = surface.attach_frames()?;
                writer.send(&browser_state_json(surface_id, &state, true))?;
                let writer = writer.clone();
                std::thread::Builder::new().name("mux-attach-out".into()).spawn(move || {
                    while frames.notify.recv().is_ok() {
                        let update = std::mem::take(&mut *frames.slot.lock().unwrap());
                        if let Some(state) = update.state {
                            if writer.send(&browser_state_json(surface_id, &state, false)).is_err()
                            {
                                break;
                            }
                        }
                        if let Some(frame) = update.frame {
                            let value = json!({
                                "event": "frame",
                                "surface": surface_id,
                                "seq": frame.seq,
                                "width": frame.css_width,
                                "height": frame.css_height,
                                "data": frame.data_b64,
                            });
                            if writer.send(&value).is_err() {
                                break;
                            }
                        }
                    }
                    let _ = writer.send(&json!({"event": "detached", "surface": surface_id}));
                })?;
                return Ok(json!({}));
            }
            let attach = surface.attach_stream()?;
            writer.send(&json!({
                "event": "vt-state",
                "surface": surface_id,
                "cols": attach.cols,
                "rows": attach.rows,
                "data": base64::engine::general_purpose::STANDARD.encode(attach.replay),
            }))?;
            let writer = writer.clone();
            std::thread::Builder::new().name("mux-attach-out".into()).spawn(move || {
                while let Ok(frame) = attach.stream.recv() {
                    let value = match frame {
                        AttachFrame::Output(chunk) => json!({
                            "event": "output",
                            "surface": surface_id,
                            "data": base64::engine::general_purpose::STANDARD.encode(chunk),
                        }),
                        AttachFrame::Resized { cols, rows, replay } => json!({
                            "event": "resized",
                            "surface": surface_id,
                            "cols": cols,
                            "rows": rows,
                            "data": base64::engine::general_purpose::STANDARD.encode(replay),
                        }),
                    };
                    if writer.send(&value).is_err() {
                        break;
                    }
                }
                // Surface gone (or reader stopped): signal end of stream.
                let _ = writer.send(&json!({"event": "detached", "surface": surface_id}));
            })?;
            Ok(json!({}))
        }
    }
}

/// Outcome of the PR #127 audit check for [`Command::WriteBytes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteBytesAudit {
    /// Target surface is not in `AgentState::Blocked`, so no #93 gate
    /// was bypassed — stay silent on stderr.
    NotBypassed,
    /// Target surface is blocked and the caller presented
    /// `origin = "operator-hatch"` over a peer-credential-attested socket.
    Attested { uid: u32 },
    /// Target surface is blocked and the caller omitted/mismatched `origin`
    /// or peer credentials could not be attested.
    Unattested,
}

fn classify_write_bytes_audit(
    surface_blocked: bool,
    origin: Option<&str>,
    peer_uid: Option<u32>,
    daemon_uid: Option<u32>,
    transport_supports_peer_creds: bool,
) -> WriteBytesAudit {
    if !surface_blocked {
        return WriteBytesAudit::NotBypassed;
    }
    let attested_peer = peer_uid.filter(|uid| {
        matches!(
            platform::peer_auth_decision(Ok(*uid), daemon_uid, transport_supports_peer_creds),
            platform::PeerAuthDecision::Accept
        )
    });
    match (origin, attested_peer) {
        (Some("operator-hatch"), Some(uid)) => WriteBytesAudit::Attested { uid },
        _ => WriteBytesAudit::Unattested,
    }
}

/// Remove the socket file and pid file (call on clean shutdown).
pub fn cleanup(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(pid_path(path));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Foundation pin for `mtyx rename-session` (issue #63 L2, scout-plan
    /// Q1). On a bound `AF_UNIX` `SOCK_STREAM` listener, `rename(2)`
    /// reparents the dirent while the kernel keeps the listener bound to
    /// the inode. The listener therefore keeps accepting at the NEW path
    /// and the OLD path ceases to be connectable. The rename-session
    /// daemon mechanism relies on this — it never rebinds, it just
    /// `rename(2)`s the `.sock`. This test pins the kernel property so a
    /// future platform or libc quirk can't silently regress the whole
    /// feature.
    #[test]
    #[cfg(unix)] // pins rename(2) semantics on an AF_UNIX socket
    fn unix_socket_survives_rename() {
        use std::os::unix::net::{UnixListener, UnixStream};
        let stamp =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir =
            std::env::temp_dir().join(format!("mtyx-t0-rename-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("old.sock");
        let new = dir.join("new.sock");

        let listener = UnixListener::bind(&old).unwrap();
        std::fs::rename(&old, &new).unwrap();

        // The old dirent is gone -> connecting there must fail.
        assert!(
            UnixStream::connect(&old).is_err(),
            "old socket path should not be connectable after rename"
        );
        // The new dirent resolves to the same bound inode -> connectable.
        let client =
            UnixStream::connect(&new).expect("new socket path should be connectable after rename");
        // The listener (bound to the inode, not the dirent) still accepts
        // the connection that arrived at the new path.
        let (_accepted, _addr) =
            listener.accept().expect("listener must accept a connection after the rename");

        drop(client);
        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_session_name_table() {
        // Issue #63 L2 (scout-plan Q6/T12): names become filesystem paths
        // (`<name>.sock`/`<name>.pid`/`<name>.json`), so `/`, `\0`, control
        // chars, `.`, `..`, leading/trailing whitespace and overlong names
        // must be rejected; ordinary names (incl. unicode) accepted.
        for good in ["main", "foo-bar", "a_b", "café", "session.number"] {
            assert!(validate_session_name(good).is_ok(), "{good:?} should be a valid session name");
        }
        let overlong = "a".repeat(256);
        for bad in ["", "a/b", "a\\b", "..", ".", " foo", "foo ", "\0", "a\u{1}b", "\t", &overlong]
        {
            assert!(
                validate_session_name(bad).is_err(),
                "{bad:?} should be rejected as a session name"
            );
        }
    }

    #[test]
    fn workspace_color_accepts_hex_and_named_presets() {
        assert_eq!(parse_workspace_color("#1234ab").unwrap(), Rgb { r: 0x12, g: 0x34, b: 0xab });
        assert_eq!(parse_workspace_color("blue").unwrap(), Rgb { r: 0, g: 0, b: 255 });
        assert!(parse_workspace_color("ultraviolet").is_err());
    }

    #[test]
    fn wait_agent_status_validates_state_and_timeout_table() {
        // Issue #75: bad state strings and over-cap timeouts are
        // rejected before any blocking; 0 and the cap itself are legal.
        for good in ["idle", "working", "blocked", "done", "unknown"] {
            assert!(validate_wait_request(good, 1000).is_ok(), "{good} should be valid");
        }
        assert!(validate_wait_request("nonsense", 1000).is_err());
        assert!(validate_wait_request("idle", MAX_AGENT_WAIT_MS + 1).is_err());
        assert!(validate_wait_request("idle", MAX_AGENT_WAIT_MS).is_ok());
        assert!(validate_wait_request("idle", 0).is_ok());
    }

    #[test]
    fn peer_auth_denial_json_pins_the_exact_wire_shape() {
        // Issue #86: a foreign uid is denied with a structured response
        // that names the uid, carries `id` as null (unlike Response), and
        // is `ok:false`.
        let foreign = platform::PeerAuthDecision::RejectForeign { uid: 4242 };
        let denial = peer_auth_denial_json(&foreign).expect("foreign uid must deny");
        assert_eq!(denial["ok"], json!(false));
        assert!(denial["id"].is_null(), "id must be present and null");
        assert_eq!(denial["error"], json!("peer uid 4242 rejected"));

        // A lookup error also denies, but names no uid.
        let lookup = peer_auth_denial_json(&platform::PeerAuthDecision::RejectLookupError)
            .expect("lookup error must deny");
        assert_eq!(lookup["ok"], json!(false));
        assert_eq!(lookup["error"], json!("peer authentication failed"));

        // Accept and Unsupported write NO denial (Unsupported falls back
        // to the filesystem-permissions boundary).
        assert!(peer_auth_denial_json(&platform::PeerAuthDecision::Accept).is_none());
        assert!(peer_auth_denial_json(&platform::PeerAuthDecision::Unsupported).is_none());
    }

    #[test]
    fn wait_ready_validates_timeout_table() {
        // Issue #85: absent defaults, 0 and the cap are legal, over-cap
        // is rejected. Extracted so this is pinned without a live PTY.
        assert_eq!(validate_wait_ready_timeout(None).unwrap(), DEFAULT_WAIT_READY_MS);
        assert_eq!(validate_wait_ready_timeout(Some(0)).unwrap(), 0);
        assert_eq!(validate_wait_ready_timeout(Some(5000)).unwrap(), 5000);
        assert!(validate_wait_ready_timeout(Some(MAX_AGENT_WAIT_MS + 1)).is_err());
        assert_eq!(
            validate_wait_ready_timeout(Some(MAX_AGENT_WAIT_MS)).unwrap(),
            MAX_AGENT_WAIT_MS
        );
    }

    #[test]
    fn tail_lines_drops_trailing_blank_rows_and_tails() {
        // Issue #75 agent-read --lines: trailing blank rows (the VT plain
        // formatter can leave empty rows below the cursor) don't consume
        // the tail budget, and 0 yields empty.
        let screen = "cmd\nrow-a\nrow-b\nrow-c\n\n \n";
        assert_eq!(tail_lines(screen, 0), "");
        assert_eq!(tail_lines(screen, 1), "row-c");
        assert_eq!(tail_lines(screen, 2), "row-b\nrow-c");
        assert_eq!(tail_lines(screen, 10), "cmd\nrow-a\nrow-b\nrow-c");
        assert_eq!(tail_lines("", 5), "");
    }

    /// Issue #88: confirmed-send receipt timeout validation. Absent →
    /// the default; 0 and over-cap are rejected; 1 and the cap are legal.
    #[test]
    fn input_ack_timeout_validation_table() {
        assert_eq!(validate_input_ack_timeout(None).unwrap(), DEFAULT_INPUT_ACK_TIMEOUT_MS);
        assert_eq!(validate_input_ack_timeout(Some(1)).unwrap(), 1);
        assert_eq!(
            validate_input_ack_timeout(Some(MAX_INPUT_ACK_TIMEOUT_MS)).unwrap(),
            MAX_INPUT_ACK_TIMEOUT_MS
        );
        assert!(validate_input_ack_timeout(Some(0)).is_err());
        assert!(validate_input_ack_timeout(Some(MAX_INPUT_ACK_TIMEOUT_MS + 1)).is_err());
    }

    /// Issue #88: the CLIENT-side capability gate. A protocol-6 identify
    /// (no `capabilities` record) and even a protocol-7 identify without
    /// the record are refused with the structured
    /// `legacy_host_receipt_rejected` code — never a silent downgrade to
    /// fire-and-forget. A daemon advertising `input-ack` passes. (The
    /// end-to-end identify shape is pinned in tests/input_ack.rs.)
    #[test]
    fn legacy_host_receipt_rejected_by_capability_gate() {
        let legacy = json!({
            "app": "mtyx", "version": "0.0.0", "protocol": 6,
            "session": "main", "pid": 1,
        });
        let err = require_input_ack_capability(&legacy).unwrap_err();
        assert_eq!(err.code, "legacy_host_receipt_rejected");
        let message = err.to_string();
        assert!(
            message.starts_with("legacy_host_receipt_rejected: daemon (protocol 6)"),
            "{message}"
        );
        assert!(message.contains("input-ACK capability"), "{message}");
        assert!(message.contains("--no-confirm"), "{message}");
        // The gate keys on the capability record, not the number: a v7
        // daemon that (hypothetically) omitted the record is still
        // refused, and a reply WITH the record passes.
        let no_record = json!({ "app": "mtyx", "protocol": 7 });
        assert_eq!(
            require_input_ack_capability(&no_record).unwrap_err().code,
            "legacy_host_receipt_rejected"
        );
        let capable =
            json!({ "app": "mtyx", "protocol": 7, "capabilities": { "input-ack": true } });
        assert!(require_input_ack_capability(&capable).is_ok());
        assert!(identify_has_input_ack(&capable));
    }

    #[test]
    fn send_shell_sanitisation_table() {
        // Issue #35: known shells reset the input buffer (leading \n) for
        // metacharacter-leading or quote-unbalanced text; raw passes through.
        assert_eq!(sanitise_text(ShellMode::Fish, "$ pwd\n"), "\n$ pwd\n");
        assert_eq!(sanitise_text(ShellMode::Bash, "$ pwd\n"), "\n$ pwd\n");
        assert_eq!(sanitise_text(ShellMode::Zsh, "! foo\n"), "\n! foo\n");
        assert_eq!(sanitise_text(ShellMode::Raw, "$ pwd\n"), "$ pwd\n");
        // `sh` is not in the issue's table: no transformation.
        assert_eq!(sanitise_text(ShellMode::Sh, "$ pwd\n"), "$ pwd\n");
        // nu: no special handling for a leading `$`, but unclosed quotes reset.
        assert_eq!(sanitise_text(ShellMode::Nu, "$ pwd\n"), "$ pwd\n");
        assert_eq!(sanitise_text(ShellMode::Nu, "echo 'oops\n"), "\necho 'oops\n");
        // Unclosed quotes reset for fish/bash/zsh too.
        assert_eq!(sanitise_text(ShellMode::Fish, "echo 'oops\n"), "\necho 'oops\n");
        // Balanced quotes / plain commands need no reset.
        assert_eq!(sanitise_text(ShellMode::Fish, "echo 'hi'\n"), "echo 'hi'\n");
        assert_eq!(sanitise_text(ShellMode::Fish, "ls -la\n"), "ls -la\n");
    }

    #[test]
    fn send_shell_auto_falls_back_to_raw_on_lookup_failure() {
        // No flag, a missing/bogus pid, and unmatched cmdlines all resolve
        // to raw (never an error); unknown names are a protocol error.
        assert_eq!(resolve_shell_mode(None, None).unwrap(), ShellMode::Raw);
        assert_eq!(resolve_shell_mode(Some("raw"), None).unwrap(), ShellMode::Raw);
        assert_eq!(resolve_shell_mode(Some("auto"), None).unwrap(), ShellMode::Raw);
        assert_eq!(detect_shell_from_child(None), ShellMode::Raw);
        assert_eq!(detect_shell_from_child(Some(u32::MAX)), ShellMode::Raw);
        assert!(resolve_shell_mode(Some("tcsh"), None).is_err());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn send_shell_auto_detects_shell_from_proc_cmdline() {
        use std::process::Command;
        use std::time::{Duration, Instant};
        // `sh -c 'while :; do sleep 1; done'` keeps sh as the direct child,
        // so /proc/<pid>/cmdline's argv[0] is the shell we should detect.
        let mut child =
            Command::new("/bin/sh").arg("-c").arg("while :; do sleep 1; done").spawn().unwrap();
        let pid = child.id();
        // Retry briefly in case we read /proc before the child's exec
        // lands (mirrors the wait-for-child pattern in process.rs tests).
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut detected = ShellMode::Raw;
        while Instant::now() < deadline {
            detected = detect_shell_from_child(Some(pid));
            if detected == ShellMode::Sh {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(detected, ShellMode::Sh);
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn workspace_icon_validates_names_and_unicode() {
        assert_eq!(parse_workspace_icon("robot").unwrap().as_str(), "🤖");
        assert_eq!(parse_workspace_icon("\\u{1f50d}").unwrap().as_str(), "🔍");
        assert!(parse_workspace_icon("bogus")
            .unwrap_err()
            .to_string()
            .contains("unknown workspace icon"));
    }

    // --- Per-pane git worktrees over the wire (issue #77) ---

    /// One request → one response over a fresh connection, skipping
    /// any pushed events (the shape `mtyx` CLI verbs speak).
    fn rpc(socket: &Path, request: Value) -> Value {
        let mut stream = transport::connect(socket).unwrap();
        let mut line = serde_json::to_string(&request).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).unwrap();
        let mut reader = BufReader::new(stream);
        let mut buf = String::new();
        loop {
            buf.clear();
            reader.read_line(&mut buf).unwrap();
            let value: Value = serde_json::from_str(&buf).unwrap();
            if value.get("event").is_some() {
                continue;
            }
            return value;
        }
    }

    /// A temp git repo with one commit (worktree ops need a HEAD).
    fn temp_git_repo(name: &str) -> PathBuf {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mtyx-srv-wt-{name}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let out = std::process::Command::new("git").arg("init").arg(&dir).output();
        if let Ok(out) = out {
            assert!(out.status.success(), "git init failed");
        }
        let out = std::process::Command::new("git")
            .args(["-c", "user.email=mtyx@test", "-c", "user.name=mtyx"])
            .args(["commit", "--allow-empty", "-m", "init"])
            .current_dir(&dir)
            .output();
        if let Ok(out) = out {
            assert!(out.status.success(), "git commit failed");
        }
        dir
    }

    #[test]
    fn pane_worktree_commands_round_trip_over_socket() {
        use crate::{Mux, SurfaceOptions};
        use std::sync::OnceLock;

        // One shared daemon, PTY-free (issue #215): no user shell or other
        // child is involved and nothing is written to the pane, so OSC 7
        // never fires and the pane cwd is the spawn cwd. That is exactly
        // what the worktree resolution uses.
        static MUX: OnceLock<Arc<Mux>> = OnceLock::new();
        let mux = MUX.get_or_init(|| {
            Mux::new("wt-wire", crate::PipeTransport::new().options(SurfaceOptions::default()))
        });
        let dir = temp_git_repo("wire");
        let sock = dir.join("wt.sock");
        serve(mux.clone(), Some(sock.clone())).unwrap();

        // Workspace + a tab parked in the repo so the pane has a cwd.
        let ws = rpc(&sock, json!({"cmd": "new-workspace", "id": 1}));
        assert_eq!(ws["ok"], json!(true), "new-workspace failed: {ws}");
        let surface = ws["data"]["surface"].as_u64().unwrap();
        let tree = rpc(&sock, json!({"cmd": "list-workspaces", "id": 2}));
        let pane = tree["data"]["workspaces"][0]["screens"][0]["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| {
                p["tabs"]
                    .as_array()
                    .is_some_and(|tabs| tabs.iter().any(|t| t["surface"].as_u64() == Some(surface)))
            })
            .expect("pane holding the workspace surface")
            .get("id")
            .and_then(Value::as_u64)
            .unwrap();
        let parked = rpc(
            &sock,
            json!({"cmd": "new-tab", "id": 3, "pane": pane, "cwd": dir.to_string_lossy()}),
        );
        assert_eq!(parked["ok"], json!(true), "new-tab failed: {parked}");

        // Create: AC1 — the worktree path comes back on JSON stdout.
        let created = rpc(
            &sock,
            json!({"cmd": "pane-worktree-create", "id": 4, "pane": pane, "branch": "feat-auth", "label": "auth"}),
        );
        assert_eq!(created["ok"], json!(true), "create failed: {created}");
        assert_eq!(created["data"]["pane"], json!(pane));
        assert_eq!(created["data"]["branch"], json!("feat-auth"));
        let path = created["data"]["path"].as_str().unwrap().to_string();
        assert!(Path::new(&path).is_dir(), "worktree {path} should exist");

        // List: AC2 — the record shape round-trips.
        let listed = rpc(&sock, json!({"cmd": "pane-worktree-list", "id": 5, "pane": pane}));
        assert_eq!(listed["ok"], json!(true), "list failed: {listed}");
        let worktrees = listed["data"]["worktrees"].as_array().unwrap();
        assert_eq!(worktrees.len(), 1);
        assert_eq!(worktrees[0]["branch"], json!("feat-auth"));
        assert_eq!(worktrees[0]["path"], json!(path));
        assert_eq!(worktrees[0]["label"], json!("auth"));
        assert!(worktrees[0]["created_at_ms"].as_u64().unwrap() > 0);

        // A create failure maps to ok:false with git's message (AC7).
        let failed = rpc(
            &sock,
            json!({"cmd": "pane-worktree-create", "id": 6, "pane": pane, "branch": "bad..name"}),
        );
        assert_eq!(failed["ok"], json!(false), "expected ok:false, got {failed}");
        assert!(
            failed["error"].as_str().unwrap().contains("not a valid branch name"),
            "git error should propagate: {failed}"
        );

        // Remove: AC3 — teardown drops the dir and the record.
        let removed = rpc(
            &sock,
            json!({"cmd": "pane-worktree-remove", "id": 7, "pane": pane, "branch": "feat-auth"}),
        );
        assert_eq!(removed["ok"], json!(true), "remove failed: {removed}");
        assert!(!Path::new(&path).exists(), "worktree dir should be gone");
        let listed = rpc(&sock, json!({"cmd": "pane-worktree-list", "id": 8, "pane": pane}));
        assert_eq!(listed["data"]["worktrees"].as_array().unwrap().len(), 0);

        // Unknown pane is ok:false, not a silent empty list.
        let unknown = rpc(&sock, json!({"cmd": "pane-worktree-list", "id": 9, "pane": 9999}));
        assert_eq!(unknown["ok"], json!(false));
        assert!(unknown["error"].as_str().unwrap().contains("unknown pane"));

        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_file(pid_path(&sock));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_command_deserialization_test() {
        let json = r#"{"cmd":"run","argv":["echo","hi"],"new_workspace":true}"#;
        let req: Request = serde_json::from_str(json).unwrap();
        match req.cmd {
            // Issue #211: the legacy (env-less) request stays valid and
            // deserialises to `None` — additive, no protocol bump.
            Command::Run { new_workspace, env, .. } => {
                assert_eq!(new_workspace, Some(true));
                assert!(env.is_none(), "absent env must default to None");
            }
            _ => panic!("wrong variant"),
        }

        // Issue #211: `env` is an optional string → string object on `run`.
        let json =
            r#"{"cmd":"run","argv":["echo","hi"],"env":{"FOO":"bar"},"new_workspace":true}"#;
        let req: Request = serde_json::from_str(json).unwrap();
        match req.cmd {
            Command::Run { env, .. } => {
                let env = env.expect("env must deserialize");
                assert_eq!(env.get("FOO").map(String::as_str), Some("bar"));
                assert_eq!(env.len(), 1);
            }
            _ => panic!("wrong variant"),
        }
    }

    /// Issue #86, and deliberately still true after #197: `dir_owned_by_us`
    /// is lstat-only, so it keeps the explicit-`--socket` branch from ever
    /// chmod'ing through a link. The default runtime dir is gated by
    /// `check_default_runtime_dir` instead (tests below).
    #[cfg(unix)]
    #[test]
    fn dir_owned_by_us_rejects_symlink() {
        let base = std::env::temp_dir()
            .join(format!("mtyx-srv-symlink-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let real_dir = base.join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        assert!(dir_owned_by_us(&real_dir));

        let link_dir = base.join("link");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        assert!(!dir_owned_by_us(&link_dir), "symlinked directory must not pass ownership check");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Issue #199: the other half of that split. `create_dir_all_tracked`
    /// follows links by design and reports honestly. A leaf that is a
    /// link to a directory is "already present" (`Ok(false)`: nothing was
    /// created, so no `created`-flag chmod is ever justified by it — the
    /// lstat gates in `serve` decide what happens to it). A dangling link
    /// or a non-directory at the leaf fails closed (`EEXIST`) instead of
    /// being created through. A missing leaf under a symlinked ancestor is
    /// created in the resolved directory and reported as `Ok(true)`, and
    /// it is a real directory there — exactly what the `created` flag
    /// promises the bind path.
    #[cfg(unix)]
    #[test]
    fn create_dir_all_tracked_symlink_shapes() {
        let base = std::env::temp_dir().join(format!("mtyx-srv-199-cdat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let real = base.join("real");
        std::fs::create_dir_all(&real).unwrap();

        // Link to an existing directory: present, not created, still a link.
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(
            !create_dir_all_tracked(&link).unwrap(),
            "a link to an existing directory is present, not created"
        );
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());

        // Dangling link: the kernel's mkdir refuses (EEXIST) rather than
        // creating anything at the link's target.
        let dangling = base.join("dangling");
        std::os::unix::fs::symlink(base.join("missing"), &dangling).unwrap();
        let err = create_dir_all_tracked(&dangling).expect_err("a dangling link must fail closed");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(!base.join("missing").exists(), "nothing may be created through the link");

        // Non-directory at the leaf: the same refusal.
        let file = base.join("file");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(
            create_dir_all_tracked(&file).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );

        // Missing leaf under a symlinked ancestor: created in the
        // resolved directory, and a real directory there.
        let nested = link.join("mtyx-uid");
        assert!(create_dir_all_tracked(&nested).unwrap(), "a missing leaf is created");
        let meta = std::fs::symlink_metadata(&nested).unwrap();
        assert!(meta.is_dir() && !meta.file_type().is_symlink(), "a real directory, not a link");
        assert!(real.join("mtyx-uid").is_dir(), "created in the resolved directory");
        assert!(
            !create_dir_all_tracked(&nested).unwrap(),
            "and is merely present on the second call"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Issue #197: a uid guaranteed not to be this process's, so a test
    /// can pose as "the daemon runs as someone else" without root. Wraps
    /// for `uid_t::MAX`.
    #[cfg(unix)]
    fn some_other_uid() -> u32 {
        unsafe { libc::getuid() }.wrapping_add(1)
    }

    /// Issue #197 fixture: `<tmp>/mtyx-srv-197-<tag>-<pid>/` holding
    /// `real/` (a directory this user owns) and `link -> real`. Returns
    /// `(base, real, link)`; the caller removes `base`.
    #[cfg(unix)]
    fn symlinked_runtime_dir(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("mtyx-srv-197-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let real = base.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        (base, real, link)
    }

    /// Issue #197: a plain (non-symlink) default runtime dir this user
    /// owns keeps the pre-#197 behaviour — bind, nothing to resolve.
    #[cfg(unix)]
    #[test]
    fn default_runtime_dir_plain_owned_dir_needs_no_resolution() {
        let me = unsafe { libc::getuid() };
        let (base, real, _link) = symlinked_runtime_dir("plain");
        assert_eq!(check_default_runtime_dir(&real, me).unwrap(), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Issue #197 case 1: the default runtime dir is a symlink to a
    /// directory this user owns → the gate lets the daemon bind and hands
    /// back the resolved target so the caller can name it. A chain of
    /// links resolves all the way to the real directory.
    #[cfg(unix)]
    #[test]
    fn default_runtime_dir_symlink_to_owned_target_is_followed() {
        let me = unsafe { libc::getuid() };
        let (base, real, link) = symlinked_runtime_dir("owned");
        let real = real.canonicalize().unwrap();

        assert_eq!(check_default_runtime_dir(&link, me).unwrap(), Some(real.clone()));

        // link -> link2 -> real: the target named is the real directory,
        // not the intermediate link.
        let link2 = base.join("link2");
        std::os::unix::fs::symlink(&link, &link2).unwrap();
        assert_eq!(check_default_runtime_dir(&link2, me).unwrap(), Some(real));

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Issue #197 case 2: a symlink whose target is NOT owned by the
    /// daemon's user is still refused, and the refusal names the resolved
    /// target — a link is never followed out of the user's space silently.
    #[cfg(unix)]
    #[test]
    fn default_runtime_dir_symlink_to_foreign_target_is_refused_naming_target() {
        let (base, real, link) = symlinked_runtime_dir("foreign-link");
        let real = real.canonicalize().unwrap();
        let err = check_default_runtime_dir(&link, some_other_uid())
            .expect_err("a link into someone else's directory must be refused");
        let msg = err.to_string();
        assert!(msg.contains(&link.display().to_string()), "must name the link: {msg}");
        assert!(msg.contains(&real.display().to_string()), "must name the resolved target: {msg}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Issue #197 case 3: a plain directory owned by another user is still
    /// refused, exactly as before #197 — and is not reported as a link.
    #[cfg(unix)]
    #[test]
    fn default_runtime_dir_foreign_owned_dir_is_refused() {
        let (base, real, _link) = symlinked_runtime_dir("foreign-dir");
        let err = check_default_runtime_dir(&real, some_other_uid())
            .expect_err("a directory owned by another user must be refused");
        let msg = err.to_string();
        assert!(msg.contains(&real.display().to_string()), "must name the directory: {msg}");
        assert!(!msg.contains("symlink"), "a plain directory is not a link: {msg}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Issue #197: a symlink that does not resolve (dangling) is refused
    /// outright — there is no directory to vouch for, so it is neither
    /// "owned" nor meaningfully "someone else's".
    #[cfg(unix)]
    #[test]
    fn default_runtime_dir_unresolvable_symlink_is_refused() {
        let base =
            std::env::temp_dir().join(format!("mtyx-srv-197-dangling-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let dangling = base.join("dangling");
        std::os::unix::fs::symlink(base.join("missing"), &dangling).unwrap();
        let me = unsafe { libc::getuid() };
        let err =
            check_default_runtime_dir(&dangling, me).expect_err("a dangling link must be refused");
        assert!(err.to_string().contains("cannot be resolved"), "unexpected refusal: {err}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Issue #197 end to end: with `$XDG_RUNTIME_DIR/mtyx-<uid>` a symlink
    /// to a directory this user owns, the daemon BINDS. Before #197 this
    /// exact layout bailed with "... or is a symlink; refusing to bind".
    /// The 0700 lands on the resolved target (`restrict_permissions`
    /// refuses the link, which stays a link), and the socket is reachable
    /// through the link — the path every client computes.
    #[cfg(unix)]
    #[test]
    fn serve_binds_default_runtime_dir_symlinked_to_owned_target() {
        use crate::{Mux, PipeTransport, SurfaceOptions};
        use std::os::unix::fs::PermissionsExt;
        use std::sync::OnceLock;

        let base = std::env::temp_dir().join(format!("mtyx-srv-197-serve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let real = base.join("real");
        std::fs::create_dir_all(&real).unwrap();
        // Not 0700 to start with, so the restrict below is observable.
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();

        // PTY-free (issue #215): no workspace is ever created, so nothing
        // is spawned and the daemon only ever answers `identify`.
        static MUX: OnceLock<Arc<Mux>> = OnceLock::new();
        let mux = MUX.get_or_init(|| {
            Mux::new("issue197", PipeTransport::new().options(SurfaceOptions::default()))
        });

        // The default runtime dir is read from the env on every call; no
        // other lib test consults it, and the env is restored below
        // BEFORE any assertion so a panic cannot leak it to sibling tests.
        let prev = std::env::var_os("XDG_RUNTIME_DIR");
        std::env::set_var("XDG_RUNTIME_DIR", &base);
        let runtime_dir = platform::runtime_dir();
        let linked = std::os::unix::fs::symlink(&real, &runtime_dir);
        let bound = match linked {
            Ok(()) => serve(mux.clone(), None),
            Err(e) => Err(anyhow::anyhow!("symlink fixture failed: {}", e)),
        };
        match prev {
            Some(v) => std::env::set_var("XDG_RUNTIME_DIR", v),
            None => std::env::remove_var("XDG_RUNTIME_DIR"),
        }

        let sock = bound.expect("daemon must bind a symlinked default runtime dir");
        assert_eq!(sock, runtime_dir.join("issue197.sock"));
        assert!(real.join("issue197.sock").exists(), "socket must live in the resolved target");
        assert!(
            std::fs::symlink_metadata(&runtime_dir).unwrap().file_type().is_symlink(),
            "the runtime dir must stay a symlink"
        );
        let mode = std::fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "0700 must land on the resolved target");

        // The client path: connect through the link.
        let ident = rpc(&sock, json!({"id": 1, "cmd": "identify"}));
        assert_eq!(ident["ok"], json!(true), "identify through the symlinked dir: {ident}");

        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_file(pid_path(&sock));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Issue #197 AC3: the explicit `--socket` branch is untouched. For a
    /// socket in a symlinked directory it still warns, leaves the
    /// permissions alone (no 0700 on the target) and binds — exactly as
    /// before the fix.
    #[cfg(unix)]
    #[test]
    fn serve_explicit_socket_under_symlinked_dir_leaves_permissions_alone() {
        use crate::{Mux, PipeTransport, SurfaceOptions};
        use std::os::unix::fs::PermissionsExt;
        use std::sync::OnceLock;

        let (base, real, link) = symlinked_runtime_dir("explicit");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        static MUX: OnceLock<Arc<Mux>> = OnceLock::new();
        let mux = MUX.get_or_init(|| {
            Mux::new("issue197-explicit", PipeTransport::new().options(SurfaceOptions::default()))
        });

        let sock = link.join("explicit.sock");
        serve(mux.clone(), Some(sock.clone()))
            .expect("an explicit socket under a symlinked dir must bind");
        assert!(real.join("explicit.sock").exists(), "socket must live in the target");
        let mode = std::fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "an explicit path must not chmod the target");

        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_file(pid_path(&sock));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn write_bytes_audit_silent_when_surface_not_blocked() {
        assert_eq!(
            classify_write_bytes_audit(false, None, None, Some(501), true),
            WriteBytesAudit::NotBypassed
        );
        assert_eq!(
            classify_write_bytes_audit(false, Some("operator-hatch"), Some(501), Some(501), true),
            WriteBytesAudit::NotBypassed
        );
        assert_eq!(
            classify_write_bytes_audit(false, Some("operator-hatch"), None, None, false),
            WriteBytesAudit::NotBypassed
        );
    }

    #[test]
    fn write_bytes_audit_attested_operator_hatch_on_blocked_surface() {
        assert_eq!(
            classify_write_bytes_audit(true, Some("operator-hatch"), Some(501), Some(501), true),
            WriteBytesAudit::Attested { uid: 501 }
        );
        // Root peer is also accepted by peer_auth_decision.
        assert_eq!(
            classify_write_bytes_audit(true, Some("operator-hatch"), Some(0), Some(501), true),
            WriteBytesAudit::Attested { uid: 0 }
        );
    }

    #[test]
    fn write_bytes_audit_unattested_on_blocked_surface() {
        // Missing origin.
        assert_eq!(
            classify_write_bytes_audit(true, None, Some(501), Some(501), true),
            WriteBytesAudit::Unattested
        );
        // Unknown origin.
        assert_eq!(
            classify_write_bytes_audit(true, Some("other"), Some(501), Some(501), true),
            WriteBytesAudit::Unattested
        );
        // Foreign uid cannot attest even if claiming operator-hatch.
        assert_eq!(
            classify_write_bytes_audit(true, Some("operator-hatch"), Some(999), Some(501), true),
            WriteBytesAudit::Unattested
        );
        // Transport without peer creds cannot attest.
        assert_eq!(
            classify_write_bytes_audit(true, Some("operator-hatch"), Some(501), Some(501), false),
            WriteBytesAudit::Unattested
        );
        // Missing peer uid cannot attest.
        assert_eq!(
            classify_write_bytes_audit(true, Some("operator-hatch"), None, Some(501), true),
            WriteBytesAudit::Unattested
        );
    }

    /// Issue #213: `window_title_osc` writes OSC 0 and OSC 2, BEL
    /// terminated, and strips C0/DEL controls from the title.
    #[test]
    fn window_title_osc_uses_osc_0_and_2_and_strips_controls() {
        assert_eq!(window_title_osc("hello").as_slice(), b"\x1b]0;hello\x07\x1b]2;hello\x07");
        assert_eq!(
            window_title_osc("a\x1bb\x07c").as_slice(),
            b"\x1b]0;a b c\x07\x1b]2;a b c\x07"
        );
    }

    #[test]
    fn mux_event_filter_key_matches_serialized_json_for_every_variant() {
        use crate::{AgentReport, AgentState, AgentStateSource};
        let events = vec![
            MuxEvent::SurfaceOutput(1),
            MuxEvent::SurfaceResized { surface: 2, cols: 80, rows: 24 },
            MuxEvent::SurfaceExited(3),
            MuxEvent::TitleChanged(4),
            MuxEvent::Bell(5),
            MuxEvent::Flash { workspace: 1, surface: Some(6) },
            MuxEvent::Flash { workspace: 1, surface: None },
            MuxEvent::Status("ok".into()),
            MuxEvent::ConfigReloadRequested,
            MuxEvent::WindowTitleRequested("hi".into()),
            MuxEvent::ScrollChanged { surface: 7, offset: 3, at_bottom: false },
            MuxEvent::TreeChanged,
            MuxEvent::Empty,
            MuxEvent::AgentStateChanged {
                surface: 8,
                previous: Some(AgentState::Working),
                report: AgentReport {
                    state: AgentState::Blocked,
                    source: AgentStateSource::Hook,
                    session: None,
                    agent: Some("claude".into()),
                    message: None,
                    updated_at_ms: 42,
                    state_seq: 1,
                },
            },
            MuxEvent::OscNotification { surface: 9, title: "t".into(), body: "b".into() },
            MuxEvent::ClipboardStore { surface: 10, text: "hello".into() },
        ];
        for ev in events {
            let value = mux_event_json(&ev);
            let (name, surface) = mux_event_filter_key(&ev);
            assert_eq!(value.get("event").and_then(Value::as_str), Some(name), "for {ev:?}");
            assert_eq!(value.get("surface").and_then(Value::as_u64), surface, "for {ev:?}");
        }
    }

    #[test]
    fn subscribe_filter_semantics() {
        let unfiltered = SubscribeFilter::new(None, None);
        assert!(unfiltered.matches_mux_event(&MuxEvent::TreeChanged));
        assert!(unfiltered.matches_mux_event(&MuxEvent::Bell(1)));
        assert!(unfiltered.matches_json(&json!({"event": "notification", "surface": 1})));

        let by_event = SubscribeFilter::new(Some(vec!["bell".into(), "tree-changed".into()]), None);
        assert!(by_event.matches_mux_event(&MuxEvent::Bell(1)));
        assert!(by_event.matches_mux_event(&MuxEvent::TreeChanged));
        assert!(!by_event.matches_mux_event(&MuxEvent::TitleChanged(1)));
        assert!(!by_event.matches_json(&json!({"event": "notification", "surface": 1})));

        let by_surface = SubscribeFilter::new(None, Some(vec![10, 20]));
        assert!(by_surface.matches_mux_event(&MuxEvent::Bell(10)));
        assert!(!by_surface.matches_mux_event(&MuxEvent::Bell(30)));
        assert!(by_surface.matches_mux_event(&MuxEvent::Flash { workspace: 1, surface: Some(20) }));
        assert!(!by_surface.matches_mux_event(&MuxEvent::Flash { workspace: 1, surface: None }));
        assert!(!by_surface.matches_mux_event(&MuxEvent::TreeChanged));
        assert!(by_surface.matches_json(&json!({"event": "notification", "surface": 10})));
        assert!(!by_surface.matches_json(&json!({"event": "notification", "surface": 30})));

        let combined = SubscribeFilter::new(
            Some(vec!["bell".into(), "notification".into()]),
            Some(vec![10]),
        );
        assert!(combined.matches_mux_event(&MuxEvent::Bell(10)));
        assert!(!combined.matches_mux_event(&MuxEvent::Bell(20)));
        assert!(!combined.matches_mux_event(&MuxEvent::TitleChanged(10)));
        assert!(!combined.matches_mux_event(&MuxEvent::TreeChanged));
        assert!(combined.matches_json(&json!({"event": "notification", "surface": 10})));
        assert!(!combined.matches_json(&json!({"event": "notification", "surface": 20})));

        let empty_events = SubscribeFilter::new(Some(vec![]), None);
        assert!(!empty_events.matches_mux_event(&MuxEvent::Bell(1)));
        assert!(!empty_events.matches_mux_event(&MuxEvent::TreeChanged));

        let empty_surfaces = SubscribeFilter::new(None, Some(vec![]));
        assert!(!empty_surfaces.matches_mux_event(&MuxEvent::Bell(1)));
        assert!(!empty_surfaces.matches_mux_event(&MuxEvent::TreeChanged));
    }
}
