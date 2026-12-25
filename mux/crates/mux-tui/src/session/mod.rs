//! Frontend-facing session abstraction.
//!
//! The TUI runs against either an in-process mux (`Session::Local`) or a
//! remote one over the control socket (`Session::Remote`). Remote
//! surfaces are mirrored locally: the server sends a VT replay of each
//! surface's state followed by the live pty stream, and the client feeds
//! both into its own mux-vt terminal. Rendering, key encoding, and mode
//! queries then work identically in both cases.

mod daemon;
mod reattach;
mod remote;
pub(crate) mod tree;

pub(crate) use daemon::ensure_session_daemon;
pub(crate) use reattach::{connect_with_retry, plan_swap_recovery, SwapRecovery};

use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::sync::Arc;

use mux_vt::{RenderState, Terminal};
use mux_core::{
    BrowserFrame, BrowserStatus, DefaultColors, Mux, MuxEvent, PaneId, ScreenId, SplitDir, Surface,
    SurfaceId, SurfaceKind, WorkspaceId,
};
use serde_json::json;

pub use remote::{RemoteSession, RemoteSurface};
pub use tree::{parse_tree, TreeView};

/// A durable notification record returned by [`Session::list_notifications`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationItem {
    pub id: u64,
    pub surface: SurfaceId,
    pub title: String,
    pub body: String,
    pub timestamp_ms: u64,
    pub unread: bool,
}

pub enum Session {
    /// In-process mux. Interactive `mtyx` always attaches to a daemon
    /// (issue #107), so this variant is only constructed in unit tests.
    #[allow(dead_code)]
    Local(Arc<Mux>),
    Remote(Arc<RemoteSession>),
}

/// Attach optional cols/rows fields to a remote command.
fn with_size(mut cmd: serde_json::Value, size: Option<(u16, u16)>) -> serde_json::Value {
    if let Some((cols, rows)) = size {
        cmd["cols"] = json!(cols);
        cmd["rows"] = json!(rows);
    }
    cmd
}

pub(crate) fn resize_action(
    desired: (u16, u16),
    asserted: Option<(u16, u16)>,
    server: (u16, u16),
    user_interaction: bool,
) -> bool {
    if user_interaction {
        desired != server
    } else {
        asserted != Some(desired)
    }
}

#[derive(Clone)]
pub enum SurfaceHandle {
    Local(Arc<Surface>),
    Remote(Arc<RemoteSurface>, Arc<RemoteSession>),
    RemoteBrowserUnsupported,
}

impl Session {
    /// Make sure the session has at least one workspace to show. `size`
    /// is the expected content size of the first pane, when known.
    pub fn ensure_initial(&self, size: Option<(u16, u16)>) -> anyhow::Result<()> {
        match self {
            Session::Local(mux) => {
                mux.new_workspace(None, size)?;
                Ok(())
            }
            Session::Remote(remote) => {
                if remote.tree()?.workspaces.is_empty() {
                    remote.request(with_size(json!({"cmd": "new-workspace"}), size))?;
                }
                Ok(())
            }
        }
    }

    pub fn events(&self) -> Receiver<MuxEvent> {
        match self {
            Session::Local(mux) => mux.subscribe(),
            Session::Remote(remote) => remote.subscribe(),
        }
    }

    pub fn set_default_colors(&self, colors: DefaultColors) -> anyhow::Result<()> {
        match self {
            Session::Local(mux) => {
                mux.set_default_colors(colors);
                Ok(())
            }
            Session::Remote(remote) => remote.set_default_colors(colors),
        }
    }

    /// Issue #213: apply a freshly loaded config to the live session.
    /// Only a local session owns the daemon's surface options; a remote
    /// session's daemon reloads its own config when it sees the event.
    pub fn apply_config(&self, config: &crate::config::Config) {
        if let Session::Local(mux) = self {
            mux.update_surface_options(|options| {
                crate::config::apply_browser_to_surface_options(config, options);
            });
        }
    }

    pub fn tree(&self) -> TreeView {
        match self {
            Session::Local(mux) => mux.with_state(tree::tree_from_state),
            Session::Remote(remote) => remote.tree().unwrap_or_default(),
        }
    }

