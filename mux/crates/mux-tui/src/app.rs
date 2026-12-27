//! TUI event loop and tmux-like command handling.
//!
//! Runs against a [`Session`], which is either the in-process mux or a
//! remote session attached over the control socket. All state mutations
//! go through the session; the app only owns presentation state (render
//! snapshots, prefix arming, the current layout, hit map, selection, and
//! menu/prompt overlays).

use std::collections::HashMap;
use std::io::Write;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use mux_vt::{KeyEncoder, RenderState, Screen};
use mux_core::{
    layout_screen_with_zoom, split_for_pane_edge, split_sides, BrowserSource, BrowserStatus, MuxEvent,
    PaneId, Rect, SplitDir, SplitEdge, SurfaceId, SurfaceKind, WorkspaceId,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal as RatatuiTerminal;

use crate::browser_input::{BrowserInputDispatcher, BrowserInputEvent, BrowserInputKind};
use crate::config::{Action, Config, ScrollbarPosition};
use crate::git_info::GitInfoCache;
use crate::keys;
use crate::session::{NotificationItem, Session, SurfaceHandle, TreeView};
use crate::ui::graphics::GraphicPlacement;
use crate::ui::graphics_writer::GraphicsWriter;
use crate::ui::input::{InputEvent, TextInput};
use crate::ui::thumb_geometry;

pub enum AppEvent {
    Mux(MuxEvent),
    Input(Event),
    /// A session-manager workspace-preview worker finished (issue #63 L3).
    /// Carries the socket it fetched and the resulting column; the handler
    /// merges it into the overlay state and redraws. Sent from a worker
    /// thread so the UI thread never blocks on a socket read.
    SessionManagerUpdate {
        socket: std::path::PathBuf,
        column: crate::session_manager::WorkspaceColumn,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderAction {
    None,
    Graphics,
    Draw,
}

/// Outcome of `app::run` (issue #63 L3). `Done` is the normal exit; `Reattach`
/// asks the caller to tear down the TUI and re-attach to a different session
/// socket — the only clean way to switch the running TUI to another session,
/// since the App owns its `Session` and cannot hot-swap it in place. The
/// session-manager overlay sets this when the user picks another session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Done,
    Reattach(std::path::PathBuf),
}

impl RenderAction {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (RenderAction::Draw, _) | (_, RenderAction::Draw) => RenderAction::Draw,
            (RenderAction::Graphics, _) | (_, RenderAction::Graphics) => RenderAction::Graphics,
            (RenderAction::None, RenderAction::None) => RenderAction::None,
        }
    }
}

/// A clickable region of the current frame. The renderers rebuild the hit
/// map every draw, so hit-testing always matches what is on screen.
/// Left-click performs the action; right-click opens the matching context
/// menu where one exists (workspace rows, panes).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hit {
    /// Sidebar workspace entry.
    Workspace {
        index: usize,
        id: WorkspaceId,
    },
    NewWorkspace,
    /// Status-bar screen entry.
    ScreenEntry {
        index: usize,
        id: mux_core::ScreenId,
    },
    NewScreen,
    /// Pane tab-bar entry.
    Tab {
        pane: PaneId,
        index: usize,
    },
    NewTab {
        pane: PaneId,
    },
    /// A pane's scrollbar column (click/drag jumps the viewport).
    Scrollbar {
        surface: SurfaceId,
        track: Rect,
    },
    /// Sidebar right border.
    SidebarResize,
    /// Pane border resize handle.
    PaneResize {
        horizontal: Option<(PaneId, PaneEdge)>,
        vertical: Option<(PaneId, PaneEdge)>,
    },
    /// Scroll a pane's tab bar left/right (overflow arrows, wheel).
    TabScroll {
        pane: PaneId,
        delta: isize,
    },
    /// Status-bar fleet summary badge: opens the Attention Inbox.
    InboxBadge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneEdge {
    Left,
    Right,
    Top,
    Bottom,
}

/// One pane's screen real estate for the current frame. Every pane draws
/// a border box in its rect; the top border row doubles as the tab bar
/// and the scrollbar is either inside the box or on the right border.
/// `content` is the terminal area inside the box. Rects too small for a
/// box get `bar: None` and content = rect.
#[derive(Debug, Clone, Copy)]
pub struct PaneArea {
    pub pane: PaneId,
    pub surface: SurfaceId,
    pub rect: Rect,
    pub bar: Option<Rect>,
    pub omnibar: Option<Rect>,
    pub content: Rect,
    /// Scrollbar track (inside the box or on the right border).
    pub track: Option<Rect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmnibarHit {
    Back,
    Forward,
    Reload,
    Edit,
}

/// A context-menu entry: what activating it does (the label is derived).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    RenameWorkspace(WorkspaceId),
    CopyWorkspaceId(WorkspaceId),
    CloseWorkspace(WorkspaceId),
    RenameScreen(mux_core::ScreenId),
    CloseScreen(mux_core::ScreenId),
    BrowserBack(PaneId),
    BrowserForward(PaneId),
    BrowserReload(PaneId),
    BrowserEditUrl(PaneId),
    BrowserCopyUrl(PaneId),
    BrowserActivate(PaneId),
    CopySelection,
    Paste(PaneId),
    RenameTab(PaneId),
    CopyTabId(PaneId),
    CopyPaneId(PaneId),
    NewTab(PaneId),
    NewBrowserTab(PaneId),
    SplitRight(PaneId),
    SplitDown(PaneId),
    CloseTab(PaneId),
    ClosePane(PaneId),
}

impl MenuAction {
    pub fn label(&self) -> &'static str {
        match self {
            MenuAction::RenameWorkspace(_) => "Rename workspace",
            MenuAction::CopyWorkspaceId(_) => "Copy workspace id",
            MenuAction::CloseWorkspace(_) => "Close workspace",
            MenuAction::RenameScreen(_) => "Rename screen",
            MenuAction::CloseScreen(_) => "Close screen",
            MenuAction::BrowserBack(_) => "Back",
            MenuAction::BrowserForward(_) => "Forward",
            MenuAction::BrowserReload(_) => "Reload",
            MenuAction::BrowserEditUrl(_) => "Edit URL",
            MenuAction::BrowserCopyUrl(_) => "Copy URL",
            MenuAction::BrowserActivate(_) => "Show in Chrome",
            MenuAction::CopySelection => "Copy",
            MenuAction::Paste(_) => "Paste",
            MenuAction::RenameTab(_) => "Rename tab",
            MenuAction::CopyTabId(_) => "Copy tab id",
            MenuAction::CopyPaneId(_) => "Copy pane id",
            MenuAction::NewTab(_) => "New tab",
            MenuAction::NewBrowserTab(_) => "New browser tab",
            MenuAction::SplitRight(_) => "Split right",
            MenuAction::SplitDown(_) => "Split down",
            MenuAction::CloseTab(_) => "Close tab",
            MenuAction::ClosePane(_) => "Close pane",
        }
    }
}

/// Right-click context menu overlay. The rect includes the border chrome;
/// items get a one-cell padding column on each side inside that border
/// (no extra rows above/below), and the hover/selection highlight spans
/// the full inner row including those padding cells.
pub struct ContextMenu {
    pub items: Vec<MenuAction>,
    pub selected: usize,
    right_press: (u16, u16),
    right_drag_moved: bool,
    /// Where the menu is drawn (clamped to the screen by the renderer,
    /// which writes the final rect back for hit-testing).
    pub rect: Rect,
}

impl ContextMenu {
    /// Horizontal padding between the menu edge and the item labels.
    pub const PAD: u16 = 1;

    fn at(x: u16, y: u16, items: Vec<MenuAction>) -> Self {
        let label_w = items.iter().map(|i| i.label().len()).max().unwrap_or(0) as u16;
        // One space of inner padding either side of the label, plus the
        // one-cell padding column on each side, plus the border.
        let width = label_w + 2 + Self::PAD * 2 + 2;
        let height = items.len() as u16 + 2;
        ContextMenu {
            items,
            selected: 0,
            right_press: (x, y),
            right_drag_moved: false,
            rect: Rect { x: x.saturating_sub(1), y: y.saturating_sub(1), width, height },
        }
    }

    /// The item row at a screen cell. Border cells are dead chrome and
    /// never activate an item.
    pub fn item_at(&self, x: u16, y: u16) -> Option<usize> {
        if !self.rect.contains(x, y) {
            return None;
        }
        let right = self.rect.x + self.rect.width.saturating_sub(1);
        let bottom = self.rect.y + self.rect.height.saturating_sub(1);
        if x == self.rect.x || y == self.rect.y || x == right || y == bottom {
            return None;
        }
        let row = (y - self.rect.y - 1) as usize;
        (row < self.items.len()).then_some(row)
    }
}

/// What a committed rename prompt applies to.
#[derive(Debug, Clone, Copy)]
pub enum PromptTarget {
    Workspace(WorkspaceId),
    Screen(mux_core::ScreenId),
    Surface(SurfaceId),
}

/// Centered rename dialog: a text input with OK/Cancel buttons. The
/// renderer writes the final geometry back so mouse hit-testing (buttons,
/// dismiss-outside) matches what is drawn.
pub struct Prompt {
    pub label: &'static str,
    pub input: TextInput,
    pub target: PromptTarget,
    /// Dialog rect (set by the renderer each frame).
    pub rect: Rect,
    /// Input / button rects (set by the renderer each frame).
    pub input_rect: Rect,
    pub clear: Rect,
    pub ok: Rect,
    pub cancel: Rect,
}

#[derive(Debug, Clone)]
pub struct OmnibarState {
    pub pane: PaneId,
    pub surface: SurfaceId,
    pub input: TextInput,
    pub select_all: bool,
}

/// How long a manual flash pulse stays visible.
pub(crate) const FLASH_DURATION: Duration = Duration::from_millis(500);

/// Whether a flash that started `elapsed` ago is still within its visible
/// window. Takes the elapsed duration explicitly (rather than calling
/// `Instant::now()` itself) so it's unit-testable without real sleeps.
pub(crate) fn flash_active(elapsed: Duration) -> bool {
    elapsed < FLASH_DURATION
}

pub struct Toast {
    pub text: String,
    deadline: Instant,
    dismiss_on_key: bool,
}

#[derive(Debug, Clone, Copy)]
struct BrowserMouseDispatch {
    event_type: &'static str,
    button: Option<&'static str>,
    click_count: Option<u32>,
}

impl BrowserMouseDispatch {
    const fn new(
        event_type: &'static str,
        button: Option<&'static str>,
        click_count: Option<u32>,
    ) -> Self {
        Self { event_type, button, click_count }
    }
}

impl Prompt {
    fn new(label: &'static str, buffer: String, target: PromptTarget) -> Self {
        Prompt {
            label,
            input: TextInput::new(buffer),
            target,
            rect: Rect::default(),
            input_rect: Rect::default(),
            clear: Rect::default(),
            ok: Rect::default(),
            cancel: Rect::default(),
        }
    }
}

/// A text selection in one surface. Rows are absolute scrollback rows:
/// viewport row + scrollbar offset at capture time, so the selection
/// remains stable while the viewport scrolls.
#[derive(Debug, Clone, Copy)]
pub struct Selection {
    pub surface: SurfaceId,
    pub anchor: (u16, u64),
    pub head: (u16, u64),
}