    pub fn surface(&self, id: SurfaceId) -> Option<SurfaceHandle> {
        self.surface_sized(id, None)
    }

    /// Return a handle only when `id` is already locally available (always
    /// `Some` for an existing local surface; only already-attached mirrors
    /// for a remote session, so layout passes do not eagerly attach hidden
    /// background tabs before the first frame).
    pub fn existing_surface(&self, id: SurfaceId) -> Option<SurfaceHandle> {
        match self {
            Session::Local(mux) => mux.surface(id).map(SurfaceHandle::Local),
            Session::Remote(remote) => remote
                .existing_surface(id)
                .map(|surface| SurfaceHandle::Remote(surface, remote.clone())),
        }
    }

    /// Like [`Session::surface`], but passes the render size for remote
    /// mirrors created on first use (the server surface is resized before
    /// the attach replay, so the replay arrives at final geometry).
    pub fn surface_sized(&self, id: SurfaceId, size: Option<(u16, u16)>) -> Option<SurfaceHandle> {
        match self {
            Session::Local(mux) => mux.surface(id).map(SurfaceHandle::Local),
            Session::Remote(remote) => {
                if remote.surface_kind(id) == SurfaceKind::Browser {
                    if remote.supports_browser_attach() {
                        remote
                            .ensure_surface(id, size)
                            .map(|surface| SurfaceHandle::Remote(surface, remote.clone()))
                    } else {
                        Some(SurfaceHandle::RemoteBrowserUnsupported)
                    }
                } else {
                    remote
                        .ensure_surface(id, size)
                        .map(|surface| SurfaceHandle::Remote(surface, remote.clone()))
                }
            }
        }
    }

    pub fn new_tab(&self, pane: Option<PaneId>, size: Option<(u16, u16)>) -> anyhow::Result<()> {
        match self {
            Session::Local(mux) => mux.new_tab(pane, None, size).map(|_| ()),
            Session::Remote(remote) => {
                remote.request(with_size(json!({"cmd": "new-tab", "pane": pane}), size)).map(|_| ())
            }
        }
    }

    pub fn new_browser_tab(
        &self,
        url: String,
        pane: Option<PaneId>,
        size: Option<(u16, u16)>,
    ) -> anyhow::Result<()> {
        match self {
            Session::Local(mux) => mux.new_browser_tab(url, pane, size).map(|_| ()),
            Session::Remote(remote) => {
                if !remote.supports_browser_attach() {
                    anyhow::bail!("browser panes are not supported over attach yet");
                }
                remote
                    .request(with_size(
                        json!({"cmd": "new-browser-tab", "url": url, "pane": pane}),
                        size,
                    ))
                    .map(|_| ())
            }
        }
    }

    pub fn set_cell_pixel_size(&self, width_px: u16, height_px: u16) {
        match self {
            Session::Local(mux) => mux.set_cell_pixel_size(width_px, height_px),
            Session::Remote(remote) => remote.set_cell_pixel_size(width_px, height_px),
        }
    }

    pub fn new_workspace(&self, size: Option<(u16, u16)>) -> anyhow::Result<()> {
        match self {
            Session::Local(mux) => mux.new_workspace(None, size).map(|_| ()),
            Session::Remote(remote) => {
                remote.request(with_size(json!({"cmd": "new-workspace"}), size)).map(|_| ())
            }
        }
    }

    /// New screen in the active workspace.
    pub fn new_screen(&self, size: Option<(u16, u16)>) -> anyhow::Result<()> {
        match self {
            Session::Local(mux) => mux.new_screen(None, size).map(|_| ()),
            Session::Remote(remote) => {
                remote.request(with_size(json!({"cmd": "new-screen"}), size)).map(|_| ())
            }
        }
    }

    pub fn close_screen(&self, screen: ScreenId) {
        match self {
            Session::Local(mux) => {
                mux.close_screen(screen);
            }
            Session::Remote(remote) => {
                let _ = remote.request(json!({"cmd": "close-screen", "screen": screen}));
            }
        }
    }

    pub fn rename_screen(&self, screen: ScreenId, name: String) {
        match self {
            Session::Local(mux) => {
                mux.rename_screen(screen, name);
            }
            Session::Remote(remote) => {
                let _ =
                    remote.request(json!({"cmd": "rename-screen", "screen": screen, "name": name}));
            }
        }
    }

    pub fn select_screen(&self, index: Option<usize>, delta: Option<isize>) {
        match self {
            Session::Local(mux) => mux.select_screen(index, delta),
            Session::Remote(remote) => {
                let _ =
                    remote.request(json!({"cmd": "select-screen", "index": index, "delta": delta}));
            }
        }
    }

    pub fn split(
        &self,
        pane: PaneId,
        dir: SplitDir,
        size: Option<(u16, u16)>,
    ) -> anyhow::Result<()> {
        match self {
            Session::Local(mux) => mux.split(pane, dir, size).map(|_| ()),
            Session::Remote(remote) => {
                let dir = match dir {
                    SplitDir::Right => "right",
                    SplitDir::Down => "down",
                };
                remote
                    .request(with_size(json!({"cmd": "split", "pane": pane, "dir": dir}), size))
                    .map(|_| ())
            }
        }
    }

    pub fn set_ratio(&self, pane: PaneId, dir: SplitDir, ratio: f32) {
        match self {
            Session::Local(mux) => {
                mux.set_ratio(pane, dir, ratio);
            }
            Session::Remote(remote) => {
                let dir = match dir {
                    SplitDir::Right => "right",
                    SplitDir::Down => "down",
                };
                let _ = remote
                    .request(json!({"cmd": "set-ratio", "pane": pane, "dir": dir, "ratio": ratio}));
            }
        }
    }

    pub fn close_surface(&self, surface: SurfaceId) {
        match self {
            Session::Local(mux) => mux.close_surface(surface),
            Session::Remote(remote) => {
                let _ = remote.request(json!({"cmd": "close-surface", "surface": surface}));
            }
        }
    }

    pub fn close_pane(&self, pane: PaneId) {
        match self {
            Session::Local(mux) => mux.close_pane(pane),
            Session::Remote(remote) => {
                let _ = remote.request(json!({"cmd": "close-pane", "pane": pane}));
            }
        }
    }

    pub fn close_workspace(&self, workspace: WorkspaceId) {
        match self {
            Session::Local(mux) => {
                mux.close_workspace(workspace);
            }
            Session::Remote(remote) => {
                let _ = remote.request(json!({"cmd": "close-workspace", "workspace": workspace}));
            }
        }
    }

    pub fn rename_surface(&self, surface: SurfaceId, name: String) {
        match self {
            Session::Local(mux) => {
                mux.rename_surface(surface, name);
            }
            Session::Remote(remote) => {
                let _ = remote
                    .request(json!({"cmd": "rename-surface", "surface": surface, "name": name}));
            }
        }
    }

    pub fn rename_workspace(&self, workspace: WorkspaceId, name: String) {
        match self {
            Session::Local(mux) => {
                mux.rename_workspace(workspace, name);
            }
            Session::Remote(remote) => {
                let _ = remote.request(
                    json!({"cmd": "rename-workspace", "workspace": workspace, "name": name}),
                );
            }
        }
    }

    /// Drop the local mirror of an exited surface. The server (local mux
    /// or remote session) reaps its own tree.
    pub fn forget_surface(&self, surface: SurfaceId) {
        if let Session::Remote(remote) = self {
            remote.drop_surface(surface);
        }
    }

    /// The control-socket path this session is bound to, or `None` for a
    /// local session that has not yet been served. Exposed so the
    /// session-manager overlay can tag its own `[current]` row by
    /// comparing sockets (issue #63 L3).
    pub fn socket_path(&self) -> Option<std::path::PathBuf> {
        match self {
            Session::Local(mux) => mux.socket_path(),
            Session::Remote(remote) => Some(remote.socket_path()),
        }
    }

    pub fn focus_pane(&self, pane: PaneId) {
        match self {
            Session::Local(mux) => {
                mux.focus_pane(pane);
            }
            Session::Remote(remote) => {
                let _ = remote.request(json!({"cmd": "focus-pane", "pane": pane}));
            }
        }
    }