impl Selection {
    /// Normalized (start, end) in row-major order, inclusive.
    pub fn range(&self) -> ((u16, u64), (u16, u64)) {
        let a = (self.anchor.1, self.anchor.0);
        let h = (self.head.1, self.head.0);
        if a <= h {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// Whether a viewport cell is inside the (linear) selection at the
    /// current scrollbar offset.
    pub fn contains_viewport(&self, x: u16, y: u16, offset: u64) -> bool {
        let y = offset + y as u64;
        let ((sx, sy), (ex, ey)) = self.range();
        if y < sy || y > ey {
            return false;
        }
        if sy == ey {
            return x >= sx && x <= ex;
        }
        if y == sy {
            return x >= sx;
        }
        if y == ey {
            return x <= ex;
        }
        true
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TabDragView {
    pub surface: SurfaceId,
    pub target: Option<(PaneId, usize)>,
}

/// Mouse drag in progress.
enum Drag {
    /// Left press on a tab chip; becomes `Tab` after moving cells.
    TabArm { surface: SurfaceId, at: (u16, u16) },
    /// Tab drag with the current drop target.
    Tab { surface: SurfaceId, target: Option<(PaneId, usize)> },
    /// Left press on a workspace entry; becomes `Workspace` after moving cells.
    WorkspaceArm { workspace: WorkspaceId, at: (u16, u16) },
    /// Workspace drag with the current insertion index.
    Workspace { workspace: WorkspaceId, target: Option<usize> },
    /// Text selection inside a pane's content rect.
    Select { content: Rect, auto_scroll: Option<i8>, col: u16 },
    /// Browser mouse drag inside a pane's content rect.
    Browser { surface: SurfaceId, content: Rect },
    /// Scrollbar thumb drag.
    Scrollbar { surface: SurfaceId, track: Rect, anchor_y: u16, anchor_offset: u64 },
    /// Sidebar width override drag.
    SidebarResize,
    /// Pane split resize drag.
    ResizeSplit { horizontal: Option<(PaneId, PaneEdge)>, vertical: Option<(PaneId, PaneEdge)> },
}

#[derive(Debug, Clone, Copy)]
pub struct ConsumptionWatch {
    pub surface: SurfaceId,
    pub deadline: Instant,
    pub output_seen: bool,
    pub hint_emitted: bool,
}

pub struct App {
    pub session: Session,
    pub config: Config,
    pub tree: TreeView,
    pub git_info: GitInfoCache,
    pub render_states: HashMap<SurfaceId, RenderState>,
    pub graphics_writer: Option<GraphicsWriter>,
    pub graphics_supported: bool,
    stdout_lock: Arc<Mutex<()>>,
    pub pane_areas: Vec<PaneArea>,
    pub prefix_armed: bool,
    /// Non-blocking foreground Answer dialog (`Ctrl-b a`).
    pub answer: Option<crate::answer::AnswerState>,
    pub mouse_capture: bool,
    pub internal_clipboard: Option<String>,
    pub consumption_watch: Option<ConsumptionWatch>,
    pub session_label: String,
    pub sidebar_visible: bool,
    /// Width of the sidebar in the current frame (0 when hidden).
    pub sidebar_width: u16,
    sidebar_width_override: Option<u16>,
    /// Pane region of the current frame (screen minus sidebar/status).
    pub content_area: Rect,
    /// Full terminal rect of the current frame (the area `ui::draw`
    /// renders into). Cached here so the finder click hit-test can map a
    /// screen-space click to a results row without re-reading the
    /// terminal between events.
    pub screen: Rect,
    /// Clickable regions of the current frame, rebuilt by the renderers.
    pub hits: Vec<(Rect, Hit)>,
    /// Per-pane tab-bar scroll offset (first visible tab index), for
    /// panes whose tabs overflow the bar. Presentation state only.
    pub tab_scroll: HashMap<PaneId, usize>,
    /// Last mouse position; tab-bar controls (+, ‹, ›) under it render
    /// a hover highlight.
    pub hover: Option<(u16, u16)>,
    pub menu: Option<ContextMenu>,
    pub prompt: Option<Prompt>,
    pub omnibar: Option<OmnibarState>,
    /// Fuzzy finder overlay (`leader G`). Open mutably borrows the tree
    /// to build its item list, so it holds no `Session` of its own.
    pub finder: Option<crate::finder::FinderState>,
    /// Session manager overlay (`leader S`, issue #63 L3).
    pub session_manager: Option<crate::session_manager::SessionManagerState>,
    /// Clone of the event-loop channel sender, so overlay handlers can
    /// spawn worker threads (e.g. the session-manager preview fetch) that
    /// report back via `AppEvent`.
    pub tx: Sender<AppEvent>,
    /// Key binding help overlay (`leader ?`), generated from the live keys.
    pub help: Option<crate::help::HelpState>,
    /// Attention & notification inbox overlay (`leader N`).
    pub inbox: Option<crate::inbox::InboxState>,
    pub toast: Option<Toast>,
    update_check: crate::update_check::UpdateCheckHandle,
    pub(crate) shake_frames: u8,
    /// Workspaces with an active manual flash pulse, keyed by when it
    /// started. Checked (and lazily expired) in the sidebar render and
    /// the event-loop poll timeout so the pulse disappears on its own.
    pub(crate) flashing: HashMap<WorkspaceId, Instant>,
    /// Identity of the last drawn workspace/screen/zoom/pane layout. When this
    /// changes (workspace switch, screen switch, tab switch, zoom, or split
    /// change), `draw_terminal` issues `terminal.clear()` inside a synchronized
    /// frame so Ratatui repaints all borders and cells with zero stale artifacts.
    last_view_key: Option<(
        WorkspaceId,
        mux_core::ScreenId,
        Option<PaneId>,
        Vec<(PaneId, SurfaceId, Rect)>,
    )>,
    /// Panes with an active border flash pulse (triggered by attention
    /// jumps or manual flashes), expired alongside `flashing`.
    pub(crate) flashing_panes: HashMap<PaneId, Instant>,
    /// Cached unread durable notifications from the daemon, refreshed on
    /// startup, notification arrival, and acks so `ui::draw` stays non-blocking.
    pub(crate) unread_notifications: Vec<NotificationItem>,
    pub selection: Option<Selection>,
    pub status_message: Option<String>,
    pub cell_pixels: (u16, u16),
    /// Whether the terminal pointer is currently the hand shape (over a
    /// clickable element); tracked to avoid re-emitting OSC 22.
    pointer_shape: bool,
    last_browser_hover: Option<(SurfaceId, u16, u16)>,
    /// Off-loop forwarder for browser input: CDP/socket round trips must
    /// never run on the event-loop thread (see `browser_input`).
    browser_input: BrowserInputDispatcher,
    drag: Option<Drag>,
    encoder: KeyEncoder,
    encode_buf: Vec<u8>,
    quit: bool,
}

/// Sidebar width for a terminal width: the configured width, hidden on
/// terminals too narrow to give panes room next to it.
fn sidebar_width_for(
    config: &Config,
    visible: bool,
    width: u16,
    override_width: Option<u16>,
) -> u16 {
    if !visible {
        return 0;
    }
    clamp_sidebar_width(config, width, override_width.unwrap_or(config.sidebar.width)).unwrap_or(0)
}

fn clamp_sidebar_width(config: &Config, terminal_width: u16, desired: u16) -> Option<u16> {
    let terminal_max = terminal_width.saturating_sub(40);
    let configured_max =
        if config.sidebar.max_width > 0 { config.sidebar.max_width } else { u16::MAX };
    let effective_max = terminal_max.min(configured_max);
    (effective_max >= 10).then_some(desired.clamp(10, effective_max))
}

fn sidebar_drag_width(config: &Config, content: Rect, sidebar_width: u16, x: u16) -> Option<u16> {
    let terminal_width = content.width.saturating_add(sidebar_width);
    clamp_sidebar_width(config, terminal_width, x.saturating_add(1))
}

fn content_size_for_rect(rect: Rect, scrollbar: ScrollbarPosition) -> Option<(u16, u16)> {
    let (_, _, content, _) = pane_parts_for_rect(rect, scrollbar, false);
    (content.width > 0 && content.height > 0).then_some((content.width, content.height))
}

fn cell_height_width_ratio(cell_pixels: (u16, u16)) -> u16 {
    let (width, height) = cell_pixels;
    if width == 0 || height == 0 {
        return 4;
    }
    ((height as f32 / width as f32).round() as u16).max(1)
}

fn zellij_smart_direction(content: Rect, ratio: u16) -> Option<SplitDir> {
    let rows = content.height as u32;
    let cols = content.width as u32;
    let ratio = ratio as u32;
    if rows.saturating_mul(ratio) > cols && rows > 20 {
        Some(SplitDir::Down)
    } else if cols > 60 {
        Some(SplitDir::Right)
    } else {
        None
    }
}

fn smart_split_target(
    areas: &[PaneArea],
    focused: Option<PaneId>,
    cell_pixels: (u16, u16),
) -> Option<(PaneId, SplitDir)> {
    let ratio = cell_height_width_ratio(cell_pixels);
    if let Some(area) = focused.and_then(|pane| areas.iter().find(|area| area.pane == pane)) {
        if let Some(dir) = zellij_smart_direction(area.content, ratio) {
            return Some((area.pane, dir));
        }
    }
    areas
        .iter()
        .filter_map(|area| {
            zellij_smart_direction(area.content, ratio).map(|dir| {
                let area_score = area.content.width as u32 * area.content.height as u32;
                (area_score, area.pane, dir)
            })
        })
        .max_by_key(|(area_score, _, _)| *area_score)
        .map(|(_, pane, dir)| (pane, dir))
}

fn browser_content_size_for_rect(rect: Rect, scrollbar: ScrollbarPosition) -> Option<(u16, u16)> {
    let (_, _, content, _) = pane_parts_for_rect(rect, scrollbar, true);
    (content.width > 0 && content.height > 0).then_some((content.width, content.height))
}

fn pane_parts_for_rect(
    rect: Rect,
    scrollbar: ScrollbarPosition,
    browser_omnibar: bool,
) -> (Option<Rect>, Option<Rect>, Rect, Option<Rect>) {
    let (bar, mut content, track) = if rect.width > 2 && rect.height > 2 {
        let reserved_cols = match scrollbar {
            ScrollbarPosition::Column => 3,
            ScrollbarPosition::Border => 2,
        };
        let right_border_x = rect.x + rect.width - 1;
        let track_x = match scrollbar {
            ScrollbarPosition::Column => right_border_x.saturating_sub(1),
            ScrollbarPosition::Border => right_border_x,
        };
        (
            Some(Rect { height: 1, ..rect }),
            Rect {
                x: rect.x + 1,
                y: rect.y + 1,
                width: rect.width.saturating_sub(reserved_cols).max(1),
                height: rect.height - 2,
            },
            Some(Rect { x: track_x, y: rect.y + 1, width: 1, height: rect.height - 2 }),
        )
    } else {
        (None, rect, None)
    };
    let omnibar = if browser_omnibar && content.height >= 2 {
        let row = Rect { height: 1, ..content };
        content.y = content.y.saturating_add(1);
        content.height = content.height.saturating_sub(1);
        Some(row)
    } else {
        None
    };
    (bar, omnibar, content, track)
}

/// Fetch the server's resolved presentation chrome for a thin-client
/// attach and rebuild a base `Config` from it (issue #40 blocker 1).
/// Returns `None` for a local session, or when the remote does not
/// expose a `get-resolved-config` verb / the fetch fails, so the caller
/// can fall back to the laptop's local `config::load()`. Browser and
/// scrollbar are not in the server payload; they stay at `Config`'s
/// defaults here and the server keeps the truth for them.
fn server_base_config(session: &Session) -> Option<crate::config::Config> {
    let remote = match session {
        Session::Remote(remote) => remote,
        Session::Local(_) => return None,
    };
    let data = remote.request(serde_json::json!({ "cmd": "get-resolved-config" })).ok()?;
    Some(crate::config::Config::from_server_chrome(&data))
}

pub fn run(
    session: Session,
    session_label: String,
    overlay: Option<crate::config::Overlay>,
    initial_status: Option<String>,
) -> anyhow::Result<RunOutcome> {
    // For a thin-client attach (issue #40 blocker 1) the local `Overlay`
    // must layer on top of the *server's* resolved config, not the
    // laptop's own `config::load()`. So a remote attach fetches the
    // server's resolved chrome via the `get-resolved-config` verb and
    // rebuilds a base `Config` from it; only if that fetch fails does it
    // fall back to the laptop's local config so the attach still degrades
    // rather than dying. A local (in-process) session still loads its own
    // `config::load()`, exactly as before.
    let mut config = match server_base_config(&session) {
        Some(base) => base,
        None => crate::config::load(),
    };
    if let Some(o) = overlay {
        o.apply(&mut config);
    }
    // First workspace before the terminal switches modes, so a spawn
    // failure prints a normal error. Spawn at the size the first pane
    // will actually render at (a post-spawn resize makes shells like zsh
    // repaint their prompt, leaving a reverse-video % artifact). The
    // pane's border box eats one cell on every side.
    let initial_size = crossterm::terminal::size().ok().map(|(w, h)| {
        let sidebar = sidebar_width_for(&config, true, w, None);
        let pane = Rect {
            x: sidebar,
            y: 0,
            width: w.saturating_sub(sidebar),
            height: h.saturating_sub(1), // status bar
        };
        content_size_for_rect(pane, config.scrollbar.position).unwrap_or((1, 1))
    });
    session.ensure_initial(initial_size)?;
    let encoder = KeyEncoder::new()?;
    let stdout_lock = Arc::new(Mutex::new(()));

    let (tx, rx) = channel::<AppEvent>();

    // Session events → app channel.
    let session_events = session.events();
    std::thread::Builder::new().name("mux-events".into()).spawn({
        let tx = tx.clone();
        move || {
            while let Ok(event) = session_events.recv() {
                if tx.send(AppEvent::Mux(event)).is_err() {
                    break;
                }
            }
        }
    })?;

    // Crossterm raw mode + terminal probes BEFORE EnterAlternateScreen so the
    // screen does not sit blank during startup queries, and before the input
    // reader starts so DA / window-size replies are not consumed as key input.
    enable_raw_mode()?;
    let cell_pixels = crate::ui::graphics::detect_cell_pixels(true);
    session.set_cell_pixel_size(cell_pixels.0, cell_pixels.1);
    let graphics_supported = crate::ui::graphics::probe_kitty_graphics();
    if let Err(e) = (|| -> anyhow::Result<()> {
        let _guard = stdout_lock.lock().unwrap();
        let mut stdout = std::io::stdout();
        stdout.execute(EnterAlternateScreen)?;
        stdout.execute(EnableMouseCapture)?;
        stdout.execute(EnableFocusChange)?;
        stdout.execute(EnableBracketedPaste)?;
        Ok(())
    })() {
        let _ = restore_terminal(Some(&stdout_lock));
        return Err(e);
    }

    // Crossterm input → app channel. Start this after startup terminal
    // probes so DA / window-size responses are not consumed as key input.
    std::thread::Builder::new().name("input".into()).spawn({
        let tx = tx.clone();
        move || {
            while let Ok(event) = crossterm::event::read() {
                if tx.send(AppEvent::Input(event)).is_err() {
                    break;
                }
            }
        }
    })?;
    // Restore the host terminal even if we panic mid-frame.
    let default_hook = std::panic::take_hook();
    let restore_lock = stdout_lock.clone();
    std::panic::set_hook(Box::new(move |info| {
        let _ = restore_terminal(Some(&restore_lock));
        default_hook(info);
    }));

    let backend = CrosstermBackend::new(std::io::stdout());
    let mut terminal = match RatatuiTerminal::new(backend) {
        Ok(terminal) => terminal,
        Err(e) => {
            let _ = restore_terminal(Some(&stdout_lock));
            return Err(e.into());
        }
    };
    let graphics_writer =
        if graphics_supported { Some(GraphicsWriter::spawn(stdout_lock.clone())?) } else { None };
    let update_check = crate::update_check::spawn(config.update_check);

    let mut app = App {
        session,
        config,
        tree: TreeView::default(),
        git_info: GitInfoCache::new(),
        render_states: HashMap::new(),
        graphics_writer,
        graphics_supported,
        stdout_lock: stdout_lock.clone(),
        pane_areas: Vec::new(),
        prefix_armed: false,
        answer: None,
        mouse_capture: true,
        internal_clipboard: None,
        consumption_watch: None,
        session_label,
        sidebar_visible: true,
        sidebar_width: 0,
        sidebar_width_override: None,
        content_area: Rect::default(),
        screen: Rect::default(),
        hits: Vec::new(),
        tab_scroll: HashMap::new(),
        hover: None,
        menu: None,
        prompt: None,
        omnibar: None,
        finder: None,
        session_manager: None,
        tx,
        help: None,
        inbox: None,
        toast: None,
        update_check,
        shake_frames: 0,
        flashing: HashMap::new(),
        flashing_panes: HashMap::new(),
        last_view_key: None,
        unread_notifications: Vec::new(),
        selection: None,
        status_message: initial_status,
        cell_pixels,
        pointer_shape: false,
        last_browser_hover: None,
        browser_input: BrowserInputDispatcher::spawn()?,
        drag: None,
        encoder,
        encode_buf: Vec::with_capacity(64),
        quit: false,
    };

    let result = app.event_loop(&mut terminal, rx);
    if let Some(writer) = app.graphics_writer.as_mut() {
        writer.shutdown(Duration::from_millis(200));
    }
    // If the session-manager overlay asked to switch sessions, drain its
    // pending reattach target before the App (and overlay state) drop.
    let reattach = app.session_manager.as_mut().and_then(|state| state.take_reattach_target());
    let _ = std::panic::take_hook();
    restore_terminal(Some(&stdout_lock))?;
    result?;
    Ok(match reattach {
        Some(socket) => RunOutcome::Reattach(socket),
        None => RunOutcome::Done,
    })
}

/// ANSI sequence to reset the mouse pointer shape (OSC 22) and explicitly
/// disable all DEC/xterm mouse-tracking private modes, including Mode 1003
/// (Any-Event mouse tracking, which emits `35;X;YM` motion events when no
/// button is pressed and is omitted by `crossterm::event::DisableMouseCapture`).
const TERMINAL_MOUSE_RESET_SEQ: &[u8] =
    b"\x1b]22;default\x07\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1015l\x1b[?1006l";

fn restore_terminal(stdout_lock: Option<&Arc<Mutex<()>>>) -> anyhow::Result<()> {
    let _guard = stdout_lock.map(|lock| lock.lock().unwrap());
    let mut stdout = std::io::stdout();
    // Reset the mouse pointer shape and explicitly extinguish all mouse
    // reporting modes (including 1003 any-event tracking).
    let _ = stdout.write_all(TERMINAL_MOUSE_RESET_SEQ);
    let _ = stdout.execute(DisableBracketedPaste);
    let _ = stdout.execute(DisableFocusChange);
    let _ = stdout.execute(DisableMouseCapture);
    let _ = stdout.execute(LeaveAlternateScreen);
    let _ = stdout.flush();
    disable_raw_mode()?;
    Ok(())
}

impl App {
    fn event_loop(
        &mut self,
        terminal: &mut RatatuiTerminal<CrosstermBackend<std::io::Stdout>>,
        rx: Receiver<AppEvent>,
    ) -> anyhow::Result<()> {
        // Initial layout + draw.
        self.refresh_unread_notifications();
        let size = terminal.size()?;
        self.sync_layout((size.width, size.height));
        self.draw_terminal(terminal)?;
        self.emit_graphics()?;

        while !self.quit && !crate::shutdown_requested() {
            // Block for the first event, then drain whatever queued so a
            // torrent of pty output coalesces into one frame.
            let timeout = if self.shake_frames > 0
                || self.selection_auto_scroll_active()
                || self.toast.is_some()
                || self.has_active_flash()
                || self.session_manager.is_some()
                || self.consumption_watch.is_some_and(|w| !w.hint_emitted && !w.output_seen)
            {
                Duration::from_millis(30)
            } else {
                Duration::from_millis(250)
            };
            let mut action = RenderAction::None;
            let first = match rx.recv_timeout(timeout) {
                Ok(event) => Some(event),
                Err(RecvTimeoutError::Timeout) => {
                    if self.shake_frames > 0 {
                        action = RenderAction::Draw;
                    }
                    if self.auto_scroll_selection_tick() {
                        action = action.merge(RenderAction::Draw);
                    }
                    if self.expire_toast() {
                        action = action.merge(RenderAction::Draw);
                    }
                    if self.expire_flashes() {
                        action = action.merge(RenderAction::Draw);
                    }
                    if self.check_consumption_watch() {
                        action = action.merge(RenderAction::Draw);
                    }
                    if let Some(banner) = self.update_check.poll() {
                        self.show_update_toast(banner);
                        action = action.merge(RenderAction::Draw);
                    }
                    None
                }
                Err(RecvTimeoutError::Disconnected) => break,
            };
            if let Some(event) = first {
                action = action.merge(self.handle(event)?);
            }
            for _ in 0..256 {
                match rx.try_recv() {
                    Ok(event) => action = action.merge(self.handle(event)?),
                    Err(_) => break,
                }
            }
            if self.quit {
                break;
            }
            if self.expire_toast() {
                action = action.merge(RenderAction::Draw);
            }
            if self.expire_flashes() {
                action = action.merge(RenderAction::Draw);
            }
            if self.check_consumption_watch() {
                action = action.merge(RenderAction::Draw);
            }
            if let Some(banner) = self.update_check.poll() {
                self.show_update_toast(banner);
                action = action.merge(RenderAction::Draw);
            }
            match action {
                RenderAction::Draw => {
                    let size = terminal.size()?;
                    self.sync_layout((size.width, size.height));
                    self.draw_terminal(terminal)?;
                    self.emit_graphics()?;
                }
                RenderAction::Graphics => {
                    self.emit_graphics()?;
                }
                RenderAction::None => {}
            }
        }
        Ok(())
    }

    fn current_view_key(
        &self,
    ) -> Option<(WorkspaceId, mux_core::ScreenId, Option<PaneId>, Vec<(PaneId, SurfaceId, Rect)>)>
    {
        let ws = self.tree.active_workspace()?;
        let screen = ws.active_screen_ref()?;
        let panes = self.pane_areas.iter().map(|a| (a.pane, a.surface, a.rect)).collect();
        Some((ws.id, screen.id, screen.zoomed, panes))
    }

    fn draw_terminal(
        &mut self,
        terminal: &mut RatatuiTerminal<CrosstermBackend<std::io::Stdout>>,
    ) -> anyhow::Result<()> {
        let view_key = self.current_view_key();
        let view_changed = self.last_view_key.is_some() && self.last_view_key != view_key;
        self.last_view_key = view_key;

        let lock = self.stdout_lock.clone();
        let _guard = lock.lock().unwrap();
        // Bracket frames with DEC Synchronized Output (mode 2026) so full-clear
        // transitions and border redraws commit atomically without flicker
        // (terminals without mode 2026 ignore the sequence harmlessly).
        let _ = std::io::stdout().write_all(b"\x1b[?2026h");
        let result = (|| -> anyhow::Result<()> {
            if view_changed {
                terminal.clear()?;
            }
            terminal.draw(|f| crate::ui::draw(self, f))?;
            Ok(())
        })();
        let _ = std::io::stdout().write_all(b"\x1b[?2026l");
        let _ = std::io::stdout().flush();
        result
    }

    fn frame_only_browser_update(&self, id: SurfaceId) -> bool {
        if !self.graphics_supported {
            return false;
        }
        let Some(area) = self.pane_areas.iter().find(|area| area.surface == id) else {
            return false;
        };
        let Some(surface) = self.session.surface(id) else {
            return false;
        };
        surface.kind() == SurfaceKind::Browser
            && surface.browser_frame().is_some()
            && area.content.width > 0
            && area.content.height > 0
    }

    fn mark_graphics_clean(&self, placements: &[GraphicPlacement]) {
        for placement in placements {
            if let Some(surface) = self.session.surface(placement.surface) {
                surface.take_dirty();
            }
        }
    }

    fn emit_graphics(&mut self) -> anyhow::Result<()> {
        if !self.graphics_supported {
            return Ok(());
        }
        let placements = self.graphic_placements();
        self.mark_graphics_clean(&placements);
        if let Some(writer) = &self.graphics_writer {
            writer.submit(placements);
        }
        Ok(())
    }

    fn graphic_placements(&self) -> Vec<GraphicPlacement> {
        let mut placements = Vec::new();
        for area in &self.pane_areas {
            let Some(surface) = self.session.surface(area.surface) else { continue };
            if surface.kind() != SurfaceKind::Browser {
                continue;
            }
            if self.browser_graphic_occluded(area.content) {
                continue;
            }
            let Some(frame) = surface.browser_frame() else { continue };
            placements.push(GraphicPlacement {
                surface: area.surface,
                rect: area.content,
                seq: frame.seq,
                data_b64: frame.data_b64,
            });
        }
        placements
    }

    fn browser_graphic_occluded(&self, rect: Rect) -> bool {
        self.menu.as_ref().is_some_and(|menu| rects_intersect(rect, menu.rect))
            || self.prompt.as_ref().is_some_and(|prompt| rects_intersect(rect, prompt.rect))
            || self.answer.as_ref().is_some_and(|answer| rects_intersect(rect, answer.rect))
            || (self.inbox.is_some()
                && crate::inbox::inbox_rect(self.screen)
                    .is_some_and(|inbox_rect| rects_intersect(rect, inbox_rect)))
    }

    fn refresh_cell_pixels(&mut self, query_fallback: bool) {
        let next = crate::ui::graphics::detect_cell_pixels(query_fallback);
        if self.cell_pixels != next {
            self.cell_pixels = next;
            self.session.set_cell_pixel_size(next.0, next.1);
        }
    }

    /// Refresh the tree snapshot, recompute the active screen's layout
    /// (each pane's border box eats one cell on every side), and push
    /// content sizes to surfaces.
    fn sync_layout(&mut self, size: (u16, u16)) {
        let (width, height) = size;
        self.screen = Rect { x: 0, y: 0, width, height };
        self.sidebar_width = sidebar_width_for(
            &self.config,
            self.sidebar_visible,
            width,
            self.sidebar_width_override,
        );
        let area = Rect {
            x: self.sidebar_width,
            y: 0,
            width: width.saturating_sub(self.sidebar_width),
            height: height.saturating_sub(1), // status bar
        };
        self.content_area = area;
        self.tree = self.session.tree();
        let layout = self
            .tree
            .active_screen()
            .map(|screen| layout_screen_with_zoom(&screen.layout, area, screen.zoomed))
            .unwrap_or_default();

        self.pane_areas.clear();
        let Some(screen) = self.tree.active_screen() else { return };
        for (pane_id, rect) in layout.panes {
            let Some(pane) = screen.pane(pane_id) else { continue };
            let Some(surface_id) = pane.active_surface() else { continue };
            let has_browser_omnibar =
                pane.tabs.get(pane.active_tab).is_some_and(|tab| tab.kind == SurfaceKind::Browser);
            let (bar, omnibar, content, track) =
                pane_parts_for_rect(rect, self.config.scrollbar.position, has_browser_omnibar);
            self.pane_areas.push(PaneArea {
                pane: pane_id,
                surface: surface_id,
                rect,
                bar,
                omnibar,
                content,
                track,
            });
            if content.width == 0 || content.height == 0 {
                continue;
            }
            // Attach and size the visible active tab immediately (at final
            // geometry, so remote mirrors only replay once). For hidden tabs
            // in the same pane, resize already-attached mirrors (and local
            // surfaces) without eagerly attaching unvisited remote tabs before
            // the first frame — switching to a hidden tab attaches it on
            // demand at final geometry.
            let size = Some((content.width, content.height));
            if let Some(surface) = self.session.surface_sized(surface_id, size) {
                surface.resize(content.width, content.height);
            }
            for tab in &pane.tabs {
                if tab.surface == surface_id {
                    continue;
                }
                if let Some(surface) = self.session.existing_surface(tab.surface) {
                    surface.resize(content.width, content.height);
                }
            }
        }
    }

    /// Issue #213: `reload-config` arrived over the control socket. Re-read
    /// the local config, apply it to a local session's surface options and
    /// keep the new copy for the next frame.
    fn reload_config(&mut self) {
        let config = crate::config::load();
        self.session.apply_config(&config);
        self.config = config;
    }

    /// Issue #213: `set-window-title`/`clear-window-title` arrived. Write
    /// the OSC 0/2 sequence straight to our controlling stdout under the
    /// same lock every other stdout writer uses.
    fn write_window_title(&self, title: &str) -> anyhow::Result<()> {
        let lock = self.stdout_lock.clone();
        let _guard = lock.lock().unwrap();
        let mut stdout = std::io::stdout();
        stdout.write_all(&mux_core::server::window_title_osc(title))?;
        stdout.flush()?;
        Ok(())
    }

    fn handle(&mut self, event: AppEvent) -> anyhow::Result<RenderAction> {
        match event {
            AppEvent::Mux(MuxEvent::Empty) => {
                self.quit = true;
                Ok(RenderAction::None)
            }
            AppEvent::Mux(MuxEvent::SurfaceExited(id)) => {
                self.render_states.remove(&id);
                self.session.forget_surface(id);
                if self.selection.is_some_and(|s| s.surface == id) {
                    self.selection = None;
                }
                if self.omnibar.as_ref().is_some_and(|state| state.surface == id) {
                    self.omnibar = None;
                }
                if self.answer.as_ref().is_some_and(|state| state.surface == id) {
                    self.answer = None;
                }
                if self.last_browser_hover.is_some_and(|(surface, _, _)| surface == id) {
                    self.last_browser_hover = None;
                }
                self.tree = self.session.tree();
                self.refresh_unread_notifications();
                self.refresh_open_inbox();
                Ok(RenderAction::Draw)
            }
            AppEvent::Mux(MuxEvent::Status(message)) => {
                self.status_message = Some(message);
                Ok(RenderAction::Draw)
            }
            AppEvent::Mux(MuxEvent::SurfaceOutput(id)) => {
                if let Some(watch) = self.consumption_watch.as_mut() {
                    if watch.surface == id {
                        watch.output_seen = true;
                        if self.status_message.as_deref()
                            == Some("keys reached the pane; the child did not change the screen")
                        {
                            self.status_message = None;
                        }
                    }
                }
                if self.answer.as_ref().is_some_and(|state| state.surface == id) {
                    self.refresh_open_answer();
                }
                if self.frame_only_browser_update(id) {
                    Ok(RenderAction::Graphics)
                } else {
                    Ok(RenderAction::Draw)
                }
            }
            AppEvent::Mux(MuxEvent::OscNotification { surface, title, body }) => {
                let label = self.tree.tab_label(surface).unwrap_or_else(|| "mtyx".to_string());
                crate::desktop_notify::send(&label, &title, &body);
                self.refresh_unread_notifications();
                self.refresh_open_inbox();
                if self.answer.as_ref().is_some_and(|state| state.surface == surface) {
                    self.refresh_open_answer();
                }
                Ok(RenderAction::Draw)
            }
            AppEvent::Mux(MuxEvent::Flash { workspace, surface }) => {
                let now = Instant::now();
                self.flashing.insert(workspace, now);
                if let Some(surface_id) = surface {
                    if let Some((pane_id, _)) = self.tab_location(surface_id) {
                        self.flashing_panes.insert(pane_id, now);
                    }
                }
                Ok(RenderAction::Draw)
            }
            // An agent reported a new state; refresh the tree snapshot and,
            // when the finder/inbox overlays are open, rebuild their lists so
            // live agent states update in real time (AC4).
            AppEvent::Mux(MuxEvent::AgentStateChanged { surface, .. }) => {
                self.tree = self.session.tree();
                if let Some(finder) = self.finder.as_mut() {
                    finder.set_items(crate::finder::build_items(&self.tree));
                }
                self.refresh_open_inbox();
                if self.answer.as_ref().is_some_and(|state| state.surface == surface) {
                    self.refresh_open_answer();
                }
                Ok(RenderAction::Draw)
            }
            AppEvent::Mux(MuxEvent::ConfigReloadRequested) => {
                self.reload_config();
                Ok(RenderAction::Draw)
            }
            AppEvent::Mux(MuxEvent::WindowTitleRequested(title)) => {
                self.write_window_title(&title)?;
                Ok(RenderAction::None)
            }
            AppEvent::Mux(MuxEvent::ClipboardStore { text, .. }) => {
                self.copy_text_to_clipboard(&text);
                Ok(RenderAction::None)
            }
            AppEvent::Mux(_) => Ok(RenderAction::Draw),
            AppEvent::Input(Event::Key(key)) => {
                if key.kind != KeyEventKind::Release {
                    self.reassert_visible_surface_sizes();
                }
                self.handle_key(key)
            }
            AppEvent::Input(Event::Mouse(mouse)) => {
                self.reassert_visible_surface_sizes();
                self.handle_mouse(mouse)
            }
            AppEvent::Input(Event::Paste(text)) => {
                self.reassert_visible_surface_sizes();
                Ok(self.paste_into_active_target(&text))
            }
            AppEvent::Input(Event::FocusGained) => {
                self.reassert_visible_surface_sizes();
                Ok(RenderAction::Draw)
            }
            AppEvent::Input(Event::Resize(_, _)) => {
                self.refresh_cell_pixels(false);
                self.render_states.clear();
                Ok(RenderAction::Draw)
            }
            AppEvent::Input(_) => Ok(RenderAction::None),
            AppEvent::SessionManagerUpdate { socket, column } => {
                if let Some(state) = self.session_manager.as_mut() {
                    state.set_workspaces(socket, column);
                }
                Ok(RenderAction::Draw)
            }
        }
    }

    fn active_pane(&self) -> Option<PaneId> {
        self.tree.active_screen().map(|screen| screen.active_pane)
    }

    pub fn active_surface(&self) -> Option<SurfaceId> {
        self.tree.active_surface()
    }

    fn active_surface_handle(&self) -> Option<SurfaceHandle> {
        self.active_surface().and_then(|id| self.session.surface(id))
    }

    fn active_surface_with_handle(&self) -> Option<(SurfaceId, SurfaceHandle)> {
        let id = self.active_surface()?;
        Some((id, self.session.surface(id)?))
    }

    fn active_screen_id(&self) -> Option<mux_core::ScreenId> {
        self.tree.active_screen().map(|screen| screen.id)
    }

    fn reassert_visible_surface_sizes(&self) {
        for area in &self.pane_areas {
            if area.content.width == 0 || area.content.height == 0 {
                continue;
            }
            if let Some(surface) = self
                .session
                .surface_sized(area.surface, Some((area.content.width, area.content.height)))
            {
                surface.reassert_size(area.content.width, area.content.height);
            }
        }
    }

    pub fn dragging_scrollbar(&self) -> Option<SurfaceId> {
        match self.drag {
            Some(Drag::Scrollbar { surface, .. }) => Some(surface),
            _ => None,
        }
    }

    pub fn tab_drag(&self) -> Option<TabDragView> {
        match self.drag {
            Some(Drag::Tab { surface, target }) => Some(TabDragView { surface, target }),
            _ => None,
        }
    }

    pub fn workspace_drag(&self) -> Option<(WorkspaceId, Option<usize>)> {
        match self.drag {
            Some(Drag::Workspace { workspace, target }) => Some((workspace, target)),
            _ => None,
        }
    }

    pub fn surface_scroll_offset(&self, surface: SurfaceId) -> u64 {
        self.session
            .surface(surface)
            .and_then(|surface| surface.with_terminal(|t| t.scrollbar().map(|sb| sb.offset)))
            .flatten()
            .unwrap_or(0)
    }

    fn selection_auto_scroll_active(&self) -> bool {
        matches!(self.drag, Some(Drag::Select { auto_scroll: Some(_), .. }))
    }

    fn auto_scroll_selection_tick(&mut self) -> bool {
        let Some(Drag::Select { content, auto_scroll: Some(dir), col }) = self.drag else {
            return false;
        };
        let Some(surface_id) = self.selection.map(|sel| sel.surface) else { return false };
        let Some(surface) = self.session.surface(surface_id) else { return false };
        let moved = surface.scroll_delta(dir as isize).unwrap_or(false);
        let edge_row = if dir < 0 { 0 } else { content.height.saturating_sub(1) };
        let offset = self.surface_scroll_offset(surface_id);
        if let Some(sel) = self.selection.as_mut() {
            sel.head = (col.min(content.width.saturating_sub(1)), offset + edge_row as u64);
        }
        moved
    }

    /// Content size for a pane filling `rect`.
    fn size_of_rect(&self, rect: Rect) -> Option<(u16, u16)> {
        content_size_for_rect(rect, self.config.scrollbar.position)
    }

    /// Size hint for splitting `pane`: the second side of its rect.
    fn split_size_hint(&self, pane: PaneId, dir: SplitDir) -> Option<(u16, u16)> {
        let area = self.pane_areas.iter().find(|a| a.pane == pane)?;
        let (_, b) = split_sides(area.rect, dir, 0.5);
        self.size_of_rect(b)
    }

    fn split_pane(&mut self, pane: PaneId, dir: SplitDir) -> anyhow::Result<()> {
        let hint = self.split_size_hint(pane, dir);
        self.session.split(pane, dir, hint)
    }

    fn new_pane_smart(&mut self) -> anyhow::Result<()> {
        let Some((pane, dir)) =
            smart_split_target(&self.pane_areas, self.active_pane(), self.cell_pixels)
        else {
            return Ok(());
        };
        self.split_pane(pane, dir)
    }

    fn new_workspace(&mut self) -> anyhow::Result<()> {
        self.session.new_workspace(self.size_of_rect(self.content_area))
    }

    fn new_screen(&mut self) -> anyhow::Result<()> {
        self.session.new_screen(self.size_of_rect(self.content_area))
    }

    fn handle_key(&mut self, key: KeyEvent) -> anyhow::Result<RenderAction> {
        if key.kind == KeyEventKind::Release {
            return Ok(RenderAction::None);
        }
        let dismissed_toast = if self.toast.as_ref().is_some_and(|t| t.dismiss_on_key) {
            self.toast = None;
            RenderAction::Draw
        } else {
            RenderAction::None
        };
        self.status_message = None;
        if self.prompt.is_some() {
            return self.handle_prompt_key(key);
        }
        if self.help.is_some() {
            return self.handle_help_key(key);
        }
        if self.answer.is_some() {
            return self.handle_answer_key(key);
        }
        if self.inbox.is_some() {
            return self.handle_inbox_key(key);
        }
        if self.session_manager.is_some() {
            return self.handle_session_manager_key(key);
        }
        if self.finder.is_some() {
            return self.handle_finder_key(key);
        }
        if self.menu.is_some() {
            return self.handle_menu_key(key);
        }
        if self.omnibar.is_some() {
            return self.handle_omnibar_key(key);
        }
        if let Some(action) = self.config.keys.modeless_action_for(&key) {
            return self.run_action(action);
        }
        if self.prefix_armed {
            self.prefix_armed = false;
            return self.handle_prefixed(key);
        }
        if self.config.keys.prefix.matches(&key) {
            self.prefix_armed = true;
            return Ok(RenderAction::Draw);
        }
        // Issue #109: copy/paste chords must not fall through to the pane.
        // A forwarded Ctrl-Shift-C/V is what rings the bell.
        if let Some(chord) = crate::clipboard::clipboard_chord(&key) {
            self.handle_clipboard_chord(chord);
            return Ok(RenderAction::Draw);
        }
        // Typing replaces any selection highlight.
        self.selection = None;
        self.forward_key(&key);
        Ok(dismissed_toast)
    }

    /// Commit the open rename dialog (Enter or the OK button).
    fn commit_prompt(&mut self) {
        let Some(prompt) = self.take_prompt() else { return };
        let input = prompt.input.as_str().to_string();
        match prompt.target {
            PromptTarget::Workspace(id) => {
                if !input.is_empty() {
                    self.session.rename_workspace(id, input);
                }
            }
            // Empty screen/tab names clear back to the default.
            PromptTarget::Screen(id) => self.session.rename_screen(id, input),
            PromptTarget::Surface(id) => self.session.rename_surface(id, input),
        }
    }

    fn take_prompt(&mut self) -> Option<Prompt> {
        self.shake_frames = 0;
        self.prompt.take()
    }

    fn close_prompt(&mut self) {
        self.shake_frames = 0;
        self.prompt = None;
    }

    fn handle_prompt_key(&mut self, key: KeyEvent) -> anyhow::Result<RenderAction> {
        let Some(prompt) = self.prompt.as_mut() else { return Ok(RenderAction::None) };
        match prompt.input.handle_key(&key) {
            InputEvent::Commit => self.commit_prompt(),
            InputEvent::Cancel => self.close_prompt(),
            InputEvent::Changed | InputEvent::None => {}
        }
        Ok(RenderAction::Draw)
    }

    /// Clicks while the rename dialog is open: OK commits, Cancel (or a
    /// click outside the dialog) dismisses; clicks inside are swallowed.
    fn handle_prompt_click(&mut self, x: u16, y: u16) -> anyhow::Result<RenderAction> {
        let Some(prompt) = self.prompt.as_mut() else { return Ok(RenderAction::None) };
        if prompt.ok.contains(x, y) {
            self.commit_prompt();
        } else if prompt.clear.contains(x, y) {
            prompt.input.clear();
        } else if prompt.input_rect.contains(x, y) {
            let column = x.saturating_sub(prompt.input_rect.x) as usize;
            prompt.input.set_cursor_from_visible_column(column, prompt.input_rect.width as usize);
        } else if prompt.cancel.contains(x, y) || !prompt.rect.contains(x, y) {
            self.close_prompt();
        }
        Ok(RenderAction::Draw)
    }

    fn handle_omnibar_key(&mut self, key: KeyEvent) -> anyhow::Result<RenderAction> {
        let Some(state) = self.omnibar.as_mut() else { return Ok(RenderAction::None) };
        let replace_selection = state.select_all
            && matches!(
                key.code,
                KeyCode::Backspace
                    | KeyCode::Delete
                    | KeyCode::Char(_)
                        if !key.modifiers.intersects(
                            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER
                        )
            );
        if replace_selection {
            state.input.clear();
            state.select_all = false;
        } else if matches!(
            key.code,
            KeyCode::Left
                | KeyCode::Right
                | KeyCode::Home
                | KeyCode::End
                | KeyCode::Backspace
                | KeyCode::Delete
        ) {
            state.select_all = false;
        }
        if matches!(key.code, KeyCode::Char('a') | KeyCode::Char('A'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            state.select_all = true;
            state.input.cursor = state.input.buffer.len();
            return Ok(RenderAction::Draw);
        }
        match state.input.handle_key(&key) {
            InputEvent::Cancel => {
                self.omnibar = None;
            }
            InputEvent::Commit => {
                let Some(state) = self.omnibar.take() else { return Ok(RenderAction::Draw) };
                let input = state.input.as_str().trim();
                if input.is_empty() {
                    return Ok(RenderAction::Draw);
                }
                let url = mux_core::normalize_url(input);
                match self.session.surface(state.surface) {
                    Some(handle) => {
                        self.status_message =
                            handle.browser_navigate(&url).err().map(|e| e.to_string());
                    }
                    None => self.status_message = Some("unknown browser surface".to_string()),
                }
            }
            InputEvent::Changed | InputEvent::None => {}
        }
        Ok(RenderAction::Draw)
    }

    fn handle_menu_key(&mut self, key: KeyEvent) -> anyhow::Result<RenderAction> {
        let Some(menu) = self.menu.as_mut() else { return Ok(RenderAction::None) };
        match key.code {
            KeyCode::Esc => {
                self.menu = None;
                Ok(RenderAction::Draw)
            }
            KeyCode::Up => {
                menu.selected = menu.selected.saturating_sub(1);
                Ok(RenderAction::Draw)
            }
            KeyCode::Down => {
                menu.selected = (menu.selected + 1).min(menu.items.len().saturating_sub(1));
                Ok(RenderAction::Draw)
            }
            KeyCode::Enter => {
                let action = menu.items[menu.selected];
                self.menu = None;
                self.activate_menu(action)?;
                Ok(RenderAction::Draw)
            }
            _ => Ok(RenderAction::Draw), // swallow while a menu is open
        }
    }

    fn handle_prefixed(&mut self, key: KeyEvent) -> anyhow::Result<RenderAction> {
        // Prefix twice forwards the prefix chord literally.
        if self.config.keys.prefix.matches(&key) {
            self.forward_key(&key);
            return Ok(RenderAction::Draw);
        }
        // Direct answer shortcuts: prefix + Enter (\r), prefix + Esc (\x1b), prefix + Ctrl-c (\x03)
        if key.code == KeyCode::Enter {
            self.write_answer_bytes(b"\r");
            return Ok(RenderAction::Draw);
        }
        if key.code == KeyCode::Esc {
            self.write_answer_bytes(b"\x1b");
            return Ok(RenderAction::Draw);
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.write_answer_bytes(b"\x03");
            return Ok(RenderAction::Draw);
        }
        // 1-9 select a tab by number (fixed: they mirror the tab labels).
        if let KeyCode::Char(c @ '1'..='9') = key.code {
            let pane = self.active_pane();
            self.session.select_tab(pane, Some(c as usize - '1' as usize), None);
            return Ok(RenderAction::Draw);
        }
        let Some(action) = self.config.keys.action_for(&key) else {
            return Ok(RenderAction::Draw); // unknown prefix command: swallow, redraw indicator
        };
        if browser_only_action(action)
            && !self
                .active_surface_handle()
                .is_some_and(|surface| surface.kind() == SurfaceKind::Browser)
        {
            self.forward_key(&key);
            return Ok(RenderAction::Draw);
        }
        self.run_action(action)
    }

    /// Execute one bound action. Shared by the (configurable) prefix keys
    /// and any future command surface.
    fn run_action(&mut self, action: Action) -> anyhow::Result<RenderAction> {
        let pane = self.active_pane();
        match action {
            Action::NewTab => {
                self.session.new_tab(pane, None)?;
            }
            Action::NewBrowserTab => self.create_browser_tab_for_edit(pane)?,
            Action::NewPaneSmart => self.new_pane_smart()?,
            Action::NextTab => self.session.select_tab(pane, None, Some(1)),
            Action::PrevTab => self.session.select_tab(pane, None, Some(-1)),
            Action::SplitRight => {
                if let Some(pane) = pane {
                    self.split_pane(pane, SplitDir::Right)?;
                }
            }
            Action::SplitDown => {
                if let Some(pane) = pane {
                    self.split_pane(pane, SplitDir::Down)?;
                }
            }
            Action::ToggleZoom => self.session.toggle_zoom(pane),
            Action::CloseTab => {
                // Close the active tab; the pane collapses with its last
                // tab, so this is also "close pane" for single-tab panes.
                if let Some(surface) = self.active_surface() {
                    self.render_states.remove(&surface);
                    self.session.close_surface(surface);
                }
            }
            Action::ClosePane => {
                if let Some(pane) = pane {
                    self.session.close_pane(pane);
                }
            }
            Action::RenameTab => self.open_rename_tab_prompt(pane),
            Action::RenameScreen => self.open_rename_screen_prompt(),
            Action::RenameWorkspace => self.open_rename_workspace_prompt(),
            Action::CloseScreen => {
                if let Some(screen) = self.active_screen_id() {
                    self.session.close_screen(screen);
                }
            }
            Action::PrevScreen => self.session.select_screen(None, Some(-1)),
            Action::NextScreen => self.session.select_screen(None, Some(1)),
            Action::NewScreen => self.new_screen()?,
            Action::NextWorkspace => self.select_workspace(None, Some(1)),
            Action::NewWorkspace => self.new_workspace()?,
            Action::ToggleSidebar => self.sidebar_visible = !self.sidebar_visible,
            Action::FocusLeft => self.move_focus(-1, 0),
            Action::FocusRight => self.move_focus(1, 0),
            Action::FocusUp => self.move_focus(0, -1),
            Action::FocusDown => self.move_focus(0, 1),
            Action::ResizeGrow => self.resize_focused_split(0.05),
            Action::ResizeShrink => self.resize_focused_split(-0.05),
            Action::ScrollUp => self.scroll_active(-10),
            Action::ScrollDown => self.scroll_active(10),
            Action::BrowserBack => {
                let result = self.browser_back();
                self.set_status_from_browser_result(result);
                return Ok(RenderAction::Draw);
            }
            Action::BrowserForward => {
                let result = self.browser_forward();
                self.set_status_from_browser_result(result);
                return Ok(RenderAction::Draw);
            }
            Action::BrowserReload => {
                let result = self.browser_reload();
                self.set_status_from_browser_result(result);
                return Ok(RenderAction::Draw);
            }
            Action::BrowserEditUrl => {
                if let Some(pane) = pane {
                    self.focus_omnibar(pane);
                }
                return Ok(RenderAction::Draw);
            }
            Action::Detach => {
                // Issue #107: the interactive TUI is always a client of a
                // session daemon, so quitting here detaches. `kill-session`
                // is the verb that actually ends the daemon.
                self.quit = true;
                return Ok(RenderAction::None);
            }
            Action::OpenFuzzyFinder => {
                self.open_finder();
                return Ok(RenderAction::Draw);
            }
            Action::ShowHelp => {
                self.open_help();
                return Ok(RenderAction::Draw);
            }
            Action::OpenSessionManager => {
                self.open_session_manager();
                return Ok(RenderAction::Draw);
            }
            Action::Answer => {
                self.open_answer();
                return Ok(RenderAction::Draw);
            }
            Action::JumpNextAttention => {
                self.jump_next_attention();
                return Ok(RenderAction::Draw);
            }
            Action::OpenInbox => {
                self.open_inbox();
                return Ok(RenderAction::Draw);
            }
            Action::Paste => {
                self.paste_from_clipboard();
                return Ok(RenderAction::Draw);
            }
            Action::ToggleMouse => {
                self.toggle_mouse_capture();
                return Ok(RenderAction::Draw);
            }
        }
        self.status_message = None;
        Ok(RenderAction::Draw)
    }

    fn set_status_from_browser_result(&mut self, result: anyhow::Result<()>) {
        self.status_message = result.err().map(|err| err.to_string());
    }

    /// Open the fuzzy finder overlay, seeding it from the current tree
    /// snapshot. Closing on Escape or focus sets it back to `None`.
    fn open_finder(&mut self) {
        let items = crate::finder::build_items(&self.tree);
        self.finder = Some(crate::finder::FinderState::new(items));
    }

    /// Open the help overlay from the current resolved bindings.
    fn open_help(&mut self) {
        let entries = crate::help::build_entries(&self.config.keys);
        self.help = Some(crate::help::HelpState::new(entries));
    }

    fn refresh_unread_notifications(&mut self) {
        self.unread_notifications = self.session.list_notifications(true);
    }

    fn refresh_open_inbox(&mut self) {
        if let Some(inbox) = self.inbox.as_mut() {
            let items = crate::inbox::build_inbox_items(&self.tree, &self.unread_notifications);
            inbox.set_items(items);
        }
    }

    fn surface_plain_text(&self, surface_id: SurfaceId) -> Option<String> {
        let surface = self.session.surface(surface_id)?;
        surface.with_terminal(|t| t.plain_text().ok()).flatten()
    }

    /// Open the non-blocking foreground Answer modal (`leader a`) for the
    /// currently focused surface.
    fn open_answer(&mut self) {
        let Some(surface_id) = self.active_surface() else {
            self.show_toast("No active pane to answer".to_string());
            return;
        };
        let screen_text = self.surface_plain_text(surface_id);
        let state = crate::answer::AnswerState::build(
            surface_id,
            &self.tree,
            &self.unread_notifications,
            screen_text.as_deref(),
        );
        self.answer = Some(state);
    }

    fn refresh_open_answer(&mut self) {
        let Some(surface_id) = self.answer.as_ref().map(|a| a.surface) else {
            return;
        };
        let screen_text = self.surface_plain_text(surface_id);
        if let Some(answer) = self.answer.as_mut() {
            answer.refresh(&self.tree, &self.unread_notifications, screen_text.as_deref());
        }
    }

    fn submit_answer_choice(&mut self, surface_id: SurfaceId, pane_label: &str, bytes: &[u8]) {
        self.answer = None;
        self.write_answer_bytes_to(surface_id, bytes);
        self.session.ack_notification(Some(surface_id), None);
        self.refresh_unread_notifications();
        self.refresh_open_inbox();
        self.show_toast(format!("Sent answer to {}", crate::ui::truncate(pane_label, 34)));
    }

    fn handle_answer_key(&mut self, key: KeyEvent) -> anyhow::Result<RenderAction> {
        let no_mod = key.modifiers == KeyModifiers::NONE;
        if key.code == KeyCode::Esc || (key.code == KeyCode::Char('q') && no_mod) {
            self.answer = None;
            return Ok(RenderAction::Draw);
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            if let Some((sid, label)) =
                self.answer.as_ref().map(|a| (a.surface, a.pane_label.clone()))
            {
                self.submit_answer_choice(sid, &label, b"\x03");
            }
            return Ok(RenderAction::Draw);
        }
        match key.code {
            KeyCode::Up | KeyCode::BackTab => {
                if let Some(answer) = self.answer.as_mut() {
                    answer.move_cursor(-1);
                }
            }
            KeyCode::Down | KeyCode::Tab => {
                if let Some(answer) = self.answer.as_mut() {
                    answer.move_cursor(1);
                }
            }
            KeyCode::Char('k') if no_mod => {
                if let Some(answer) = self.answer.as_mut() {
                    answer.move_cursor(-1);
                }
            }
            KeyCode::Char('j') if no_mod => {
                if let Some(answer) = self.answer.as_mut() {
                    answer.move_cursor(1);
                }
            }
            KeyCode::Enter => {
                let picked = self.answer.as_ref().and_then(|a| {
                    a.selected().map(|c| (a.surface, a.pane_label.clone(), c.bytes.clone()))
                });
                if let Some((sid, label, bytes)) = picked {
                    self.submit_answer_choice(sid, &label, &bytes);
                } else {
                    self.answer = None;
                }
            }
            KeyCode::Char(ch) if no_mod || key.modifiers == KeyModifiers::SHIFT => {
                let picked = self.answer.as_ref().and_then(|a| {
                    a.choice_for_shortcut(ch)
                        .map(|c| (a.surface, a.pane_label.clone(), c.bytes.clone()))
                });
                if let Some((sid, label, bytes)) = picked {
                    self.submit_answer_choice(sid, &label, &bytes);
                }
            }
            _ => {}
        }
        Ok(RenderAction::Draw)
    }

    fn handle_answer_click(&mut self, x: u16, y: u16) -> anyhow::Result<RenderAction> {
        let Some(answer) = self.answer.as_ref() else {
            return Ok(RenderAction::None);
        };
        if !answer.rect.contains(x, y) {
            self.answer = None;
            return Ok(RenderAction::Draw);
        }
        if let Some(idx) = answer.choice_at(x, y) {
            if let Some(choice) = answer.choices.get(idx) {
                let sid = answer.surface;
                let label = answer.pane_label.clone();
                let bytes = choice.bytes.clone();
                self.submit_answer_choice(sid, &label, &bytes);
                return Ok(RenderAction::Draw);
            }
        }
        Ok(RenderAction::None)
    }

    /// Open the Attention & Notification Inbox overlay (`leader N`), seeded
    /// from the live tree and unread durable notifications.
    fn open_inbox(&mut self) {
        self.tree = self.session.tree();
        self.refresh_unread_notifications();
        let items = crate::inbox::build_inbox_items(&self.tree, &self.unread_notifications);
        self.inbox = Some(crate::inbox::InboxState::new(items));
    }

    /// Focus a surface across workspaces/screens/panes/tabs and flash its
    /// workspace rail and pane border so the landing spot is unmistakable.
    fn jump_to_surface_with_flash(&mut self, surface_id: SurfaceId) -> Option<bool> {
        for ws in &self.tree.workspaces {
            for screen in &ws.screens {
                for pane in &screen.panes {
                    if let Some(tab_index) =
                        pane.tabs.iter().position(|tab| tab.surface == surface_id)
                    {
                        let blocked =
                            pane.tabs[tab_index].agent_state == Some(mux_core::AgentState::Blocked);
                        let ws_id = ws.id;
                        let pane_id = pane.id;
                        self.prefix_armed = false;
                        self.answer = None;
                        self.session.focus_pane(pane_id);
                        self.session.select_tab(Some(pane_id), Some(tab_index), None);
                        self.tree = self.session.tree();
                        if let Some(surface) = self.active_surface_handle() {
                            let _ = surface.scroll_to_bottom();
                        }
                        let now = Instant::now();
                        self.flashing.insert(ws_id, now);
                        self.flashing_panes.insert(pane_id, now);
                        return Some(blocked);
                    }
                }
            }
        }
        None
    }

    /// 1-keystroke Attention Jump (`Ctrl-b !` / `Alt-!`): cycle through
    /// `blocked -> unread -> done` across all workspaces/screens/panes/tabs.
    fn jump_next_attention(&mut self) {
        self.tree = self.session.tree();
        self.refresh_unread_notifications();
        let targets =
            crate::inbox::collect_attention_targets(&self.tree, &self.unread_notifications);
        let current = self.active_surface();
        let Some((idx, target)) = crate::inbox::next_attention_target(&targets, current) else {
            self.show_toast("No agents need attention".to_string());
            return;
        };
        let target = target.clone();
        let total = targets.len();
        self.jump_to_surface_with_flash(target.surface);
        self.show_toast(crate::inbox::attention_toast_message(&target, idx, total));
    }

    fn activate_inbox_item(&mut self, item: crate::inbox::InboxItem) {
        self.inbox = None;
        let blocked = self.jump_to_surface_with_flash(item.surface).unwrap_or(false);
        self.session.ack_notification(Some(item.surface), None);
        self.refresh_unread_notifications();
        let label = format!("{} · {}", item.workspace_name, item.pane_label);
        if blocked || item.kind == crate::inbox::InboxItemKind::BlockedAgent {
            self.show_toast(format!(
                "Blocked: {} — C-b a to answer",
                crate::ui::truncate(&label, 34)
            ));
        } else {
            self.show_toast(format!("Jumped to {}", crate::ui::truncate(&label, 40)));
        }
    }

    fn handle_inbox_key(&mut self, key: KeyEvent) -> anyhow::Result<RenderAction> {
        let no_mod = key.modifiers == KeyModifiers::NONE;
        if key.code == KeyCode::Esc || (key.code == KeyCode::Char('q') && no_mod) {
            self.inbox = None;
            return Ok(RenderAction::Draw);
        }
        let rows = crate::inbox::InboxState::rows_visible(self.screen).max(1);
        match key.code {
            KeyCode::Up => {
                if let Some(inbox) = self.inbox.as_mut() {
                    inbox.move_cursor(-1, rows);
                }
            }
            KeyCode::Down => {
                if let Some(inbox) = self.inbox.as_mut() {
                    inbox.move_cursor(1, rows);
                }
            }
            KeyCode::Char('k') if no_mod => {
                if let Some(inbox) = self.inbox.as_mut() {
                    inbox.move_cursor(-1, rows);
                }
            }
            KeyCode::Char('j') if no_mod => {
                if let Some(inbox) = self.inbox.as_mut() {
                    inbox.move_cursor(1, rows);
                }
            }
            KeyCode::PageUp => {
                if let Some(inbox) = self.inbox.as_mut() {
                    inbox.move_cursor(-(rows as isize), rows);
                }
            }
            KeyCode::PageDown => {
                if let Some(inbox) = self.inbox.as_mut() {
                    inbox.move_cursor(rows as isize, rows);
                }
            }
            KeyCode::Enter => {
                let selected = self.inbox.as_ref().and_then(|inbox| inbox.selected().cloned());
                if let Some(item) = selected {
                    self.activate_inbox_item(item);
                } else {
                    self.inbox = None;
                }
            }
            KeyCode::Char('c') if no_mod => {
                let selected = self.inbox.as_ref().and_then(|inbox| inbox.selected().cloned());
                if let Some(item) = selected {
                    match item.kind {
                        crate::inbox::InboxItemKind::Notification { id, .. } => {
                            self.session.ack_notification(Some(item.surface), Some(id));
                        }
                        crate::inbox::InboxItemKind::BlockedAgent => {
                            self.session.ack_notification(Some(item.surface), None);
                        }
                    }
                    self.refresh_unread_notifications();
                    self.refresh_open_inbox();
                }
            }
            KeyCode::Char('C')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
            {
                self.session.ack_notification(None, None);
                self.refresh_unread_notifications();
                self.refresh_open_inbox();
                self.show_toast("Cleared all notifications".to_string());
            }
            _ => {}
        }
        Ok(RenderAction::Draw)
    }

    fn handle_inbox_click(&mut self, x: u16, y: u16) -> anyhow::Result<RenderAction> {
        let screen = self.screen;
        if let Some(rect) = crate::inbox::inbox_rect(screen) {
            if !rect.contains(x, y) {
                self.inbox = None;
                return Ok(RenderAction::Draw);
            }
        }
        let scroll = self.inbox.as_ref().map(|i| i.scroll).unwrap_or(0);
        let Some(row) = crate::inbox::inbox_row_at(screen, x, y, scroll) else {
            return Ok(RenderAction::None);
        };
        let item = self.inbox.as_ref().and_then(|inbox| inbox.items.get(row).cloned());
        if let Some(item) = item {
            self.activate_inbox_item(item);
            return Ok(RenderAction::Draw);
        }
        Ok(RenderAction::None)
    }

    /// Open the session manager overlay (issue #63 L3, `leader S`).
    /// Discovery is a `read_dir`+`stat` of the runtime dir plus one connect
    /// probe per row; stale `.sock`/`.pid` pairs in the guarded runtime
    /// roots are reaped on the way through (issue #138 F4), so the overlay
    /// exercises the same lazy GC as `mtyx list-sessions`. The current
    /// session's right column is seeded for free from the live `App::tree`,
    /// and every other session's preview is lazy-fetched on a worker thread
    /// once focused.
    fn open_session_manager(&mut self) {
        use crate::session_manager::WorkspaceColumn;
        let own_socket = self.session.socket_path().unwrap_or_default();
        // Scope discovery to the same runtime dir as the running session
        // (honours a --socket override pointing outside the default dir).
        let global = crate::cli::GlobalArgs {
            session: None,
            socket: Some(own_socket.clone()),
            json: false,
            machine: None,
        };
        let (mut sessions, _swept) = crate::cli::discover_sessions_with_gc(&global, true);
        // Newest-first, matching the pre-attach picker ordering.
        sessions.sort_by(|a, b| b.mtime.cmp(&a.mtime));
        let mut state =
            crate::session_manager::SessionManagerState::new(own_socket.clone(), sessions);
        // Seed the current session's workspaces for free (no socket I/O).
        if !self.tree.workspaces.is_empty() {
            state.set_workspaces(own_socket, WorkspaceColumn::Ready(self.tree.clone()));
        }
        // Land on the running session's row so the right column shows the
        // user's own workspaces immediately.
        let sessions = state.sessions.clone();
        if let Some(idx) = crate::session_manager::current_index(&sessions, &state.own_socket) {
            state.left_sel = idx;
        }
        self.session_manager = Some(state);
        // Kick off the first fetch (focus + lookahead) immediately.
        self.spawn_session_manager_fetches();
    }

    /// Drain pending `NotFetched` sockets from the overlay (focus + one
    /// lookahead) and spawn a one-shot worker per socket. Each worker
    /// reports back via `AppEvent::SessionManagerUpdate`; the overlay marks
    /// them `Loading` first so a re-spawn never duplicates work.
    fn spawn_session_manager_fetches(&mut self) {
        let Some(state) = self.session_manager.as_mut() else { return };
        let requests = state.fetch_requests();
        for socket in requests {
            let tx = self.tx.clone();
            std::thread::Builder::new()
                .name("smgr-fetch".into())
                .spawn(move || {
                    let column = crate::session_manager::fetch_workspaces(&socket);
                    let _ = tx.send(AppEvent::SessionManagerUpdate { socket, column });
                })
                .ok();
        }
    }

    /// Handle keys captured by the session manager overlay. Routes the pure
    /// state machine's action to the App's side effects (in-process
    /// workspace focus, worker spawns, status toasts). Cross-session attach
    /// (case b) is wired to a quit+reattach in a later commit; for now it
    /// shows a status hint.
    fn handle_session_manager_key(&mut self, key: KeyEvent) -> anyhow::Result<RenderAction> {
        use crate::session_manager::SessionManagerAction;
        let action = match self.session_manager.as_mut() {
            Some(state) => state.handle_key(key),
            None => return Ok(RenderAction::None),
        };
        match action {
            SessionManagerAction::None => {}
            SessionManagerAction::Redraw => {}
            SessionManagerAction::Close => {
                self.session_manager = None;
            }
            SessionManagerAction::SetStatus(msg) => {
                if let Some(state) = self.session_manager.as_mut() {
                    state.status = msg;
                }
            }
            SessionManagerAction::Refresh => {
                // Re-discover and reset the right column (keep the current
                // session's seeded tree).
                self.refresh_session_manager();
            }
            SessionManagerAction::KillSession(index) => {
                self.session_manager_kill(index);
            }
            SessionManagerAction::RenameSession { socket, new_name } => {
                self.session_manager_rename(socket, new_name);
            }
            SessionManagerAction::FocusWorkspaceInPlace { index } => {
                self.select_workspace(Some(index), None);
                // The focus change shows up via the next mux event redraw;
                // keep the overlay open so the user can pick again.
            }
            SessionManagerAction::AttachSession => {
                // Case (b): the state already recorded the reattach target;
                // quit so `app::run` returns RunOutcome::Reattach(socket)
                // and the caller reconnects.
                self.quit = true;
            }
            SessionManagerAction::AttachOtherSessionWorkspace { socket, index } => {
                // Best-effort remote focus (one-shot select-workspace) so the
                // target session lands on the chosen workspace before the TUI
                // re-attaches; the state already recorded the reattach target.
                let _ = crate::cli::select_workspace_remote(&socket, index);
                self.quit = true;
            }
        }
        // After any non-close action, kick off fetches for newly-focused rows.
        if self.session_manager.is_some() {
            self.spawn_session_manager_fetches();
        }
        Ok(RenderAction::Draw)
    }

    /// Re-run discovery and reset the overlay's right column (issue #63 L3,
    /// `R`). Reaps stale pairs in the guarded runtime roots like the initial
    /// open (issue #138 F4). Keeps the current session's seeded tree so the
    /// user's own workspaces stay visible without a socket round trip.
    fn refresh_session_manager(&mut self) {
        use crate::session_manager::WorkspaceColumn;
        let Some(state) = self.session_manager.as_mut() else { return };
        let own = state.own_socket.clone();
        let seeded = state.workspaces.get(&own).cloned();
        let global = crate::cli::GlobalArgs {
            session: None,
            socket: Some(own.clone()),
            json: false,
            machine: None,
        };
        let (mut sessions, _swept) = crate::cli::discover_sessions_with_gc(&global, true);
        sessions.sort_by(|a, b| b.mtime.cmp(&a.mtime));
        state.sessions = sessions;
        state.workspaces.clear();
        if let Some(tree) = seeded {
            state.workspaces.insert(own, tree);
        } else if !self.tree.workspaces.is_empty() {
            state
                .workspaces
                .insert(state.own_socket.clone(), WorkspaceColumn::Ready(self.tree.clone()));
        }
        // Re-clamp the cursor to the current session if still present.
        let sessions = state.sessions.clone();
        if let Some(idx) = crate::session_manager::current_index(&sessions, &state.own_socket) {
            state.left_sel = idx;
        } else {
            state.left_sel = 0;
        }
        state.right_sel = 0;
        state.status.clear();
    }

    /// Kill the session at `index` (issue #63 L3, `x`/`K` + y). Reuses
    /// `cli::kill_session_at` (the L1 path), then rebuilds the left column
    /// and clamps the cursor so a shrinking list doesn't drop focus.
    fn session_manager_kill(&mut self, index: usize) {
        let target = self.session_manager.as_ref().and_then(|s| s.sessions.get(index)).cloned();
        let Some(target) = target else { return };
        crate::cli::kill_session_at(&target.socket_path, target.pid);
        // Rebuild discovery in place (same scope as open/refresh).
        self.refresh_session_manager();
        if let Some(state) = self.session_manager.as_mut() {
            state.status = format!("killed {}", target.session);
            // Clamp the cursor to the same row index (or the new last row).
            if state.sessions.is_empty() {
                state.left_sel = 0;
            } else {
                state.left_sel = index.min(state.sessions.len() - 1);
            }
        }
        // The killed session may have been the focused preview; re-fetch.
        self.spawn_session_manager_fetches();
    }

    /// Rename the session at `socket` to `new_name` (issue #63 L3, `r`).
    /// Reuses `cli::rename_session_at` (the L2 path); on success the socket
    /// moves, so the right-column map is rekeyed and discovery is rebuilt.
    fn session_manager_rename(&mut self, socket: std::path::PathBuf, new_name: String) {
        match crate::cli::rename_session_at(&socket, &new_name) {
            Ok(new_socket) => {
                if let Some(state) = self.session_manager.as_mut() {
                    // Rekey the right-column entry to the new socket.
                    if let Some(column) = state.workspaces.remove(&socket) {
                        state.workspaces.insert(new_socket.clone(), column);
                    }
                    state.status = format!("renamed → {new_name}");
                }
                self.refresh_session_manager();
                // Land on the renamed row (now listed under its new name).
                if let Some(state) = self.session_manager.as_mut() {
                    if let Some(idx) =
                        state.sessions.iter().position(|s| s.session == new_name && s.live)
                    {
                        state.left_sel = idx;
                    }
                }
            }
            Err(err) => {
                if let Some(state) = self.session_manager.as_mut() {
                    state.status = format!("rename failed: {err}");
                }
            }
        }
    }

    /// Handle keys captured by the help overlay. Typeable input is fed to the
    /// filter after `/`; navigation keys never reach the active pane.
    fn handle_help_key(&mut self, key: KeyEvent) -> anyhow::Result<RenderAction> {
        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('q') && key.modifiers == KeyModifiers::NONE)
        {
            self.help = None;
            return Ok(RenderAction::Draw);
        }
        let rows = crate::help::HelpState::rows_visible(self.screen).max(1);
        let Some(help) = self.help.as_mut() else { return Ok(RenderAction::None) };
        match key.code {
            KeyCode::Enter if key.modifiers == KeyModifiers::NONE => {
                // Command-palette behaviour: run the selected binding's
                // action (issue #63 follow-up). Closing help first so the
                // action sees a clean overlay state.
                let action = help.selected_action();
                self.help = None;
                if let Some(action) = action {
                    self.run_action(action)?;
                }
                return Ok(RenderAction::Draw);
            }
            KeyCode::Char('/') if key.modifiers == KeyModifiers::NONE => {
                help.set_query(String::new());
            }
            KeyCode::Char('j') if key.modifiers == KeyModifiers::NONE => {
                help.move_cursor(1, rows);
            }
            KeyCode::Char('k') if key.modifiers == KeyModifiers::NONE => {
                help.move_cursor(-1, rows);
            }
            KeyCode::Down if key.modifiers == KeyModifiers::NONE => {
                help.move_cursor(1, rows);
            }
            KeyCode::Up if key.modifiers == KeyModifiers::NONE => {
                help.move_cursor(-1, rows);
            }
            KeyCode::PageDown if key.modifiers == KeyModifiers::NONE => {
                help.move_cursor(rows as isize, rows);
            }
            KeyCode::PageUp if key.modifiers == KeyModifiers::NONE => {
                help.move_cursor(-(rows as isize), rows);
            }
            _ => match help.input.handle_key(&key) {
                InputEvent::Changed => {
                    help.cursor = 0;
                    help.scroll = 0;
                }
                InputEvent::Commit | InputEvent::Cancel | InputEvent::None => {}
            },
        }
        help.clamp(rows);
        Ok(RenderAction::Draw)
    }

    /// A help click selects a row but never forwards the click to a pane.
    fn handle_help_click(&mut self, x: u16, y: u16) -> anyhow::Result<RenderAction> {
        let scroll = self.help.as_ref().map(|help| help.scroll).unwrap_or(0);
        let Some(row) = crate::help::help_row_at(self.screen, x, y, scroll) else {
            return Ok(RenderAction::Draw);
        };
        let rows = crate::help::rows_visible(self.screen).max(1);
        if let Some(help) = self.help.as_mut() {
            if row < help.ranked().len() {
                help.cursor = row;
                help.clamp(rows);
            }
        }
        Ok(RenderAction::Draw)
    }

    /// Keys while the finder is open: typing edits the query, Up/Down
    /// move the cursor, `B`/`W`/`I`/`D`/`A` set the state filter, Enter
    /// focuses the selected target, Escape clears an active filter first
    /// and only closes the finder when the filter is already `All`.
    fn handle_finder_key(&mut self, key: KeyEvent) -> anyhow::Result<RenderAction> {
        let Some(finder) = self.finder.as_mut() else { return Ok(RenderAction::None) };
        match key.code {
            KeyCode::Up => {
                let rows = crate::finder::FinderState::rows_visible(self.screen);
                finder.move_cursor(-1, rows);
                return Ok(RenderAction::Draw);
            }
            KeyCode::Down => {
                let rows = crate::finder::FinderState::rows_visible(self.screen);
                finder.move_cursor(1, rows);
                return Ok(RenderAction::Draw);
            }
            KeyCode::Enter => {
                let target = finder.selected();
                self.finder = None;
                if let Some(target) = target {
                    self.focus_finder_target(target);
                }
                return Ok(RenderAction::Draw);
            }
            KeyCode::Char('B') => finder.set_state_filter(crate::finder::StateFilter::Blocked),
            KeyCode::Char('W') => finder.set_state_filter(crate::finder::StateFilter::Working),
            KeyCode::Char('I') => finder.set_state_filter(crate::finder::StateFilter::Idle),
            KeyCode::Char('D') => finder.set_state_filter(crate::finder::StateFilter::Done),
            KeyCode::Char('A') => finder.set_state_filter(crate::finder::StateFilter::All),
            _ => match finder.input.handle_key(&key) {
                crate::ui::input::InputEvent::Cancel => {
                    // Esc clears an active state filter first; only a second
                    // Esc (filter already All) closes the finder (AC3).
                    let close = finder.cancel() == crate::finder::FinderCancel::CloseFinder;
                    if close {
                        self.finder = None;
                    }
                    return Ok(RenderAction::Draw);
                }
                crate::ui::input::InputEvent::Commit => {
                    let target = finder.selected();
                    self.finder = None;
                    if let Some(target) = target {
                        self.focus_finder_target(target);
                    }
                    return Ok(RenderAction::Draw);
                }
                crate::ui::input::InputEvent::Changed | crate::ui::input::InputEvent::None => {}
            },
        }
        // Typing or a filter change resets the viewport to the top row.
        finder.cursor = 0;
        finder.scroll = 0;
        Ok(RenderAction::Draw)
    }

    /// Resolve a finder target to a focus action against the session.
    /// Focusing a surface also activates its workspace, screen, pane,
    /// and tab so the user lands on the agent they picked.
    fn focus_finder_target(&mut self, target: crate::finder::FinderTarget) {
        use crate::finder::FinderTarget;
        match target {
            FinderTarget::Workspace(id) => {
                if let Some(index) = self.tree.workspaces.iter().position(|ws| ws.id == id) {
                    self.select_workspace(Some(index), None);
                }
            }
            FinderTarget::Pane(id) => {
                self.session.focus_pane(id);
                if let Some(surface) = self.active_surface_handle() {
                    let _ = surface.scroll_to_bottom();
                }
            }
            FinderTarget::Surface(id) => {
                for ws in &self.tree.workspaces {
                    for screen in &ws.screens {
                        for pane in &screen.panes {
                            if let Some(tab_index) =
                                pane.tabs.iter().position(|tab| tab.surface == id)
                            {
                                self.session.focus_pane(pane.id);
                                self.session.select_tab(Some(pane.id), Some(tab_index), None);
                                if let Some(surface) = self.active_surface_handle() {
                                    let _ = surface.scroll_to_bottom();
                                }
                                return;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Left-click while the finder overlay is open. A click that lands on
    /// a results row focuses that row's target and closes the finder, the
    /// same outcome as pressing Enter on it; a click anywhere else in the
    /// overlay (border, title, query input, filter label) or off it
    /// entirely is a no-op so the user keeps their typed query.
    fn handle_finder_click(&mut self, x: u16, y: u16) -> anyhow::Result<RenderAction> {
        let screen = self.screen;
        let scroll = self.finder.as_ref().map(|f| f.scroll).unwrap_or(0);
        let Some(row) = crate::finder::finder_row_at(screen, x, y, scroll) else {
            return Ok(RenderAction::None);
        };
        let target = match self.finder.as_mut() {
            Some(finder) => {
                finder.ranked().get(row).map(|(item_i, _)| finder.items[*item_i].target)
            }
            None => None,
        };
        let Some(target) = target else { return Ok(RenderAction::None) };
        self.finder = None;
        self.focus_finder_target(target);
        Ok(RenderAction::Draw)
    }

    fn open_rename_tab_prompt(&mut self, pane: Option<PaneId>) {
        let Some(pane) = pane else { return };
        let Some(tab) = self.tree.pane(pane).and_then(|p| p.tabs.get(p.active_tab)) else {
            return;
        };
        let buffer = tab.name.clone().unwrap_or_default();
        self.prompt = Some(Prompt::new("Rename tab", buffer, PromptTarget::Surface(tab.surface)));
    }

    fn open_rename_workspace_prompt(&mut self) {
        let Some(ws) = self.tree.active_workspace() else { return };
        self.prompt =
            Some(Prompt::new("Rename workspace", ws.name.clone(), PromptTarget::Workspace(ws.id)));
    }

    fn open_rename_screen_prompt(&mut self) {
        let Some(ws) = self.tree.active_workspace() else { return };
        let Some(screen) = ws.active_screen_ref() else { return };
        let buffer = screen.name.clone().unwrap_or_default();
        self.prompt = Some(Prompt::new("Rename screen", buffer, PromptTarget::Screen(screen.id)));
    }

    fn browser_tab_size_hint(&self, pane: Option<PaneId>) -> Option<(u16, u16)> {
        match pane {
            Some(pane) => self.pane_areas.iter().find(|area| area.pane == pane).and_then(|area| {
                browser_content_size_for_rect(area.rect, self.config.scrollbar.position)
            }),
            None => self
                .active_pane()
                .and_then(|pane| self.browser_tab_size_hint(Some(pane)))
                .or_else(|| {
                    browser_content_size_for_rect(self.content_area, self.config.scrollbar.position)
                }),
        }
    }

    fn create_browser_tab_for_edit(&mut self, pane: Option<PaneId>) -> anyhow::Result<()> {
        self.session.new_browser_tab(
            "about:blank".to_string(),
            pane,
            self.browser_tab_size_hint(pane),
        )?;
        self.tree = self.session.tree();
        let target_pane = pane.or_else(|| self.active_pane());
        if let Some(pane) = target_pane {
            self.focus_omnibar_with_buffer(pane, String::new(), false);
        }
        Ok(())
    }

    fn active_browser_handle(&self) -> anyhow::Result<SurfaceHandle> {
        let Some(surface) = self.active_surface_handle() else {
            anyhow::bail!("no active surface");
        };
        if surface.kind() != SurfaceKind::Browser {
            anyhow::bail!("active surface is not a browser");
        }
        Ok(surface)
    }

    fn browser_back(&mut self) -> anyhow::Result<()> {
        self.active_browser_handle()?.browser_back()
    }

    fn browser_forward(&mut self) -> anyhow::Result<()> {
        self.active_browser_handle()?.browser_forward()
    }

    fn browser_reload(&mut self) -> anyhow::Result<()> {
        self.active_browser_handle()?.browser_reload()
    }

    fn focus_omnibar(&mut self, pane: PaneId) {
        let Some(surface_id) = self.tree.pane(pane).and_then(|pane| pane.active_surface()) else {
            return;
        };
        let Some(surface) = self.session.surface(surface_id) else { return };
        if surface.kind() != SurfaceKind::Browser {
            return;
        }
        let buffer = surface.browser_url().unwrap_or_default();
        self.focus_omnibar_with_buffer(pane, buffer, true);
    }

    fn focus_omnibar_with_buffer(&mut self, pane: PaneId, buffer: String, select_all: bool) {
        let Some(surface) = self.tree.pane(pane).and_then(|pane| pane.active_surface()) else {
            return;
        };
        if self.tree.surface_kind(surface) != SurfaceKind::Browser {
            return;
        }
        let Some(area) = self.pane_areas.iter().find(|area| area.pane == pane) else {
            return;
        };
        let has_omnibar = if area.surface == surface {
            area.omnibar.is_some()
        } else {
            let (_, omnibar, _, _) =
                pane_parts_for_rect(area.rect, self.config.scrollbar.position, true);
            omnibar.is_some()
        };
        if !has_omnibar {
            return;
        }
        self.omnibar =
            Some(OmnibarState { pane, surface, input: TextInput::new(buffer), select_all });
    }

    fn browser_handle_for_pane(&self, pane: PaneId) -> anyhow::Result<SurfaceHandle> {
        let Some(surface_id) = self.tree.pane(pane).and_then(|pane| pane.active_surface()) else {
            anyhow::bail!("pane has no active surface");
        };
        let Some(surface) = self.session.surface(surface_id) else {
            anyhow::bail!("unknown surface {surface_id}");
        };
        if surface.kind() != SurfaceKind::Browser {
            anyhow::bail!("active surface is not a browser");
        }
        Ok(surface)
    }

    fn browser_copy_url(&mut self, pane: PaneId) {
        let Some(surface_id) = self.tree.pane(pane).and_then(|pane| pane.active_surface()) else {
            return;
        };
        let Some(url) = self.session.surface(surface_id).and_then(|surface| surface.browser_url())
        else {
            return;
        };
        self.copy_with_toast(&url, "Copied URL");
    }

    fn activate_menu(&mut self, action: MenuAction) -> anyhow::Result<()> {
        // `CopySelection` is the one entry that consumes the selection; every
        // other entry would leave the highlight stale on screen.
        if !matches!(action, MenuAction::CopySelection) {
            self.selection = None;
        }
        match action {
            MenuAction::RenameWorkspace(id) => {
                let buffer = self
                    .tree
                    .workspaces
                    .iter()
                    .find(|ws| ws.id == id)
                    .map(|ws| ws.name.clone())
                    .unwrap_or_default();
                self.prompt =
                    Some(Prompt::new("Rename workspace", buffer, PromptTarget::Workspace(id)));
            }
            MenuAction::CloseWorkspace(id) => self.session.close_workspace(id),
            MenuAction::CopyWorkspaceId(id) => {
                if let Some(short_id) =
                    self.tree.workspaces.iter().find(|ws| ws.id == id).map(|ws| ws.short_id.clone())
                {
                    self.copy_short_id(short_id);
                }
            }
            MenuAction::RenameScreen(id) => {
                let buffer = self
                    .tree
                    .workspaces
                    .iter()
                    .flat_map(|ws| ws.screens.iter())
                    .find(|s| s.id == id)
                    .and_then(|s| s.name.clone())
                    .unwrap_or_default();
                self.prompt = Some(Prompt::new("Rename screen", buffer, PromptTarget::Screen(id)));
            }
            MenuAction::CloseScreen(id) => self.session.close_screen(id),
            MenuAction::BrowserBack(id) => {
                let result =
                    self.browser_handle_for_pane(id).and_then(|handle| handle.browser_back());
                self.set_status_from_browser_result(result);
            }
            MenuAction::BrowserForward(id) => {
                let result =
                    self.browser_handle_for_pane(id).and_then(|handle| handle.browser_forward());
                self.set_status_from_browser_result(result);
            }
            MenuAction::BrowserReload(id) => {
                let result =
                    self.browser_handle_for_pane(id).and_then(|handle| handle.browser_reload());
                self.set_status_from_browser_result(result);
            }
            MenuAction::BrowserEditUrl(id) => self.focus_omnibar(id),
            MenuAction::BrowserCopyUrl(id) => self.browser_copy_url(id),
            MenuAction::BrowserActivate(id) => {
                let result =
                    self.browser_handle_for_pane(id).and_then(|handle| handle.browser_activate());
                self.set_status_from_browser_result(result);
            }
            MenuAction::CopySelection => {
                if let Some(sel) = self.selection.filter(|sel| sel.anchor != sel.head) {
                    self.copy_selection(sel);
                } else {
                    self.show_toast("Nothing selected".to_string());
                }
            }
            MenuAction::Paste(id) => {
                self.session.focus_pane(id);
                self.paste_from_clipboard();
            }
            MenuAction::RenameTab(id) => self.open_rename_tab_prompt(Some(id)),
            MenuAction::CopyTabId(id) => {
                if let Some(short_id) = self
                    .tree
                    .pane(id)
                    .and_then(|pane| pane.tabs.get(pane.active_tab))
                    .map(|tab| tab.short_id.clone())
                {
                    self.copy_short_id(short_id);
                }
            }
            MenuAction::CopyPaneId(id) => {
                if let Some(short_id) = self.tree.pane(id).map(|pane| pane.short_id.clone()) {
                    self.copy_short_id(short_id);
                }
            }
            MenuAction::NewTab(id) => self.session.new_tab(Some(id), None)?,
            MenuAction::NewBrowserTab(id) => self.create_browser_tab_for_edit(Some(id))?,
            MenuAction::SplitRight(id) => self.split_pane(id, SplitDir::Right)?,
            MenuAction::SplitDown(id) => self.split_pane(id, SplitDir::Down)?,
            MenuAction::CloseTab(id) => {
                if let Some(surface) = self.tree.pane(id).and_then(|p| p.active_surface()) {
                    self.render_states.remove(&surface);
                    self.session.close_surface(surface);
                }
            }
            MenuAction::ClosePane(id) => self.session.close_pane(id),
        }
        Ok(())
    }

    fn move_focus(&self, dx: i32, dy: i32) {
        let Some(active) = self.active_pane() else { return };
        // Re-derive the layout geometry from the frame's pane areas.
        let layout = mux_core::LayoutResult {
            panes: self.pane_areas.iter().map(|a| (a.pane, a.rect)).collect(),
        };
        if let Some(next) = layout.neighbor(active, dx, dy) {
            self.session.focus_pane(next);
        }
    }

    fn scroll_active(&mut self, delta: isize) {
        if let Some(surface) = self.active_surface_handle() {
            if surface.kind() == SurfaceKind::Browser {
                return;
            }
            let _ = surface.scroll_delta(delta);
        }
    }

    pub fn select_workspace(&mut self, index: Option<usize>, delta: Option<isize>) {
        self.prefix_armed = false;
        self.answer = None;
        self.session.select_workspace(index, delta);
        self.tree = self.session.tree();
        if let Some(ws) = self.tree.active_workspace() {
            if let Some(screen) = ws.active_screen_ref() {
                self.session.focus_pane(screen.active_pane);
            }
        }
        if let Some(surface) = self.active_surface_handle() {
            let _ = surface.scroll_to_bottom();
        }
    }

    pub fn arm_consumption_watch(&mut self, surface: SurfaceId) {
        self.consumption_watch = Some(ConsumptionWatch {
            surface,
            deadline: Instant::now() + Duration::from_millis(1000),
            output_seen: false,
            hint_emitted: false,
        });
    }

    pub fn check_consumption_watch(&mut self) -> bool {
        let Some(watch) = self.consumption_watch.as_mut() else { return false };
        if !watch.hint_emitted && !watch.output_seen && Instant::now() >= watch.deadline {
            watch.hint_emitted = true;
            self.status_message =
                Some("keys reached the pane; the child did not change the screen".to_string());
            true
        } else {
            false
        }
    }

    pub fn write_answer_bytes(&mut self, bytes: &[u8]) {
        let Some(surface_id) = self.active_surface() else { return };
        self.write_answer_bytes_to(surface_id, bytes);
    }

    pub fn write_answer_bytes_to(&mut self, surface_id: SurfaceId, bytes: &[u8]) {
        let Some(surface) = self.session.surface(surface_id) else { return };
        let _ = surface.scroll_to_bottom();
        surface.write_bytes(bytes);
        self.arm_consumption_watch(surface_id);
    }

    fn forward_key(&mut self, key: &KeyEvent) {
        if self
            .active_surface_handle()
            .is_some_and(|surface| surface.kind() == SurfaceKind::Browser)
        {
            self.forward_browser_key(key);
            return;
        }
        // Issue #30: Claude Code (and similar agents) try to read the OS
        // clipboard on Ctrl+V for images, but that often fails inside a
        // nested multiplexer. If the clipboard holds an image, materialize
        // it and paste `@/path.png` so agents can attach the file.
        if is_paste_image_chord(key) {
            if let Some(payload) = crate::clipboard::image_paste_payload() {
                self.paste(&payload);
                return;
            }
            // No image → fall through so text Ctrl+V / agent handlers run.
        }
        // Note: shift+enter is handled by the ghostty keybind
        // `shift+enter=text:\x0a` (in ~/.config/ghostty/config), which
        // sends a raw 0x0A byte. crossterm in raw mode maps 0x0A to
        // Ctrl+J, which the mux-vt key encoder re-encodes as \n — TUIs
        // like opencode bind ctrl+j to "insert newline". We can't
        // intercept shift+enter at the KeyEvent level because crossterm
        // 0.28.1 doesn't parse ghostty's \x1b[27;2;13~ (modifyOtherKeys)
        // sequence and silently drops the event.
        let Some(input) = keys::key_input_from(key) else { return };
        let Some(surface) = self.active_surface_handle() else { return };
        self.encode_buf.clear();
        // New input snaps the viewport back to the live screen.
        let _ = surface.scroll_to_bottom();
        let Some(encoded) = surface.with_terminal(|term| {
            self.encoder.sync_from_terminal(term);
            self.encoder.encode(&input, &mut self.encode_buf)
        }) else {
            return;
        };
        if encoded.is_ok() && !self.encode_buf.is_empty() {
            surface.write_bytes(&self.encode_buf);
            if let Some(id) = self.active_surface() {
                self.arm_consumption_watch(id);
                self.clear_done_state_if_needed(id);
            }
        }
    }

    fn clear_done_state_if_needed(&mut self, surface_id: SurfaceId) {
        let mut was_done = false;
        'outer: for ws in &mut self.tree.workspaces {
            for screen in &mut ws.screens {
                for pane in &mut screen.panes {
                    for tab in &mut pane.tabs {
                        if tab.surface == surface_id {
                            if tab.agent_state == Some(mux_core::AgentState::Done) {
                                tab.agent_state = Some(mux_core::AgentState::Idle);
                                tab.agent_source = Some(mux_core::AgentStateSource::Socket);
                                was_done = true;
                            }
                            break 'outer;
                        }
                    }
                }
            }
        }
        if was_done {
            self.session.clear_done_state(surface_id);
        }
    }

    fn forward_browser_key(&mut self, key: &KeyEvent) {
        if matches!(key.code, KeyCode::Char('l') | KeyCode::Char('L'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            if let Some(pane) = self.active_pane() {
                self.focus_omnibar(pane);
            }
            return;
        }
        let Some((surface_id, surface)) = self.active_surface_with_handle() else { return };
        // A headless/CDP-launched Chrome has no OS clipboard access, so
        // forwarding a literal Ctrl+V keystroke (the fallthrough below)
        // is a silent no-op - Chrome tries its own native paste and finds
        // nothing. Read the clipboard ourselves and insert it instead.
        if matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && key.kind == KeyEventKind::Press
        {
            self.browser_input.enqueue(BrowserInputEvent {
                surface_id,
                surface,
                kind: BrowserInputKind::PasteFromSystemClipboard,
            });
            return;
        }
        if let KeyCode::Char(c) = key.code {
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
            {
                self.browser_input.enqueue(BrowserInputEvent {
                    surface_id,
                    surface,
                    kind: BrowserInputKind::InsertText(c.to_string()),
                });
                return;
            }
        }
        let Some((key_name, code, vk, text)) = browser_key_mapping(key.code) else { return };
        let modifiers = browser_modifiers(key.modifiers);
        let key_event =
            |event_type: &'static str, text: Option<&'static str>| BrowserInputKind::Key {
                event_type,
                key: key_name,
                code,
                windows_virtual_key_code: vk,
                modifiers,
                text,
            };
        self.browser_input.enqueue(BrowserInputEvent {
            surface_id,
            surface: surface.clone(),
            kind: key_event("keyDown", text),
        });
        if key.kind == KeyEventKind::Press {
            self.browser_input.enqueue(BrowserInputEvent {
                surface_id,
                surface,
                kind: key_event("keyUp", None),
            });
        }
    }

    fn paste(&mut self, text: &str) {
        let Some((surface_id, surface)) = self.active_surface_with_handle() else { return };
        if surface.kind() == SurfaceKind::Browser {
            self.browser_input.enqueue(BrowserInputEvent {
                surface_id,
                surface,
                kind: BrowserInputKind::InsertText(text.to_string()),
            });
            return;
        }
        // Host terminal paste of an image often yields empty text. Try the
        // system clipboard image path before no-op'ing (issue #30).
        let text = if text.is_empty() {
            if let Some(payload) = crate::clipboard::image_paste_payload() {
                payload
            } else {
                return;
            }
        } else {
            text.to_string()
        };
        let Some(bracketed) = surface.with_terminal(|t| t.mode(2004, false)) else {
            return;
        };
        if bracketed {
            let mut bytes = Vec::with_capacity(text.len() + 12);
            bytes.extend_from_slice(b"\x1b[200~");
            bytes.extend_from_slice(text.as_bytes());
            bytes.extend_from_slice(b"\x1b[201~");
            surface.write_bytes(&bytes);
        } else {
            surface.write_bytes(text.as_bytes());
        }
    }

    fn pane_area_at(&self, x: u16, y: u16) -> Option<&PaneArea> {
        self.pane_areas.iter().find(|a| a.rect.contains(x, y))
    }

    fn hit_at(&self, x: u16, y: u16) -> Option<Hit> {
        self.hits.iter().find(|(rect, _)| rect.contains(x, y)).map(|(_, hit)| *hit)
    }

    fn omnibar_hit_at(&self, x: u16, y: u16) -> Option<(PaneId, OmnibarHit)> {
        self.pane_areas.iter().find_map(|area| {
            let rect = area.omnibar?;
            if self.surface_kind(area.surface) != SurfaceKind::Browser {
                return None;
            }
            let editing = self
                .omnibar
                .as_ref()
                .is_some_and(|state| state.pane == area.pane && state.surface == area.surface);
            crate::ui::omnibar::hit(rect, x, y, editing).map(|hit| (area.pane, hit))
        })
    }

    fn tab_drop_target_at(&self, x: u16, y: u16) -> Option<(PaneId, usize)> {
        let area = self.pane_areas.iter().find(|area| {
            area.bar.is_some_and(|bar| bar.contains(x, y)) || area.content.contains(x, y)
        })?;
        let pane = self.tree.pane(area.pane)?;
        let len = pane.tabs.len();
        if !area.bar.is_some_and(|bar| bar.contains(x, y)) {
            return Some((area.pane, len));
        }
        let mut tab_hits = self
            .hits
            .iter()
            .filter_map(|(rect, hit)| match hit {
                Hit::Tab { pane, index } if *pane == area.pane => Some((*rect, *index)),
                _ => None,
            })
            .collect::<Vec<_>>();
        tab_hits.sort_by_key(|(rect, index)| (rect.x, *index));
        for (rect, index) in &tab_hits {
            let mid = rect.x + rect.width / 2;
            if x < mid {
                return Some((area.pane, (*index).min(len)));
            }
            if rect.contains(x, y) {
                return Some((area.pane, (index + 1).min(len)));
            }
        }
        Some((area.pane, len))
    }

    fn workspace_drop_target_at(&self, x: u16, y: u16) -> Option<usize> {
        if self.sidebar_width < 3 || x >= self.sidebar_width.saturating_sub(1) {
            return None;
        }
        let len = self.tree.workspaces.len();
        for index in 0..len {
            let start = 2 + index as u16 * 3;
            if y < start {
                return Some(index);
            }
            if y <= start + 1 {
                return Some(if y == start { index } else { index + 1 }.min(len));
            }
        }
        Some(len)
    }

    fn tab_location(&self, surface: SurfaceId) -> Option<(PaneId, usize)> {
        self.tree
            .workspaces
            .iter()
            .flat_map(|ws| ws.screens.iter())
            .flat_map(|screen| screen.panes.iter())
            .find_map(|pane| {
                pane.tabs
                    .iter()
                    .position(|tab| tab.surface == surface)
                    .map(|index| (pane.id, index))
            })
    }

    fn workspace_index(&self, workspace: WorkspaceId) -> Option<usize> {
        self.tree.workspaces.iter().position(|ws| ws.id == workspace)
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) -> anyhow::Result<RenderAction> {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.handle_left_down(mouse.column, mouse.row)
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.handle_left_drag(mouse.column, mouse.row)
            }
            MouseEventKind::Up(MouseButton::Left) => self.handle_left_up(mouse.column, mouse.row),
            MouseEventKind::Down(MouseButton::Middle) => {
                if let Some(area) = self.pane_area_at(mouse.column, mouse.row).copied() {
                    self.session.focus_pane(area.pane);
                }
                self.paste_from_clipboard();
                Ok(RenderAction::Draw)
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if self.prompt.is_some() {
                    self.shake_frames = 6;
                    return Ok(RenderAction::Draw);
                }
                self.open_context_menu(mouse.column, mouse.row);
                Ok(RenderAction::Draw)
            }
            MouseEventKind::Drag(MouseButton::Right) => {
                self.handle_right_drag(mouse.column, mouse.row)
            }
            MouseEventKind::Up(MouseButton::Right) => self.handle_right_up(mouse.column, mouse.row),
            MouseEventKind::Moved => self.handle_hover(mouse.column, mouse.row),
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let down = matches!(mouse.kind, MouseEventKind::ScrollDown);
                self.handle_scroll(mouse.column, mouse.row, down)
            }
            _ => Ok(RenderAction::None),
        }
    }

    /// Whether the cell is over something clickable (any hit, a menu row,
    /// or a dialog button): these render the hand pointer.
    fn is_clickable(&self, x: u16, y: u16) -> bool {
        if let Some(prompt) = &self.prompt {
            return prompt.ok.contains(x, y)
                || prompt.cancel.contains(x, y)
                || prompt.clear.contains(x, y)
                || prompt.input_rect.contains(x, y);
        }
        if let Some(menu) = &self.menu {
            // Everything inside the menu rect is menu territory: only item
            // rows are clickable; border cells never inherit clickability
            // from hits underneath.
            if menu.rect.contains(x, y) {
                return menu.item_at(x, y).is_some();
            }
        }
        if self.omnibar_hit_at(x, y).is_some() {
            return true;
        }
        self.hit_at(x, y).is_some()
    }

    /// Keep the terminal's mouse pointer shape in sync: a hand over
    /// clickable UI, the default elsewhere (OSC 22; terminals without
    /// support ignore it).
    fn sync_pointer_shape(&mut self, x: u16, y: u16) {
        let want_pointer = self.is_clickable(x, y);
        if want_pointer == self.pointer_shape {
            return;
        }
        self.pointer_shape = want_pointer;
        let shape = if want_pointer { "pointer" } else { "default" };
        let lock = self.stdout_lock.clone();
        let _guard = lock.lock().unwrap();
        let mut stdout = std::io::stdout();
        let _ = write!(stdout, "\x1b]22;{shape}\x07");
        let _ = stdout.flush();
    }

    /// Mouse-move: sync the pointer shape, highlight the hovered menu
    /// item, and track the mouse position so tab-bar controls (+, ‹, ›)
    /// and the scrollbar render a hover state. Only redraws when the
    /// hovered element actually changes.
    fn handle_hover(&mut self, x: u16, y: u16) -> anyhow::Result<RenderAction> {
        self.sync_pointer_shape(x, y);
        if let Some(menu) = self.menu.as_mut() {
            if let Some(item) = menu.item_at(x, y) {
                if item != menu.selected {
                    menu.selected = item;
                    return Ok(RenderAction::Draw);
                }
                return Ok(RenderAction::None);
            }
        }
        if self.menu.is_none() && self.prompt.is_none() && self.drag.is_none() {
            let mut over_browser = false;
            if let Some(area) = self
                .pane_areas
                .iter()
                .find(|area| {
                    area.content.contains(x, y)
                        && self.surface_kind(area.surface) == SurfaceKind::Browser
                })
                .copied()
            {
                over_browser = true;
                let editing_same_pane =
                    self.omnibar.as_ref().is_some_and(|state| state.pane == area.pane);
                let status = self.session.surface(area.surface).and_then(|surface| {
                    (surface.kind() == SurfaceKind::Browser).then(|| surface.browser_status())
                });
                if browser_hover_forward_allowed(status.flatten(), editing_same_pane) {
                    let cell = (x.saturating_sub(area.content.x), y.saturating_sub(area.content.y));
                    let next = (area.surface, cell.0, cell.1);
                    if self.last_browser_hover != Some(next) {
                        self.send_browser_mouse(
                            area.surface,
                            area.content,
                            x,
                            y,
                            BrowserMouseDispatch::new("mouseMoved", Some("none"), None),
                        );
                        self.last_browser_hover = Some(next);
                    }
                }
            }
            if !over_browser {
                self.last_browser_hover = None;
            }
        }
        let hoverable = |pos: Option<(u16, u16)>| {
            pos.and_then(|(px, py)| {
                if let Some(answer) = self.answer.as_ref() {
                    return answer.choice_at(px, py).map(|idx| format!("answer:{idx}"));
                }
                self.hit_at(px, py)
                    .filter(|hit| {
                        matches!(
                            hit,
                            Hit::NewTab { .. } | Hit::TabScroll { .. } | Hit::Scrollbar { .. }
                        )
                    })
                    .map(|hit| format!("{hit:?}"))
                    .or_else(|| {
                        self.omnibar_hit_at(px, py)
                            .filter(|(_, hit)| *hit != OmnibarHit::Edit)
                            .map(|(_, hit)| format!("{hit:?}"))
                    })
            })
        };
        let before = hoverable(self.hover);
        let after = hoverable(Some((x, y)));
        self.hover = Some((x, y));
        Ok(if before != after { RenderAction::Draw } else { RenderAction::None })
    }

    fn handle_right_drag(&mut self, x: u16, y: u16) -> anyhow::Result<RenderAction> {
        self.hover = Some((x, y));
        let Some(menu) = self.menu.as_mut() else { return Ok(RenderAction::None) };
        if (x, y) != menu.right_press {
            menu.right_drag_moved = true;
        }
        if let Some(item) = menu.item_at(x, y) {
            if item != menu.selected {
                menu.selected = item;
                return Ok(RenderAction::Draw);
            }
        }
        Ok(RenderAction::None)
    }

    fn handle_right_up(&mut self, x: u16, y: u16) -> anyhow::Result<RenderAction> {
        let Some(menu) = self.menu.take() else { return Ok(RenderAction::None) };
        let plain_open_click = !menu.right_drag_moved && (x, y) == menu.right_press;
        if plain_open_click {
            self.menu = Some(menu);
        } else if let Some(item) = menu.item_at(x, y) {
            let action = menu.items[item];
            self.activate_menu(action)?;
        } else {
            self.menu = Some(menu);
        }
        Ok(RenderAction::Draw)
    }

    fn handle_left_down(&mut self, x: u16, y: u16) -> anyhow::Result<RenderAction> {
        self.drag = None;

        // An open rename dialog captures the click.
        if self.prompt.is_some() {
            self.selection = None;
            return self.handle_prompt_click(x, y);
        }

        // The help overlay sits above the answer/inbox/finder overlays and captures every click.
        if self.help.is_some() {
            self.selection = None;
            return self.handle_help_click(x, y);
        }

        if self.answer.is_some() {
            self.selection = None;
            return self.handle_answer_click(x, y);
        }

        if self.inbox.is_some() {
            return self.handle_inbox_click(x, y);
        }

        // An open finder overlay captures the click: a click on a results
        // row focuses that target and closes the finder; a click in the
        // overlay chrome or off it leaves the finder open so an errant
        // click does not discard the typed query.
        if self.finder.is_some() {
            self.selection = None;
            return self.handle_finder_click(x, y);
        }

        // An open menu captures the click: activate or dismiss. Clicks on
        // the border chrome keep it open without activating. Preserve the
        // active selection until after MenuAction::CopySelection runs.
        if let Some(menu) = self.menu.take() {
            if let Some(item) = menu.item_at(x, y) {
                self.activate_menu(menu.items[item])?;
            } else if menu.rect.contains(x, y) {
                self.menu = Some(menu); // padding click: keep it open
            } else {
                self.selection = None;
            }
            return Ok(RenderAction::Draw);
        }

        self.selection = None;

        if let Some((pane, hit)) = self.omnibar_hit_at(x, y) {
            self.session.focus_pane(pane);
            if let Some(state) = &self.omnibar {
                if state.pane == pane {
                    return Ok(RenderAction::Draw);
                }
                self.omnibar = None;
            }
            match hit {
                OmnibarHit::Back => {
                    let result =
                        self.browser_handle_for_pane(pane).and_then(|handle| handle.browser_back());
                    self.set_status_from_browser_result(result);
                }
                OmnibarHit::Forward => {
                    let result = self
                        .browser_handle_for_pane(pane)
                        .and_then(|handle| handle.browser_forward());
                    self.set_status_from_browser_result(result);
                }
                OmnibarHit::Reload => {
                    let result = self
                        .browser_handle_for_pane(pane)
                        .and_then(|handle| handle.browser_reload());
                    self.set_status_from_browser_result(result);
                }
                OmnibarHit::Edit => self.focus_omnibar(pane),
            }
            return Ok(RenderAction::Draw);
        }

        if let Some(state) = &self.omnibar {
            let editing_rect = self
                .pane_areas
                .iter()
                .find(|area| area.pane == state.pane && area.surface == state.surface)
                .and_then(|area| area.omnibar);
            if !editing_rect.is_some_and(|rect| rect.contains(x, y)) {
                self.omnibar = None;
            }
        }

        if let Some(hit) = self.hit_at(x, y) {
            match hit {
                Hit::Workspace { id, .. } => {
                    self.drag = Some(Drag::WorkspaceArm { workspace: id, at: (x, y) });
                }
                Hit::NewWorkspace => self.new_workspace()?,
                Hit::ScreenEntry { index, .. } => {
                    self.session.select_screen(Some(index), None);
                }
                Hit::NewScreen => self.new_screen()?,
                Hit::Tab { pane, index } => {
                    if let Some(surface) = self
                        .tree
                        .pane(pane)
                        .and_then(|pane| pane.tabs.get(index))
                        .map(|t| t.surface)
                    {
                        self.drag = Some(Drag::TabArm { surface, at: (x, y) });
                    }
                }
                Hit::NewTab { pane } => {
                    self.session.focus_pane(pane);
                    self.session.new_tab(Some(pane), None)?;
                }
                Hit::Scrollbar { surface, track } => {
                    self.start_scrollbar_drag(surface, track, y);
                }
                Hit::SidebarResize => self.drag = Some(Drag::SidebarResize),
                Hit::PaneResize { horizontal, vertical } => {
                    self.drag = Some(Drag::ResizeSplit { horizontal, vertical });
                }
                Hit::TabScroll { pane, delta } => self.scroll_tabs(pane, delta),
                Hit::InboxBadge => self.open_inbox(),
            }
            return Ok(RenderAction::Draw);
        }

        if let Some(area) = self.pane_area_at(x, y).copied() {
            self.session.focus_pane(area.pane);
            if area.content.contains(x, y) {
                if self.surface_kind(area.surface) == SurfaceKind::Browser {
                    self.send_browser_mouse(
                        area.surface,
                        area.content,
                        x,
                        y,
                        BrowserMouseDispatch::new("mousePressed", Some("left"), Some(1)),
                    );
                    self.drag =
                        Some(Drag::Browser { surface: area.surface, content: area.content });
                } else {
                    // Begin a text selection; it becomes visible once the
                    // mouse moves to a second cell.
                    let offset = self.surface_scroll_offset(area.surface);
                    let cell = (x - area.content.x, offset + (y - area.content.y) as u64);
                    self.selection =
                        Some(Selection { surface: area.surface, anchor: cell, head: cell });
                    self.drag = Some(Drag::Select {
                        content: area.content,
                        auto_scroll: None,
                        col: x - area.content.x,
                    });
                }
            }
            return Ok(RenderAction::Draw);
        }
        Ok(RenderAction::None)
    }

    fn handle_left_drag(&mut self, x: u16, y: u16) -> anyhow::Result<RenderAction> {
        match &self.drag {
            Some(Drag::TabArm { surface, at }) => {
                let (surface, at) = (*surface, *at);
                if (x, y) != at {
                    let target = self.tab_drop_target_at(x, y);
                    self.drag = Some(Drag::Tab { surface, target });
                }
                Ok(RenderAction::Draw)
            }
            Some(Drag::Tab { surface, .. }) => {
                let surface = *surface;
                let target = self.tab_drop_target_at(x, y);
                self.drag = Some(Drag::Tab { surface, target });
                Ok(RenderAction::Draw)
            }
            Some(Drag::WorkspaceArm { workspace, at }) => {
                let (workspace, at) = (*workspace, *at);
                if (x, y) != at {
                    let target = self.workspace_drop_target_at(x, y);
                    self.drag = Some(Drag::Workspace { workspace, target });
                }
                Ok(RenderAction::Draw)
            }
            Some(Drag::Workspace { workspace, .. }) => {
                let workspace = *workspace;
                let target = self.workspace_drop_target_at(x, y);
                self.drag = Some(Drag::Workspace { workspace, target });
                Ok(RenderAction::Draw)
            }
            Some(Drag::Select { content, .. }) => {
                let content = *content;
                let cx = x.clamp(content.x, content.x + content.width.saturating_sub(1));
                let cy = y.clamp(content.y, content.y + content.height.saturating_sub(1));
                let offset =
                    self.selection.map(|sel| self.surface_scroll_offset(sel.surface)).unwrap_or(0);
                if let Some(sel) = self.selection.as_mut() {
                    sel.head = (cx - content.x, offset + (cy - content.y) as u64);
                }
                let auto_scroll = if y <= content.y {
                    Some(-1)
                } else if y >= content.y + content.height.saturating_sub(1) {
                    Some(1)
                } else {
                    None
                };
                self.drag = Some(Drag::Select { content, auto_scroll, col: cx - content.x });
                Ok(RenderAction::Draw)
            }
            Some(Drag::Browser { surface, content }) => {
                let (surface, content) = (*surface, *content);
                let cx = x.clamp(content.x, content.x + content.width.saturating_sub(1));
                let cy = y.clamp(content.y, content.y + content.height.saturating_sub(1));
                self.send_browser_mouse(
                    surface,
                    content,
                    cx,
                    cy,
                    BrowserMouseDispatch::new("mouseMoved", Some("left"), Some(1)),
                );
                Ok(RenderAction::Draw)
            }
            Some(Drag::Scrollbar { surface, track, anchor_y, anchor_offset }) => {
                let (surface, track, anchor_y, anchor_offset) =
                    (*surface, *track, *anchor_y, *anchor_offset);
                self.drag_scrollbar(surface, track, anchor_y, anchor_offset, y);
                Ok(RenderAction::Draw)
            }
            Some(Drag::SidebarResize) => {
                if let Some(width) =
                    sidebar_drag_width(&self.config, self.content_area, self.sidebar_width, x)
                {
                    self.sidebar_width_override = Some(width);
                }
                Ok(RenderAction::Draw)
            }
            Some(Drag::ResizeSplit { horizontal, vertical }) => {
                let (horizontal, vertical) = (*horizontal, *vertical);
                if let Some((pane, edge)) = horizontal {
                    self.resize_split(pane, edge, x, y);
                }
                if let Some((pane, edge)) = vertical {
                    self.resize_split(pane, edge, x, y);
                }
                Ok(RenderAction::Draw)
            }
            None => Ok(RenderAction::None),
        }
    }

    fn handle_left_up(&mut self, x: u16, y: u16) -> anyhow::Result<RenderAction> {
        if let Some(Drag::TabArm { surface, .. }) = self.drag {
            self.drag = None;
            if let Some((pane, index)) = self.tab_location(surface) {
                self.session.focus_pane(pane);
                self.session.select_tab(Some(pane), Some(index), None);
            }
            return Ok(RenderAction::Draw);
        }
        if let Some(Drag::Tab { surface, .. }) = self.drag {
            self.drag = None;
            if let Some((pane, index)) = self.tab_drop_target_at(x, y) {
                self.session.move_tab(surface, pane, index);
            }
            return Ok(RenderAction::Draw);
        }
        if let Some(Drag::WorkspaceArm { workspace, .. }) = self.drag {
            self.drag = None;
            if let Some(index) = self.workspace_index(workspace) {
                self.select_workspace(Some(index), None);
            }
            return Ok(RenderAction::Draw);
        }
        if let Some(Drag::Workspace { workspace, .. }) = self.drag {
            self.drag = None;
            if let Some(index) = self.workspace_drop_target_at(x, y) {
                self.session.move_workspace(workspace, index);
            }
            return Ok(RenderAction::Draw);
        }
        if let Some(Drag::Browser { surface, content }) = self.drag {
            self.drag = None;
            let cx = x.clamp(content.x, content.x + content.width.saturating_sub(1));
            let cy = y.clamp(content.y, content.y + content.height.saturating_sub(1));
            self.send_browser_mouse(
                surface,
                content,
                cx,
                cy,
                BrowserMouseDispatch::new("mouseReleased", Some("left"), Some(1)),
            );
            return Ok(RenderAction::Draw);
        }
        let was_select = matches!(self.drag, Some(Drag::Select { .. }));
        let was_drag = self.drag.is_some();
        self.drag = None;
        if !was_select {
            return Ok(if was_drag { RenderAction::Draw } else { RenderAction::None });
        }
        match self.selection {
            Some(sel) if sel.anchor != sel.head => {
                self.copy_selection(sel);
                Ok(RenderAction::Draw)
            }
            _ => {
                // A plain click: no selection to keep.
                self.selection = None;
                Ok(RenderAction::Draw)
            }
        }
    }

    fn handle_clipboard_chord(&mut self, chord: crate::clipboard::ClipboardChord) {
        match chord {
            crate::clipboard::ClipboardChord::Copy => {
                if let Some(sel) = self.selection.filter(|sel| sel.anchor != sel.head) {
                    self.copy_selection(sel);
                } else {
                    self.show_toast("Nothing selected".to_string());
                }
            }
            crate::clipboard::ClipboardChord::Paste => {
                self.paste_from_clipboard();
            }
        }
    }

    fn paste_into_active_target(&mut self, text: &str) -> RenderAction {
        if let Some(prompt) = self.prompt.as_mut() {
            prompt.input.insert_str(text);
            RenderAction::Draw
        } else if let Some(help) = self.help.as_mut() {
            help.input.insert_str(text);
            help.cursor = 0;
            help.scroll = 0;
            RenderAction::Draw
        } else if let Some(finder) = self.finder.as_mut() {
            finder.input.insert_str(text);
            RenderAction::Draw
        } else if let Some(state) = self.omnibar.as_mut() {
            clear_omnibar_selection(state);
            state.input.insert_str(text);
            RenderAction::Draw
        } else {
            self.paste(text);
            RenderAction::None
        }
    }

    fn paste_from_clipboard(&mut self) -> RenderAction {
        self.selection = None;
        let system = crate::clipboard::read_text();
        // `image_paste_payload()` spawns a clipboard tool and writes the PNG
        // to disk, so only probe it once the system clipboard holds no text.
        let image = if system.as_deref().is_none_or(str::is_empty) {
            crate::clipboard::image_paste_payload()
        } else {
            None
        };
        match resolve_paste_text(
            system,
            image,
            self.internal_clipboard.as_deref(),
            crate::clipboard::is_ssh_session(),
        ) {
            PasteText::System(text) => self.paste_into_active_target(&text),
            PasteText::Image(payload) => {
                self.paste(&payload);
                RenderAction::Draw
            }
            PasteText::Internal(text) => {
                // Name the source: over SSH the buffer stands in for a host
                // clipboard no local tool can read.
                self.show_toast("Pasted from mtyx buffer".to_string());
                let _ = self.paste_into_active_target(&text);
                // `paste_into_active_target` returns `None` for a plain pane;
                // force a draw so the toast is visible immediately.
                RenderAction::Draw
            }
            PasteText::Empty => {
                self.show_toast("Clipboard empty".to_string());
                RenderAction::Draw
            }
        }
    }

    fn toggle_mouse_capture(&mut self) {
        self.mouse_capture = !self.mouse_capture;
        self.drag = None;
        let lock = self.stdout_lock.clone();
        let _guard = lock.lock().unwrap();
        let mut stdout = std::io::stdout();
        if self.mouse_capture {
            let _ = stdout.execute(EnableMouseCapture);
        } else {
            let _ = stdout.write_all(TERMINAL_MOUSE_RESET_SEQ);
            let _ = stdout.execute(DisableMouseCapture);
        }
        let _ = stdout.flush();
        drop(_guard);
        if self.mouse_capture {
            self.show_toast("Mouse capture ON".to_string());
        } else {
            self.show_toast_for(
                "Mouse capture OFF — drag & Cmd-C to copy to host (C-b m to restore)".to_string(),
                Duration::from_millis(3500),
            );
        }
    }

    /// Copy the selected text to the host clipboard via OSC 52 (the host
    /// terminal owns the clipboard; this works over SSH too).
    fn copy_selection(&mut self, sel: Selection) {
        let Some(surface) = self.session.surface(sel.surface) else { return };
        let (start, end) = sel.range();
        let Some(text) = surface.with_terminal(|t| t.selection_text_absolute(start, end)).flatten()
        else {
            return;
        };
        if text.is_empty() {
            return;
        }
        self.copy_with_toast(&text, "Copied");
    }

    fn copy_with_toast(&mut self, text: &str, base: &str) {
        let local_ok = self.copy_text_to_clipboard(text);
        let msg = copy_toast_message(base, local_ok, crate::clipboard::is_ssh_session());
        let duration = if local_ok {
            Duration::from_millis(1500)
        } else {
            Duration::from_millis(3500)
        };
        self.show_toast_for(msg, duration);
    }

    fn copy_text_to_clipboard(&mut self, text: &str) -> bool {
        self.internal_clipboard = Some(text.to_string());

        // OSC 52: write to the host terminal's clipboard (ST-terminated, with
        // tmux/screen DCS passthrough). Works over SSH when the outer
        // terminal supports OSC 52.
        let osc52 = crate::clipboard::format_osc52(text);
        let lock = self.stdout_lock.clone();
        let _guard = lock.lock().unwrap();
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(osc52.as_bytes());
        let _ = stdout.flush();
        drop(_guard);

        // Fallback: also write via a system clipboard tool (pbcopy / wl-copy /
        // xclip). OSC 52 silently fails in Apple Terminal.app or when the host
        // denies OSC 52 writes.
        crate::clipboard::write_text(text)
    }

    fn copy_short_id(&mut self, short_id: String) {
        self.copy_with_toast(&short_id, &format!("Copied {short_id}"));
    }

    fn show_toast(&mut self, text: String) {
        self.show_toast_for(text, Duration::from_millis(1500));
    }

    fn show_toast_for(&mut self, text: String, duration: Duration) {
        self.toast = Some(Toast {
            text,
            deadline: Instant::now() + duration,
            dismiss_on_key: false,
        });
    }

    fn show_update_toast(&mut self, text: String) {
        self.toast = Some(Toast {
            text,
            deadline: Instant::now() + Duration::from_secs(10),
            dismiss_on_key: true,
        });
    }

    fn expire_toast(&mut self) -> bool {
        if self.toast.as_ref().is_some_and(|toast| Instant::now() >= toast.deadline) {
            self.toast = None;
            true
        } else {
            false
        }
    }

    /// Whether any workspace or pane currently has a flash pulse within its
    /// visible window — used to keep the event-loop poll timeout short
    /// enough that the pulse reliably disappears on its own.
    fn has_active_flash(&self) -> bool {
        let now = Instant::now();
        self.flashing.values().any(|start| flash_active(now.duration_since(*start)))
            || self.flashing_panes.values().any(|start| flash_active(now.duration_since(*start)))
    }

    /// Drops flash entries whose window has elapsed. Returns true if any
    /// were dropped (i.e. a redraw is needed to visually clear them).
    fn expire_flashes(&mut self) -> bool {
        let now = Instant::now();
        let before = self.flashing.len() + self.flashing_panes.len();
        self.flashing.retain(|_, start| flash_active(now.duration_since(*start)));
        self.flashing_panes.retain(|_, start| flash_active(now.duration_since(*start)));
        (self.flashing.len() + self.flashing_panes.len()) != before
    }

    /// Shift a pane's tab bar left/right. The renderer clamps to the
    /// valid range next frame.
    fn scroll_tabs(&mut self, pane: PaneId, delta: isize) {
        let entry = self.tab_scroll.entry(pane).or_insert(0);
        *entry = entry.saturating_add_signed(delta);
    }

    /// Start a scrollbar drag. Clicking the thumb only anchors; clicking
    /// outside it jumps first, then anchors at the clicked position.
    fn start_scrollbar_drag(&mut self, surface: SurfaceId, track: Rect, y: u16) {
        let Some(handle) = self.session.surface(surface) else { return };
        let jump_delta = handle
            .with_terminal(|t| {
                let sb = t.scrollbar()?;
                let rel_y = y.saturating_sub(track.y).min(track.height.saturating_sub(1));
                let (thumb_y, thumb_len) = thumb_geometry(&sb, track.height);
                let on_thumb = rel_y >= thumb_y && rel_y < thumb_y + thumb_len;
                if on_thumb {
                    return None;
                }
                let denom = track.height.saturating_sub(1).max(1) as f64;
                let frac = (rel_y as f64 / denom).clamp(0.0, 1.0);
                let target = ((sb.total - sb.len) as f64 * frac).round() as i64;
                let delta = target - sb.offset as i64;
                (delta != 0).then_some(delta as isize)
            })
            .flatten();
        if let Some(delta) = jump_delta {
            let _ = handle.scroll_delta(delta);
        }
        let anchor_offset =
            handle.with_terminal(|t| t.scrollbar().map(|scrollbar| scrollbar.offset)).flatten();
        if let Some(anchor_offset) = anchor_offset {
            self.drag = Some(Drag::Scrollbar { surface, track, anchor_y: y, anchor_offset });
        }
    }

    /// Map an anchored scrollbar drag delta to a viewport offset.
    fn drag_scrollbar(
        &mut self,
        surface: SurfaceId,
        track: Rect,
        anchor_y: u16,
        anchor_offset: u64,
        y: u16,
    ) {
        let Some(handle) = self.session.surface(surface) else { return };
        let delta = handle
            .with_terminal(|t| {
                let sb = t.scrollbar()?;
                let (_, thumb_len) = thumb_geometry(&sb, track.height);
                let range = sb.total.saturating_sub(sb.len);
                let travel = track.height.saturating_sub(thumb_len).max(1) as i128;
                let dy = y as i128 - anchor_y as i128;
                let delta = dy * range as i128 / travel;
                let target = (anchor_offset as i128 + delta).clamp(0, range as i128) as i64;
                let current = sb.offset as i64;
                let scroll_delta = target - current;
                (scroll_delta != 0).then_some(scroll_delta as isize)
            })
            .flatten();
        if let Some(delta) = delta {
            let _ = handle.scroll_delta(delta);
        }
    }

    fn resize_focused_split(&mut self, delta: f32) {
        let Some(pane) = self.active_pane() else { return };
        let Some(screen) = self.tree.active_screen() else { return };
        let Some(area) = self.pane_areas.iter().find(|area| area.pane == pane) else {
            return;
        };
        let candidates = [
            (SplitEdge::Right, PaneEdge::Right),
            (SplitEdge::Left, PaneEdge::Left),
            (SplitEdge::Bottom, PaneEdge::Bottom),
            (SplitEdge::Top, PaneEdge::Top),
        ];
        let Some((edge, target)) = candidates
            .into_iter()
            .filter_map(|(split_edge, pane_edge)| {
                split_for_pane_edge(&screen.layout, self.content_area, pane, split_edge)
                    .map(|target| (pane_edge, target))
            })
            .min_by_key(|(_, target)| target.area.width as u32 * target.area.height as u32)
        else {
            return;
        };
        let (current, dir, sign) = match edge {
            PaneEdge::Left => (
                (area.rect.x.saturating_sub(target.area.x)) as f32
                    / target.area.width.max(1) as f32,
                SplitDir::Right,
                -1.0,
            ),
            PaneEdge::Right => (
                (area.rect.x + area.rect.width).saturating_sub(target.area.x) as f32
                    / target.area.width.max(1) as f32,
                SplitDir::Right,
                1.0,
            ),
            PaneEdge::Top => (
                (area.rect.y.saturating_sub(target.area.y)) as f32
                    / target.area.height.max(1) as f32,
                SplitDir::Down,
                -1.0,
            ),
            PaneEdge::Bottom => (
                (area.rect.y + area.rect.height).saturating_sub(target.area.y) as f32
                    / target.area.height.max(1) as f32,
                SplitDir::Down,
                1.0,
            ),
        };
        self.session.set_ratio(target.set_pane, dir, (current + delta * sign).clamp(0.05, 0.95));
    }

    fn resize_split(&mut self, pane: PaneId, edge: PaneEdge, x: u16, y: u16) {
        let Some(screen) = self.tree.active_screen() else { return };
        let split_edge = match edge {
            PaneEdge::Left => SplitEdge::Left,
            PaneEdge::Right => SplitEdge::Right,
            PaneEdge::Top => SplitEdge::Top,
            PaneEdge::Bottom => SplitEdge::Bottom,
        };
        let Some(target) = split_for_pane_edge(&screen.layout, self.content_area, pane, split_edge)
        else {
            return;
        };
        let (coord, start, extent, dir) = match edge {
            PaneEdge::Left => (x, target.area.x, target.area.width, SplitDir::Right),
            PaneEdge::Right => {
                (x.saturating_add(1), target.area.x, target.area.width, SplitDir::Right)
            }
            PaneEdge::Top => (y, target.area.y, target.area.height, SplitDir::Down),
            PaneEdge::Bottom => {
                (y.saturating_add(1), target.area.y, target.area.height, SplitDir::Down)
            }
        };
        if extent == 0 {
            return;
        }
        let ratio = (coord.saturating_sub(start) as f32 / extent as f32).clamp(0.05, 0.95);
        self.session.set_ratio(target.set_pane, dir, ratio);
    }

    fn open_context_menu(&mut self, x: u16, y: u16) {
        self.menu = None;
        self.omnibar = None;
        match self.hit_at(x, y) {
            Some(Hit::Workspace { id, .. }) => {
                self.menu = Some(ContextMenu::at(
                    x,
                    y,
                    vec![
                        MenuAction::RenameWorkspace(id),
                        MenuAction::CopyWorkspaceId(id),
                        MenuAction::CloseWorkspace(id),
                    ],
                ));
                return;
            }
            Some(Hit::ScreenEntry { id, .. }) => {
                self.menu = Some(ContextMenu::at(
                    x,
                    y,
                    vec![MenuAction::RenameScreen(id), MenuAction::CloseScreen(id)],
                ));
                return;
            }
            _ => {}
        }
        if let Some(area) = self.pane_area_at(x, y) {
            let mut items = Vec::new();
            if self.surface_kind(area.surface) == SurfaceKind::Browser {
                items.extend([
                    MenuAction::BrowserBack(area.pane),
                    MenuAction::BrowserForward(area.pane),
                    MenuAction::BrowserReload(area.pane),
                    MenuAction::BrowserEditUrl(area.pane),
                    MenuAction::BrowserCopyUrl(area.pane),
                ]);
                if self.browser_source(area.surface) == Some(BrowserSource::External) {
                    items.push(MenuAction::BrowserActivate(area.pane));
                }
            }
            if self.selection.is_some_and(|sel| sel.anchor != sel.head) {
                items.push(MenuAction::CopySelection);
            }
            items.push(MenuAction::Paste(area.pane));
            items.extend([
                MenuAction::RenameTab(area.pane),
                MenuAction::CopyTabId(area.pane),
                MenuAction::CopyPaneId(area.pane),
                MenuAction::NewTab(area.pane),
                MenuAction::NewBrowserTab(area.pane),
                MenuAction::SplitRight(area.pane),
                MenuAction::SplitDown(area.pane),
                MenuAction::CloseTab(area.pane),
                MenuAction::ClosePane(area.pane),
            ]);
            self.menu = Some(ContextMenu::at(x, y, items));
        }
    }

    fn handle_scroll(&mut self, x: u16, y: u16, down: bool) -> anyhow::Result<RenderAction> {
        if self.help.is_some() {
            let screen = self.screen;
            let inside = crate::help::help_rect(screen).is_some_and(|rect| rect.contains(x, y));
            if inside {
                let rows = crate::help::rows_visible(screen).max(1);
                if let Some(help) = self.help.as_mut() {
                    help.scroll_by(if down { 3 } else { -3 }, rows);
                }
                return Ok(RenderAction::Draw);
            }
            return Ok(RenderAction::None);
        }
        if self.answer.is_some() {
            if let Some(answer) = self.answer.as_mut() {
                if answer.rect.contains(x, y) {
                    answer.move_cursor(if down { 1 } else { -1 });
                    return Ok(RenderAction::Draw);
                }
            }
            return Ok(RenderAction::None);
        }
        if self.inbox.is_some() {
            let screen = self.screen;
            let inside = crate::inbox::inbox_rect(screen).is_some_and(|rect| rect.contains(x, y));
            if inside {
                let rows = crate::inbox::InboxState::rows_visible(screen).max(1);
                if let Some(inbox) = self.inbox.as_mut() {
                    inbox.move_cursor(if down { 1 } else { -1 }, rows);
                }
                return Ok(RenderAction::Draw);
            }
            return Ok(RenderAction::None);
        }
        let Some(area) = self.pane_area_at(x, y).copied() else { return Ok(RenderAction::None) };
        if self.active_pane() != Some(area.pane) {
            self.session.focus_pane(area.pane);
        }
        // Wheel over the tab bar scrolls the tabs, not the terminal.
        if area.bar.is_some_and(|bar| bar.contains(x, y)) {
            self.scroll_tabs(area.pane, if down { 1 } else { -1 });
            return Ok(RenderAction::Draw);
        }
        let (surface_id, _) = (area.surface, area.pane);
        let Some(surface) = self.session.surface(surface_id) else { return Ok(RenderAction::None) };
        if surface.kind() == SurfaceKind::Browser {
            if area.content.contains(x, y) {
                let (px, py) = self.browser_point(area.content, x, y);
                let delta = if down { 3.0 } else { -3.0 } * f64::from(self.cell_pixels.1);
                self.browser_input.enqueue(BrowserInputEvent {
                    surface_id,
                    surface,
                    kind: BrowserInputKind::Wheel { x: px, y: py, delta_y: delta },
                });
                return Ok(RenderAction::Draw);
            }
            return Ok(RenderAction::None);
        }
        let Some(action) = surface.with_terminal(|term| {
            if term.active_screen() == Screen::Alternate && term.mouse_tracking() {
                term.encode_mouse_wheel(down, x as u16, y as u16)
            } else {
                None
            }
        }) else {
            return Ok(RenderAction::None);
        };
        match action {
            Some(mouse_bytes) => {
                surface.write_bytes(&mouse_bytes);
            }
            None => {
                let alternate_no_mouse = surface
                    .with_terminal(|t| {
                        t.active_screen() == Screen::Alternate && !t.mouse_tracking()
                    })
                    .unwrap_or(false);
                if alternate_no_mouse {
                    let _ = surface.scroll_to_bottom();
                    let seq: &[u8] =
                        if down { b"\x1b[B\x1b[B\x1b[B" } else { b"\x1b[A\x1b[A\x1b[A" };
                    surface.write_bytes(seq);
                } else {
                    let _ = surface.scroll_delta(if down { 3 } else { -3 });
                }
            }
        }
        Ok(RenderAction::Draw)
    }

    fn surface_kind(&self, surface: SurfaceId) -> SurfaceKind {
        self.session.surface(surface).map(|surface| surface.kind()).unwrap_or(SurfaceKind::Pty)
    }

    fn browser_source(&self, surface: SurfaceId) -> Option<BrowserSource> {
        self.tree
            .workspaces
            .iter()
            .flat_map(|ws| ws.screens.iter())
            .flat_map(|screen| screen.panes.iter())
            .flat_map(|pane| pane.tabs.iter())
            .find(|tab| tab.surface == surface)
            .and_then(|tab| tab.browser_source)
    }

    fn browser_point(&self, content: Rect, x: u16, y: u16) -> (f64, f64) {
        let col = x.saturating_sub(content.x) as f64 + 0.5;
        let row = y.saturating_sub(content.y) as f64 + 0.5;
        (col * f64::from(self.cell_pixels.0), row * f64::from(self.cell_pixels.1))
    }

    /// Queue a mouse event for the off-loop browser input worker; the
    /// event loop never waits on the CDP/socket round trip.
    fn send_browser_mouse(
        &self,
        surface_id: SurfaceId,
        content: Rect,
        x: u16,
        y: u16,
        dispatch: BrowserMouseDispatch,
    ) {
        let Some(surface) = self.session.surface(surface_id) else { return };
        let (px, py) = self.browser_point(content, x, y);
        self.browser_input.enqueue(BrowserInputEvent {
            surface_id,
            surface,
            kind: BrowserInputKind::Mouse {
                event_type: dispatch.event_type,
                x: px,
                y: py,
                button: dispatch.button,
                click_count: dispatch.click_count,
            },
        });
    }
}

fn browser_modifiers(modifiers: KeyModifiers) -> u32 {
    let mut out = 0;
    if modifiers.contains(KeyModifiers::ALT) {
        out |= 1;
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        out |= 2;
    }
    if modifiers.contains(KeyModifiers::SUPER) {
        out |= 4;
    }
    if modifiers.contains(KeyModifiers::SHIFT) {
        out |= 8;
    }
    out
}

/// Ctrl+V or Alt+V — chords Claude Code uses for image paste on Linux/Windows.
fn is_paste_image_chord(key: &KeyEvent) -> bool {
    if key.kind != KeyEventKind::Press {
        return false;
    }
    if !matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')) {
        return false;
    }
    let mods = key.modifiers;
    // Ctrl+V (Linux / most terminals) or Alt+V (Claude's Windows hint).
    (mods.contains(KeyModifiers::CONTROL) && !mods.contains(KeyModifiers::ALT))
        || (mods.contains(KeyModifiers::ALT) && !mods.contains(KeyModifiers::CONTROL))
}

fn browser_only_action(action: Action) -> bool {
    matches!(
        action,
        Action::BrowserBack
            | Action::BrowserForward
            | Action::BrowserReload
            | Action::BrowserEditUrl
    )
}

fn browser_hover_forward_allowed(status: Option<BrowserStatus>, editing_same_pane: bool) -> bool {
    !editing_same_pane && matches!(status, Some(BrowserStatus::Live))
}

fn clear_omnibar_selection(state: &mut OmnibarState) {
    if state.select_all {
        state.input.clear();
        state.select_all = false;
    }
}

fn rects_intersect(a: Rect, b: Rect) -> bool {
    let ax2 = a.x.saturating_add(a.width);
    let ay2 = a.y.saturating_add(a.height);
    let bx2 = b.x.saturating_add(b.width);
    let by2 = b.y.saturating_add(b.height);
    a.x < bx2 && ax2 > b.x && a.y < by2 && ay2 > b.y
}

fn browser_key_mapping(
    code: KeyCode,
) -> Option<(&'static str, &'static str, u32, Option<&'static str>)> {
    match code {
        KeyCode::Enter => Some(("Enter", "Enter", 13, Some("\r"))),
        KeyCode::Backspace => Some(("Backspace", "Backspace", 8, None)),
        KeyCode::Tab | KeyCode::BackTab => Some(("Tab", "Tab", 9, None)),
        KeyCode::Esc => Some(("Escape", "Escape", 27, None)),
        KeyCode::Left => Some(("ArrowLeft", "ArrowLeft", 37, None)),
        KeyCode::Up => Some(("ArrowUp", "ArrowUp", 38, None)),
        KeyCode::Right => Some(("ArrowRight", "ArrowRight", 39, None)),
        KeyCode::Down => Some(("ArrowDown", "ArrowDown", 40, None)),
        KeyCode::Home => Some(("Home", "Home", 36, None)),
        KeyCode::End => Some(("End", "End", 35, None)),
        KeyCode::PageUp => Some(("PageUp", "PageUp", 33, None)),
        KeyCode::PageDown => Some(("PageDown", "PageDown", 34, None)),
        KeyCode::Delete => Some(("Delete", "Delete", 46, None)),
        _ => None,
    }
}

fn copy_toast_message(base: &str, local_ok: bool, ssh: bool) -> String {
    if local_ok {
        base.to_string()
    } else if ssh {
        format!("{base} (OSC 52; C-b ] to paste, C-b m for host select)")
    } else {
        format!("{base} (OSC 52; C-b ] to paste)")
    }
}

/// What `paste_from_clipboard` sends to the focused target, in priority
/// order: system text, then an image on the system clipboard, then the
/// in-memory copy buffer. The buffer carries a copy across SSH, where no
/// local tool can read the host clipboard, so it is the fallback of last
/// resort and is consulted only over SSH: outside SSH a failed system read
/// means the clipboard is really empty, and stale buffer text must not be
/// pasted.
#[derive(Debug, PartialEq, Eq)]
enum PasteText {
    System(String),
    Image(String),
    Internal(String),
    Empty,
}

fn resolve_paste_text(
    system: Option<String>,
    image: Option<String>,
    internal: Option<&str>,
    ssh: bool,
) -> PasteText {
    if let Some(text) = system.filter(|text| !text.is_empty()) {
        PasteText::System(text)
    } else if let Some(payload) = image {
        PasteText::Image(payload)
    } else if let Some(text) = internal.filter(|text| !text.is_empty() && ssh) {
        PasteText::Internal(text.to_string())
    } else {
        PasteText::Empty
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        browser_content_size_for_rect, browser_hover_forward_allowed, flash_active,
        pane_parts_for_rect,
    };
    use crate::config::ScrollbarPosition;
    use mux_core::{BrowserStatus, Rect};

    #[test]
    fn browser_omnibar_reduces_content_rect_for_graphics_and_input() {
        let rect = Rect { x: 10, y: 4, width: 80, height: 24 };
        let (_bar, omnibar, content, track) =
            pane_parts_for_rect(rect, ScrollbarPosition::Column, true);
        assert_eq!(omnibar, Some(Rect { x: 11, y: 5, width: 77, height: 1 }));
        assert_eq!(content, Rect { x: 11, y: 6, width: 77, height: 21 });
        assert_eq!(track, Some(Rect { x: 88, y: 5, width: 1, height: 22 }));
    }

    #[test]
    fn browser_omnibar_degrades_gracefully_with_one_content_row() {
        let rect = Rect { x: 0, y: 0, width: 20, height: 3 };
        let (_bar, omnibar, content, _track) =
            pane_parts_for_rect(rect, ScrollbarPosition::Border, true);
        assert_eq!(omnibar, None);
        assert_eq!(content, Rect { x: 1, y: 1, width: 18, height: 1 });
    }

    #[test]
    fn browser_tab_size_hint_uses_omnibar_reduced_content() {
        let rect = Rect { x: 10, y: 4, width: 80, height: 24 };
        assert_eq!(browser_content_size_for_rect(rect, ScrollbarPosition::Column), Some((77, 21)));
    }

    #[test]
    fn hover_forwarding_only_runs_for_live_non_editing_browser() {
        assert!(browser_hover_forward_allowed(Some(BrowserStatus::Live), false));
        assert!(!browser_hover_forward_allowed(Some(BrowserStatus::Live), true));
        assert!(!browser_hover_forward_allowed(Some(BrowserStatus::Starting), false));
        assert!(!browser_hover_forward_allowed(
            Some(BrowserStatus::Failed("boom".to_string())),
            false
        ));
        assert!(!browser_hover_forward_allowed(None, false));
    }

    #[test]
    fn flash_active_within_window() {
        assert!(flash_active(Duration::from_millis(0)));
        assert!(flash_active(Duration::from_millis(499)));
    }

    #[test]
    fn flash_active_expired_at_or_after_duration() {
        assert!(!flash_active(Duration::from_millis(500)));
        assert!(!flash_active(Duration::from_secs(2)));
    }

    #[test]
    fn consumption_watch_fires_hint_after_deadline_when_no_output() {
        use std::time::Instant;
        use super::ConsumptionWatch;

        let mut watch = ConsumptionWatch {
            surface: 1,
            deadline: Instant::now() - Duration::from_millis(10),
            output_seen: false,
            hint_emitted: false,
        };
        assert!(!watch.hint_emitted && !watch.output_seen && Instant::now() >= watch.deadline);
        watch.hint_emitted = true;

        let watch_seen = ConsumptionWatch {
            surface: 1,
            deadline: Instant::now() - Duration::from_millis(10),
            output_seen: true,
            hint_emitted: false,
        };
        assert!(!(!watch_seen.hint_emitted && !watch_seen.output_seen && Instant::now() >= watch_seen.deadline));
    }

    #[test]
    fn terminal_mouse_reset_sequence_disables_all_tracking_modes_including_1003() {
        let seq = std::str::from_utf8(super::TERMINAL_MOUSE_RESET_SEQ).unwrap();
        assert!(seq.contains("\x1b]22;default\x07"), "must reset pointer shape");
        assert!(seq.contains("\x1b[?1000l"), "must disable normal mouse tracking (1000)");
        assert!(seq.contains("\x1b[?1002l"), "must disable button-event mouse tracking (1002)");
        assert!(seq.contains("\x1b[?1003l"), "must disable any-event mouse tracking (1003)");
        assert!(seq.contains("\x1b[?1015l"), "must disable urxvt mouse mode (1015)");
        assert!(seq.contains("\x1b[?1006l"), "must disable SGR extended mouse mode (1006)");
    }

    #[test]
    fn copy_toast_message_reports_ssh_and_local_fallback_accurately() {
        assert_eq!(super::copy_toast_message("Copied", true, false), "Copied");
        assert_eq!(super::copy_toast_message("Copied", true, true), "Copied");
        assert_eq!(
            super::copy_toast_message("Copied", false, false),
            "Copied (OSC 52; C-b ] to paste)"
        );
        assert_eq!(
            super::copy_toast_message("Copied", false, true),
            "Copied (OSC 52; C-b ] to paste, C-b m for host select)"
        );
    }

    #[test]
    fn resolve_paste_text_prefers_nonempty_system_text() {
        use super::PasteText;
        assert_eq!(
            super::resolve_paste_text(
                Some("sys".to_string()),
                Some("@/tmp/img.png".to_string()),
                Some("internal"),
                true
            ),
            PasteText::System("sys".to_string())
        );
        // Empty system text is treated as absent (same rule the contributor had).
        assert_eq!(
            super::resolve_paste_text(Some(String::new()), None, Some("internal"), true),
            PasteText::Internal("internal".to_string())
        );
    }

    #[test]
    fn image_paste_beats_internal_buffer_even_over_ssh() {
        use super::PasteText;
        assert_eq!(
            super::resolve_paste_text(None, Some("@/tmp/img.png".to_string()), Some("internal"), true),
            PasteText::Image("@/tmp/img.png".to_string())
        );
    }

    #[test]
    fn internal_buffer_is_pasted_only_over_ssh() {
        use super::PasteText;
        assert_eq!(
            super::resolve_paste_text(None, None, Some("internal"), true),
            PasteText::Internal("internal".to_string())
        );
        // Outside SSH a failed system read means empty: never serve the buffer.
        assert_eq!(
            super::resolve_paste_text(None, None, Some("internal"), false),
            PasteText::Empty
        );
        assert_eq!(super::resolve_paste_text(None, None, Some(""), true), PasteText::Empty);
        assert_eq!(super::resolve_paste_text(None, None, None, false), PasteText::Empty);
    }
}