    pub fn toggle_zoom(&self, pane: Option<PaneId>) {
        match self {
            Session::Local(mux) => {
                let _ = mux.toggle_zoom(pane);
            }
            Session::Remote(remote) => {
                let _ = remote.request(json!({"cmd": "zoom-pane", "pane": pane}));
            }
        }
    }

    pub fn select_tab(&self, pane: Option<PaneId>, index: Option<usize>, delta: Option<isize>) {
        match self {
            Session::Local(mux) => mux.select_tab(pane, index, delta),
            Session::Remote(remote) => {
                let _ = remote.request(
                    json!({"cmd": "select-tab", "pane": pane, "index": index, "delta": delta}),
                );
            }
        }
    }

    pub fn select_workspace(&self, index: Option<usize>, delta: Option<isize>) {
        match self {
            Session::Local(mux) => mux.select_workspace(index, delta),
            Session::Remote(remote) => {
                let _ = remote
                    .request(json!({"cmd": "select-workspace", "index": index, "delta": delta}));
            }
        }
    }

    pub fn move_tab(&self, surface: SurfaceId, pane: PaneId, index: usize) {
        match self {
            Session::Local(mux) => {
                mux.move_tab(surface, pane, index);
            }
            Session::Remote(remote) => {
                let _ = remote.request(
                    json!({"cmd": "move-tab", "surface": surface, "pane": pane, "index": index}),
                );
            }
        }
    }

    pub fn move_workspace(&self, workspace: WorkspaceId, index: usize) {
        match self {
            Session::Local(mux) => {
                mux.move_workspace(workspace, index);
            }
            Session::Remote(remote) => {
                let _ = remote.request(
                    json!({"cmd": "move-workspace", "workspace": workspace, "index": index}),
                );
            }
        }
    }

    /// List durable notifications across all surfaces, ordered by `id`
    /// ascending. When `unread_only` is `true`, only notifications past the
    /// client's read mark are returned.
    pub fn list_notifications(&self, unread_only: bool) -> Vec<NotificationItem> {
        match self {
            Session::Local(mux) => {
                if unread_only {
                    mux.unread_notifications("", None)
                        .into_iter()
                        .map(|r| NotificationItem {
                            id: r.id,
                            surface: r.surface,
                            title: r.title,
                            body: r.body,
                            timestamp_ms: r.timestamp_ms,
                            unread: true,
                        })
                        .collect()
                } else {
                    mux.all_notifications()
                        .into_iter()
                        .map(|r| {
                            let mark = mux.client_read_mark("", r.surface).unwrap_or(0);
                            NotificationItem {
                                id: r.id,
                                surface: r.surface,
                                title: r.title,
                                body: r.body,
                                timestamp_ms: r.timestamp_ms,
                                unread: r.id > mark,
                            }
                        })
                        .collect()
                }
            }
            Session::Remote(remote) => remote.list_notifications(unread_only),
        }
    }

    /// Mark durable notifications read for this client. Passing `surface: None`
    /// applies to every surface; passing `notification_id: None` advances to
    /// each surface's latest stored id.
    pub fn ack_notification(
        &self,
        surface: Option<SurfaceId>,
        notification_id: Option<u64>,
    ) {
        match self {
            Session::Local(mux) => {
                mux.ack_notifications("", surface, notification_id);
            }
            Session::Remote(remote) => {
                remote.ack_notification(surface, notification_id);
            }
        }
    }

    /// Clear a finished `Done` agent state back to `Idle` once the operator
    /// interacts with the pane (e.g. starts typing the next prompt).
    pub fn clear_done_state(&self, surface: SurfaceId) {
        match self {
            Session::Local(mux) => {
                let _ = mux.report_agent(
                    surface,
                    mux_core::AgentState::Idle,
                    mux_core::AgentStateSource::Socket,
                    None,
                    None,
                    None,
                );
            }
            Session::Remote(remote) => remote.clear_done_state(surface),
        }
    }
}

impl SurfaceHandle {
    pub fn kind(&self) -> SurfaceKind {
        match self {
            SurfaceHandle::Local(surface) => surface.kind(),
            SurfaceHandle::Remote(surface, _) => surface.kind,
            SurfaceHandle::RemoteBrowserUnsupported => SurfaceKind::Browser,
        }
    }

    pub fn write_bytes(&self, bytes: &[u8]) {
        match self {
            SurfaceHandle::Local(surface) => {
                let _ = surface.write_bytes(bytes);
            }
            SurfaceHandle::Remote(surface, session) => {
                session.send_bytes(surface.id, bytes);
            }
            SurfaceHandle::RemoteBrowserUnsupported => {}
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let desired = (cols.max(1), rows.max(1));
        match self {
            SurfaceHandle::Local(surface) => {
                let _ = surface.resize(desired.0, desired.1);
            }
            SurfaceHandle::Remote(surface, session) => {
                if resize_action(desired, surface.asserted_size(), surface.server_size(), false) {
                    let _ = session.request(json!({
                        "cmd": "resize-surface",
                        "surface": surface.id,
                        "cols": desired.0,
                        "rows": desired.1,
                    }));
                    surface.set_asserted_size(desired);
                }
            }
            SurfaceHandle::RemoteBrowserUnsupported => {}
        }
    }

    pub fn reassert_size(&self, cols: u16, rows: u16) {
        let desired = (cols.max(1), rows.max(1));
        match self {
            SurfaceHandle::Local(surface) => {
                let _ = surface.resize(desired.0, desired.1);
            }
            SurfaceHandle::Remote(surface, session) => {
                if resize_action(desired, surface.asserted_size(), surface.server_size(), true) {
                    let _ = session.request(json!({
                        "cmd": "resize-surface",
                        "surface": surface.id,
                        "cols": desired.0,
                        "rows": desired.1,
                    }));
                }
                surface.set_asserted_size(desired);
            }
            SurfaceHandle::RemoteBrowserUnsupported => {}
        }
    }

    pub fn take_dirty(&self) -> bool {
        match self {
            SurfaceHandle::Local(surface) => surface.take_dirty(),
            SurfaceHandle::Remote(surface, _) => surface.dirty.swap(false, Ordering::AcqRel),
            SurfaceHandle::RemoteBrowserUnsupported => false,
        }
    }

    pub fn snapshot(&self, rs: &mut RenderState) -> mux_vt::Result<()> {
        match self {
            SurfaceHandle::Local(surface) => surface.snapshot(rs),
            SurfaceHandle::Remote(surface, _) if surface.kind == SurfaceKind::Pty => {
                rs.update(&mut surface.term.lock().unwrap())
            }
            SurfaceHandle::Remote(_, _) | SurfaceHandle::RemoteBrowserUnsupported => {
                Err(mux_vt::Error::InvalidValue)
            }
        }
    }

    /// Run `f` against the surface's terminal state (the mirror, for
    /// remote surfaces — modes and keyboard state replay there too).
    pub fn with_terminal<R>(&self, f: impl FnOnce(&mut Terminal) -> R) -> Option<R> {
        match self {
            SurfaceHandle::Local(surface) => surface.with_terminal(f),
            SurfaceHandle::Remote(surface, _) if surface.kind == SurfaceKind::Pty => {
                Some(f(&mut surface.term.lock().unwrap()))
            }
            SurfaceHandle::Remote(_, _) | SurfaceHandle::RemoteBrowserUnsupported => None,
        }
    }

    /// Issue #213: scroll a PTY surface by `delta` rows through the
    /// surface handle so a local surface emits `scroll-changed`; returns
    /// `Some(moved)` when the handle is scrollable.
    pub fn scroll_delta(&self, delta: isize) -> Option<bool> {
        match self {
            SurfaceHandle::Local(surface) => {
                let before = surface
                    .with_terminal(|term| term.scrollbar().map(|sb| sb.offset))
                    .flatten()
                    .unwrap_or(0);
                surface.scroll_delta(delta).ok()?;
                let after = surface
                    .with_terminal(|term| term.scrollbar().map(|sb| sb.offset))
                    .flatten()
                    .unwrap_or(0);
                Some(before != after)
            }
            SurfaceHandle::Remote(surface, _) if surface.kind == SurfaceKind::Pty => {
                let mut term = surface.term.lock().unwrap();
                let before = term.scrollbar().map(|sb| sb.offset).unwrap_or(0);
                term.scroll_delta(delta);
                let after = term.scrollbar().map(|sb| sb.offset).unwrap_or(0);
                Some(before != after)
            }
            SurfaceHandle::Remote(_, _) | SurfaceHandle::RemoteBrowserUnsupported => None,
        }
    }

    /// Issue #213: snap a PTY surface's viewport to the live bottom
    /// through the surface handle (local surfaces emit `scroll-changed`).
    pub fn scroll_to_bottom(&self) -> Option<bool> {
        match self {
            SurfaceHandle::Local(surface) => {
                let before = surface
                    .with_terminal(|term| term.scrollbar().map(|sb| sb.offset))
                    .flatten()
                    .unwrap_or(0);
                surface.scroll_to_bottom().ok()?;
                let after = surface
                    .with_terminal(|term| term.scrollbar().map(|sb| sb.offset))
                    .flatten()
                    .unwrap_or(0);
                Some(before != after)
            }
            SurfaceHandle::Remote(surface, _) if surface.kind == SurfaceKind::Pty => {
                let mut term = surface.term.lock().unwrap();
                let before = term.scrollbar().map(|sb| sb.offset).unwrap_or(0);
                term.scroll_to_bottom();
                let after = term.scrollbar().map(|sb| sb.offset).unwrap_or(0);
                Some(before != after)
            }
            SurfaceHandle::Remote(_, _) | SurfaceHandle::RemoteBrowserUnsupported => None,
        }
    }

    pub fn browser_frame(&self) -> Option<BrowserFrame> {
        match self {
            SurfaceHandle::Local(surface) => surface.browser_frame(),
            SurfaceHandle::Remote(surface, _) if surface.kind == SurfaceKind::Browser => {
                surface.browser_frame()
            }
            SurfaceHandle::Remote(_, _) | SurfaceHandle::RemoteBrowserUnsupported => None,
        }
    }

    pub fn browser_url(&self) -> Option<String> {
        match self {
            SurfaceHandle::Local(surface) => surface.browser_url(),
            SurfaceHandle::Remote(surface, _) if surface.kind == SurfaceKind::Browser => {
                surface.browser_url()
            }
            SurfaceHandle::Remote(_, _) | SurfaceHandle::RemoteBrowserUnsupported => None,
        }
    }

    pub fn browser_status(&self) -> Option<BrowserStatus> {
        match self {
            SurfaceHandle::Local(surface) => surface.browser_status(),
            SurfaceHandle::Remote(surface, _) if surface.kind == SurfaceKind::Browser => {
                Some(surface.browser_status())
            }
            SurfaceHandle::Remote(_, _) | SurfaceHandle::RemoteBrowserUnsupported => None,
        }
    }

    pub fn browser_frames_stalled(&self) -> bool {
        match self {
            SurfaceHandle::Local(surface) => surface.browser_frames_stalled().unwrap_or(false),
            SurfaceHandle::Remote(surface, _) if surface.kind == SurfaceKind::Browser => {
                surface.browser_frames_stalled()
            }
            SurfaceHandle::Remote(_, _) | SurfaceHandle::RemoteBrowserUnsupported => false,
        }
    }

    pub fn browser_insert_text(&self, text: &str) -> anyhow::Result<()> {
        match self {
            SurfaceHandle::Local(surface) => surface.browser_insert_text(text),
            SurfaceHandle::Remote(surface, session) if surface.kind == SurfaceKind::Browser => {
                session
                    .request(
                        json!({"cmd": "browser-insert-text", "surface": surface.id, "text": text}),
                    )
                    .map(|_| ())
            }
            SurfaceHandle::Remote(_, _) => anyhow::bail!("PTY surface is not a browser surface"),
            SurfaceHandle::RemoteBrowserUnsupported => {
                anyhow::bail!("browser panes are not supported over attach yet")
            }
        }
    }

    pub fn browser_key_event(
        &self,
        event_type: &str,
        key: &str,
        code: &str,
        windows_virtual_key_code: u32,
        modifiers: u32,
        text: Option<&str>,
    ) -> anyhow::Result<()> {
        match self {
            SurfaceHandle::Local(surface) => surface.browser_key_event(
                event_type,
                key,
                code,
                windows_virtual_key_code,
                modifiers,
                text,
            ),
            SurfaceHandle::Remote(surface, session) if surface.kind == SurfaceKind::Browser => {
                let kind = match event_type {
                    "keyDown" => "down",
                    "keyUp" => "up",
                    _ => anyhow::bail!("bad browser key event type {event_type:?}"),
                };
                session
                    .request(json!({
                        "cmd": "browser-key",
                        "surface": surface.id,
                        "kind": kind,
                        "key": key,
                        "code": code,
                        "windows_virtual_key_code": windows_virtual_key_code,
                        "modifiers": modifiers,
                        "text": text,
                    }))
                    .map(|_| ())
            }
            SurfaceHandle::Remote(_, _) => anyhow::bail!("PTY surface is not a browser surface"),
            SurfaceHandle::RemoteBrowserUnsupported => {
                anyhow::bail!("browser panes are not supported over attach yet")
            }
        }
    }

    pub fn browser_mouse_event(
        &self,
        event_type: &str,
        x: f64,
        y: f64,
        button: Option<&str>,
        click_count: Option<u32>,
    ) -> anyhow::Result<()> {
        match self {
            SurfaceHandle::Local(surface) => {
                surface.browser_mouse_event(event_type, x, y, button, click_count)
            }
            SurfaceHandle::Remote(surface, session) if surface.kind == SurfaceKind::Browser => {
                let kind = match event_type {
                    "mousePressed" => "down",
                    "mouseReleased" => "up",
                    "mouseMoved" => "move",
                    _ => anyhow::bail!("bad browser mouse event type {event_type:?}"),
                };
                session
                    .request(json!({
                        "cmd": "browser-mouse",
                        "surface": surface.id,
                        "kind": kind,
                        "x_px": x,
                        "y_px": y,
                        "button": button,
                        "click_count": click_count,
                    }))
                    .map(|_| ())
            }
            SurfaceHandle::Remote(_, _) => anyhow::bail!("PTY surface is not a browser surface"),
            SurfaceHandle::RemoteBrowserUnsupported => {
                anyhow::bail!("browser panes are not supported over attach yet")
            }
        }
    }

    pub fn browser_wheel(&self, x: f64, y: f64, delta_y: f64) -> anyhow::Result<()> {
        match self {
            SurfaceHandle::Local(surface) => surface.browser_wheel(x, y, delta_y),
            SurfaceHandle::Remote(surface, session) if surface.kind == SurfaceKind::Browser => {
                session
                    .request(json!({
                        "cmd": "browser-wheel",
                        "surface": surface.id,
                        "x_px": x,
                        "y_px": y,
                        "delta_y_px": delta_y,
                    }))
                    .map(|_| ())
            }
            SurfaceHandle::Remote(_, _) => anyhow::bail!("PTY surface is not a browser surface"),
            SurfaceHandle::RemoteBrowserUnsupported => {
                anyhow::bail!("browser panes are not supported over attach yet")
            }
        }
    }

    pub fn browser_navigate(&self, url: &str) -> anyhow::Result<()> {
        match self {
            SurfaceHandle::Local(surface) => surface.browser_navigate(url),
            SurfaceHandle::Remote(surface, session) if surface.kind == SurfaceKind::Browser => {
                session
                    .request(json!({"cmd": "browser-navigate", "surface": surface.id, "url": url}))
                    .map(|_| ())
            }
            SurfaceHandle::Remote(_, _) => anyhow::bail!("PTY surface is not a browser surface"),
            SurfaceHandle::RemoteBrowserUnsupported => {
                anyhow::bail!("browser panes are not supported over attach yet")
            }
        }
    }

    pub fn browser_back(&self) -> anyhow::Result<()> {
        self.browser_nav_command("browser-back")
    }

    pub fn browser_forward(&self) -> anyhow::Result<()> {
        self.browser_nav_command("browser-forward")
    }

    pub fn browser_reload(&self) -> anyhow::Result<()> {
        self.browser_nav_command("browser-reload")
    }

    pub fn browser_activate(&self) -> anyhow::Result<()> {
        self.browser_nav_command("browser-activate")
    }

    fn browser_nav_command(&self, cmd: &str) -> anyhow::Result<()> {
        match self {
            SurfaceHandle::Local(surface) => match cmd {
                "browser-back" => surface.browser_back(),
                "browser-forward" => surface.browser_forward(),
                "browser-reload" => surface.browser_reload(),
                "browser-activate" => surface.browser_activate(),
                _ => unreachable!(),
            },
            SurfaceHandle::Remote(surface, session) if surface.kind == SurfaceKind::Browser => {
                session.request(json!({"cmd": cmd, "surface": surface.id})).map(|_| ())
            }
            SurfaceHandle::Remote(_, _) => anyhow::bail!("PTY surface is not a browser surface"),
            SurfaceHandle::RemoteBrowserUnsupported => {
                anyhow::bail!("browser panes are not supported over attach yet")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::resize_action;
    use super::Session;
    use mux_core::{Mux, SurfaceOptions};

    #[test]
    fn first_layout_after_attach_sends_ordered_resize() {
        let desired = (123, 65);
        let server = (80, 24);
        assert!(resize_action(desired, None, server, false));
    }

    #[test]
    fn already_sized_first_layout_does_not_send_redundant_resize() {
        let desired = (123, 65);
        assert!(!resize_action(desired, Some(desired), desired, false));
    }

    #[test]
    fn remote_resize_with_no_local_change_does_not_send() {
        let desired = (123, 65);
        let server = (341, 92);
        assert!(!resize_action(desired, Some(desired), server, false));
    }

    #[test]
    fn remote_resize_followed_by_user_interaction_sends() {
        let desired = (123, 65);
        let server = (341, 92);
        assert!(resize_action(desired, Some(desired), server, true));
    }

    #[test]
    fn steady_state_does_not_send() {
        let desired = (123, 65);
        assert!(!resize_action(desired, Some(desired), desired, false));
        assert!(!resize_action(desired, Some(desired), desired, true));
    }

    /// Issue #63 L3: `Session::socket_path` reports the live socket so the
    /// session-manager overlay can tag its own `[current]` row. A local
    /// session delegates to `Mux::socket_path`; a freshly-created mux (not
    /// yet served) reports `None`.
    #[test]
    fn local_session_reports_none_before_serve() {
        let mux = Mux::new("smgr-sock", SurfaceOptions::default());
        let unserved = Session::Local(mux);
        assert_eq!(unserved.socket_path(), None);
    }

    #[test]
    fn local_session_lists_and_acks_notifications() {
        let mux = Mux::new("notify-test", SurfaceOptions::default());
        let n1 = mux.record_notification(10, "Build".into(), "failed".into());
        let n2 = mux.record_notification(10, "Test".into(), "3 failed".into());
        let n3 = mux.record_notification(20, "Agent".into(), "needs approval".into());
        let session = Session::Local(mux);

        let unread = session.list_notifications(true);
        assert_eq!(unread.len(), 3);
        assert_eq!(unread[0].id, n1.id);
        assert_eq!(unread[1].id, n2.id);
        assert_eq!(unread[2].id, n3.id);
        assert!(unread.iter().all(|item| item.unread));

        // Ack only the first notification on surface 10.
        session.ack_notification(Some(10), Some(n1.id));
        let unread = session.list_notifications(true);
        assert_eq!(unread.iter().map(|i| i.id).collect::<Vec<_>>(), vec![n2.id, n3.id]);

        // Full list preserves read vs unread status.
        let all = session.list_notifications(false);
        assert_eq!(all.len(), 3);
        assert!(!all[0].unread);
        assert!(all[1].unread);
        assert!(all[2].unread);

        // Ack all notifications on surface 10.
        session.ack_notification(Some(10), None);
        let unread = session.list_notifications(true);
        assert_eq!(unread.iter().map(|i| i.id).collect::<Vec<_>>(), vec![n3.id]);

        // Ack all across all surfaces.
        session.ack_notification(None, None);
        assert!(session.list_notifications(true).is_empty());
        let all = session.list_notifications(false);
        assert_eq!(all.len(), 3);
        assert!(all.iter().all(|item| !item.unread));
    }
}
