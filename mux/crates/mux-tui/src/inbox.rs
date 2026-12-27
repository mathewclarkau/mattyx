//! Interactive agent attention triage: priority-ordered attention jump
//! (`Ctrl-b !` / `Alt-!`) and the scrollable Attention & Notification Inbox
//! overlay (`Ctrl-b N`).
//!
//! Modeled after [`crate::finder`] — pure state and geometry helpers over
//! [`TreeView`] and [`NotificationItem`] with zero external crate additions.

use std::collections::{HashMap, HashSet};

use mux_core::{AgentState, PaneId, Rect, SurfaceId, WorkspaceId};
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};
use ratatui::Frame;

use crate::session::{NotificationItem, TreeView};
use crate::ui::truncate;

/// Priority tier for 1-keystroke Attention Jump (`blocked > unread > done`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AttentionPriority {
    Blocked = 0,
    Unread = 1,
    Done = 2,
}

/// One surface that currently warrants operator attention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttentionTarget {
    pub workspace_index: usize,
    pub workspace_id: WorkspaceId,
    pub screen_index: usize,
    pub pane_id: PaneId,
    pub tab_index: usize,
    pub surface: SurfaceId,
    pub priority: AttentionPriority,
    pub label: String,
    pub message: Option<String>,
}

/// Collect every surface needing attention across all workspaces, screens,
/// panes, and tabs, ordered by `Blocked` -> `Unread` -> `Done`, preserving
/// tree order within each tier.
pub fn collect_attention_targets(
    tree: &TreeView,
    unread: &[NotificationItem],
) -> Vec<AttentionTarget> {
    let mut latest_unread: HashMap<SurfaceId, &NotificationItem> = HashMap::new();
    for item in unread.iter().filter(|n| n.unread) {
        latest_unread
            .entry(item.surface)
            .and_modify(|existing| {
                if item.id > existing.id {
                    *existing = item;
                }
            })
            .or_insert(item);
    }

    let mut targets = Vec::new();
    for (ws_idx, ws) in tree.workspaces.iter().enumerate() {
        for (screen_idx, screen) in ws.screens.iter().enumerate() {
            for pane in &screen.panes {
                for (tab_idx, tab) in pane.tabs.iter().enumerate() {
                    let unread_item = latest_unread.get(&tab.surface).copied();
                    let priority = if tab.agent_state == Some(AgentState::Blocked) {
                        AttentionPriority::Blocked
                    } else if unread_item.is_some() {
                        AttentionPriority::Unread
                    } else if tab.agent_state == Some(AgentState::Done) {
                        AttentionPriority::Done
                    } else {
                        continue;
                    };

                    let tab_title = tab
                        .name
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| (!tab.title.is_empty()).then_some(tab.title.as_str()))
                        .unwrap_or("shell");
                    let label = format!("{} · {tab_title}", ws.name);
                    let message = tab
                        .agent_message
                        .as_deref()
                        .map(collapse_whitespace)
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            unread_item
                                .map(notification_snippet)
                                .filter(|s| !s.is_empty())
                        });

                    targets.push(AttentionTarget {
                        workspace_index: ws_idx,
                        workspace_id: ws.id,
                        screen_index: screen_idx,
                        pane_id: pane.id,
                        tab_index: tab_idx,
                        surface: tab.surface,
                        priority,
                        label,
                        message,
                    });
                }
            }
        }
    }

    // Stable sort keeps workspace -> screen -> pane -> tab order inside each tier.
    targets.sort_by_key(|target| target.priority);
    targets
}

/// Select the next attention target to jump to given the currently focused
/// surface. If `current_surface` is already in `targets`, advances to the
/// next entry (wrapping around); otherwise picks the highest-priority entry.
pub fn next_attention_target(
    targets: &[AttentionTarget],
    current_surface: Option<SurfaceId>,
) -> Option<(usize, &AttentionTarget)> {
    if targets.is_empty() {
        return None;
    }
    let next_idx = match current_surface
        .and_then(|cur| targets.iter().position(|t| t.surface == cur))
    {
        Some(pos) => (pos + 1) % targets.len(),
        None => 0,
    };
    Some((next_idx, &targets[next_idx]))
}

/// Format the transient toast shown after an attention jump.
pub fn attention_toast_message(target: &AttentionTarget, index: usize, total: usize) -> String {
    let pos = format!("{}/{total}", index + 1);
    match target.priority {
        AttentionPriority::Blocked => {
            format!("Blocked ({pos}): {} — C-b a to answer", truncate(&target.label, 32))
        }
        AttentionPriority::Unread => match target.message.as_deref() {
            Some(msg) if !msg.is_empty() => {
                format!(
                    "Unread ({pos}): {} — {}",
                    truncate(&target.label, 24),
                    truncate(msg, 32)
                )
            }
            _ => format!("Unread ({pos}): {}", truncate(&target.label, 36)),
        },
        AttentionPriority::Done => {
            format!("Done ({pos}): {}", truncate(&target.label, 36))
        }
    }
}

/// What kind of entry an inbox row represents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboxItemKind {
    BlockedAgent,
    Notification { id: u64, timestamp_ms: u64 },
}

/// One row in the Attention & Notification Inbox overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxItem {
    pub kind: InboxItemKind,
    pub surface: SurfaceId,
    pub workspace_name: String,
    pub pane_label: String,
    pub snippet: String,
}

/// Scrollable state for the Attention & Notification Inbox overlay.
#[derive(Debug, Clone)]
pub struct InboxState {
    pub cursor: usize,
    pub scroll: usize,
    pub items: Vec<InboxItem>,
}

impl InboxState {
    pub fn new(items: Vec<InboxItem>) -> Self {
        InboxState { cursor: 0, scroll: 0, items }
    }

    pub fn set_items(&mut self, items: Vec<InboxItem>) {
        self.items = items;
        let len = self.items.len();
        if len == 0 {
            self.cursor = 0;
            self.scroll = 0;
        } else {
            if self.cursor >= len {
                self.cursor = len - 1;
            }
            if self.scroll > self.cursor {
                self.scroll = self.cursor;
            }
            let max_scroll = len.saturating_sub(1);
            if self.scroll > max_scroll {
                self.scroll = max_scroll;
            }
        }
    }

    pub fn rows_visible(screen: Rect) -> usize {
        inbox_rect(screen)
            .map(|rect| rect.height.saturating_sub(ROWS_TOP_OFFSET + 1) as usize)
            .unwrap_or(0)
    }

    pub fn move_cursor(&mut self, delta: isize, rows_visible: usize) {
        let len = self.items.len();
        if len == 0 {
            self.cursor = 0;
            self.scroll = 0;
            return;
        }
        let next = (self.cursor as isize + delta).rem_euclid(len as isize) as usize;
        self.cursor = next.min(len - 1);
        self.clamp_scroll(rows_visible);
    }

    pub fn clamp_scroll(&mut self, rows_visible: usize) {
        let len = self.items.len();
        if len == 0 {
            self.scroll = 0;
            return;
        }
        let visible = rows_visible.max(1).min(len);
        let max_scroll = len - visible;
        if self.cursor >= self.scroll + visible {
            self.scroll = self.cursor + 1 - visible;
        }
        if self.cursor < self.scroll {
            self.scroll = self.cursor;
        }
        if self.scroll > max_scroll {
            self.scroll = max_scroll;
        }
    }

    pub fn selected(&self) -> Option<&InboxItem> {
        self.items.get(self.cursor)
    }

    pub fn counts(&self) -> (usize, usize) {
        let mut blocked = 0;
        let mut unread = 0;
        for item in &self.items {
            match item.kind {
                InboxItemKind::BlockedAgent => blocked += 1,
                InboxItemKind::Notification { .. } => unread += 1,
            }
        }
        (blocked, unread)
    }
}

/// Build the inbox item list: blocked agents first (in tree order), followed
/// by unread durable notifications ordered newest first (descending `id`).
pub fn build_inbox_items(tree: &TreeView, notifications: &[NotificationItem]) -> Vec<InboxItem> {
    let mut surface_ctx: HashMap<SurfaceId, (String, String)> = HashMap::new();
    let mut latest_unread: HashMap<SurfaceId, &NotificationItem> = HashMap::new();
    for item in notifications.iter().filter(|n| n.unread) {
        latest_unread
            .entry(item.surface)
            .and_modify(|existing| {
                if item.id > existing.id {
                    *existing = item;
                }
            })
            .or_insert(item);
    }

    let mut items = Vec::new();
    for ws in &tree.workspaces {
        for screen in &ws.screens {
            for pane in &screen.panes {
                for tab in &pane.tabs {
                    let pane_label = tab
                        .name
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| (!tab.title.is_empty()).then_some(tab.title.as_str()))
                        .unwrap_or_else(|| pane.display_name())
                        .to_string();
                    surface_ctx.insert(tab.surface, (ws.name.clone(), pane_label.clone()));

                    if tab.agent_state == Some(AgentState::Blocked) {
                        let snippet = tab
                            .agent_message
                            .as_deref()
                            .map(collapse_whitespace)
                            .filter(|s| !s.is_empty())
                            .or_else(|| {
                                latest_unread
                                    .get(&tab.surface)
                                    .copied()
                                    .map(notification_snippet)
                                    .filter(|s| !s.is_empty())
                            })
                            .unwrap_or_else(|| "Waiting for input".to_string());
                        items.push(InboxItem {
                            kind: InboxItemKind::BlockedAgent,
                            surface: tab.surface,
                            workspace_name: ws.name.clone(),
                            pane_label,
                            snippet,
                        });
                    }
                }
            }
        }
    }

    let mut unread: Vec<&NotificationItem> = notifications.iter().filter(|n| n.unread).collect();
    // Newest first by daemon-global monotonic notification id.
    unread.sort_by(|a, b| b.id.cmp(&a.id));
    for n in unread {
        let (workspace_name, pane_label) = surface_ctx
            .get(&n.surface)
            .cloned()
            .unwrap_or_else(|| ("session".to_string(), format!("surface:{}", n.surface)));
        let snippet = notification_snippet(n);
        items.push(InboxItem {
            kind: InboxItemKind::Notification { id: n.id, timestamp_ms: n.timestamp_ms },
            surface: n.surface,
            workspace_name,
            pane_label,
            snippet: if snippet.is_empty() { "(notification)".to_string() } else { snippet },
        });
    }

    items
}

/// Set of surfaces that have at least one unread notification.
pub fn unread_surface_set(notifications: &[NotificationItem]) -> HashSet<SurfaceId> {
    notifications.iter().filter(|n| n.unread).map(|n| n.surface).collect()
}

fn notification_snippet(item: &NotificationItem) -> String {
    let title = collapse_whitespace(&item.title);
    let body = collapse_whitespace(&item.body);
    match (title.is_empty(), body.is_empty()) {
        (false, false) => format!("{title}: {body}"),
        (false, true) => title,
        (true, false) => body,
        (true, true) => String::new(),
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Y offset of the first item row inside the inbox overlay box.
const ROWS_TOP_OFFSET: u16 = 4;

/// Centered rectangle for the inbox overlay, or `None` when the terminal is
/// too small to draw it safely.
pub fn inbox_rect(screen: Rect) -> Option<Rect> {
    let width = 76u16.min(screen.width.saturating_sub(2)).max(34);
    let height = 16u16.min(screen.height.saturating_sub(2)).max(6);
    if screen.width < width || screen.height < height {
        return None;
    }
    Some(Rect {
        x: (screen.width - width) / 2,
        y: (screen.height - height) / 2,
        width,
        height,
    })
}

/// Map a screen-space click to the inbox row index it lands on, accounting
/// for the viewport scroll offset.
pub fn inbox_row_at(screen: Rect, x: u16, y: u16, scroll: usize) -> Option<usize> {
    let rect = inbox_rect(screen)?;
    if !rect.contains(x, y) {
        return None;
    }
    let rows_y = rect.y + ROWS_TOP_OFFSET;
    let rows_h = rect.height.saturating_sub(ROWS_TOP_OFFSET + 1);
    if y < rows_y || y >= rows_y + rows_h {
        return None;
    }
    Some(scroll + (y - rows_y) as usize)
}

/// Render the Attention & Notification Inbox overlay.
pub fn draw(app: &mut crate::app::App, frame: &mut Frame) {
    let area = frame.area();
    let screen = Rect { x: area.x, y: area.y, width: area.width, height: area.height };
    let Some(rect) = inbox_rect(screen) else { return };
    let Some(inbox) = app.inbox.as_mut() else { return };

    let rows_h = rect.height.saturating_sub(ROWS_TOP_OFFSET + 1) as usize;
    inbox.clamp_scroll(rows_h);

    let x = rect.x;
    let y = rect.y;
    let width = rect.width;
    let height = rect.height;
    let inner_w = width.saturating_sub(2) as usize;

    let base = Style::default().bg(Color::Indexed(236)).fg(Color::Indexed(252));
    let dim = base.fg(Color::Indexed(244));
    let border = base.fg(Color::Indexed(244));
    let title_style = base.fg(Color::Indexed(255)).add_modifier(Modifier::BOLD);
    let selected_style = Style::default()
        .bg(Color::Indexed(242))
        .fg(Color::Indexed(255))
        .add_modifier(Modifier::BOLD);

    let (blocked_count, unread_count) = inbox.counts();
    let summary = match (blocked_count, unread_count) {
        (0, 0) => "all clear".to_string(),
        (b, 0) => format!("{b} blocked"),
        (0, u) => format!("{u} unread"),
        (b, u) => format!("{b} blocked · {u} unread"),
    };
    let hint = "j/k move  Enter jump+ack  c clear  C clear all  Esc/q close";

    let buf = frame.buffer_mut();
    for dy in 0..height {
        for dx in 0..width {
            set_cell(buf, x + dx, y + dy, " ", base);
        }
    }
    draw_border(buf, x, y, width, height, border);

    buf.set_stringn(x + 2, y + 1, "Attention Inbox", inner_w.saturating_sub(2), title_style);
    let sum_w = summary.chars().count() as u16;
    if sum_w + 4 < width {
        let sx = x + width - sum_w - 2;
        let sum_style = if blocked_count > 0 {
            base.fg(Color::Red).add_modifier(Modifier::BOLD)
        } else if unread_count > 0 {
            base.fg(Color::Yellow)
        } else {
            dim
        };
        buf.set_stringn(sx, y + 1, &summary, sum_w as usize, sum_style);
    }

    buf.set_stringn(x + 2, y + 2, &truncate(hint, inner_w.saturating_sub(2)), inner_w, dim);

    // Subtle divider row separating chrome from rows.
    for col in x + 1..x + width - 1 {
        set_cell(buf, col, y + 3, "─", base.fg(Color::Indexed(239)));
    }

    let rows_y = y + ROWS_TOP_OFFSET;
    if inbox.items.is_empty() {
        if rows_h > 0 {
            buf.set_stringn(
                x + 2,
                rows_y,
                &truncate("No blocked agents or unread notifications.", inner_w.saturating_sub(2)),
                inner_w.saturating_sub(2),
                dim,
            );
        }
        return;
    }

    for (idx, item) in inbox.items.iter().enumerate().skip(inbox.scroll).take(rows_h) {
        let row_y = rows_y + (idx - inbox.scroll) as u16;
        let is_selected = idx == inbox.cursor;
        let row_style = if is_selected { selected_style } else { base };
        for dx in 0..inner_w as u16 {
            set_cell(buf, x + 1 + dx, row_y, " ", row_style);
        }

        let (glyph, glyph_color) = match item.kind {
            InboxItemKind::BlockedAgent => ("!", Color::Red),
            InboxItemKind::Notification { .. } => ("•", Color::Yellow),
        };
        let glyph_style = row_style.fg(glyph_color).add_modifier(Modifier::BOLD);
        buf.set_stringn(x + 2, row_y, glyph, 1, glyph_style);

        let context = format!("{} · {}", item.workspace_name, item.pane_label);
        let avail = inner_w.saturating_sub(4);
        let ctx_budget = avail.min(28);
        let ctx_str = truncate(&context, ctx_budget);
        let ctx_w = ctx_str.chars().count();
        buf.set_stringn(x + 4, row_y, &ctx_str, ctx_w, row_style);

        let rem = avail.saturating_sub(ctx_w);
        if rem > 3 && !item.snippet.is_empty() {
            let sep_x = x + 4 + ctx_w as u16;
            let snippet_style = if is_selected { row_style } else { dim };
            let snippet = format!(" — {}", truncate(&item.snippet, rem.saturating_sub(3)));
            buf.set_stringn(sep_x, row_y, &snippet, rem, snippet_style);
        }
    }
}

fn set_cell(buf: &mut Buffer, x: u16, y: u16, symbol: &str, style: Style) {
    let cell = &mut buf[(x, y)];
    cell.reset();
    cell.set_symbol(symbol).set_style(style);
}

fn draw_border(buf: &mut Buffer, x: u16, y: u16, w: u16, h: u16, style: Style) {
    if w < 2 || h < 2 {
        return;
    }
    let x0 = x;
    let y0 = y;
    let x1 = x + w - 1;
    let y1 = y + h - 1;
    for col in x0 + 1..x1 {
        set_cell(buf, col, y0, "─", style);
        set_cell(buf, col, y1, "─", style);
    }
    for row in y0 + 1..y1 {
        set_cell(buf, x0, row, "│", style);
        set_cell(buf, x1, row, "│", style);
    }
    set_cell(buf, x0, y0, "┌", style);
    set_cell(buf, x1, y0, "┐", style);
    set_cell(buf, x0, y1, "└", style);
    set_cell(buf, x1, y1, "┘", style);
}

#[cfg(test)]
mod tests {
    use super::*;
    use mux_core::{AgentStateSource, Node, SurfaceKind};

    use crate::session::tree::{PaneView, ScreenView, TabView, WorkspaceView};

    fn make_tab(
        surface: SurfaceId,
        title: &str,
        state: Option<AgentState>,
        message: Option<&str>,
    ) -> TabView {
        TabView {
            surface,
            short_id: surface.to_string(),
            name: None,
            title: title.to_string(),
            cwd: None,
            agent_state: state,
            agent_source: state.map(|_| AgentStateSource::Hook),
            agent_session: None,
            agent_name: None,
            agent_message: message.map(str::to_string),
            kind: SurfaceKind::Pty,
            browser_source: None,
            browser_frames_stalled: false,
        }
    }

    fn make_tree() -> TreeView {
        TreeView {
            active_workspace: 0,
            workspaces: vec![
                WorkspaceView {
                    id: 1,
                    short_id: "1".into(),
                    name: "alpha".into(),
                    color: None,
                    icon: None,
                    active_screen: 0,
                    screens: vec![ScreenView {
                        id: 10,
                        name: None,
                        layout: Node::Leaf(100),
                        active_pane: 100,
                        zoomed: None,
                        panes: vec![PaneView {
                            id: 100,
                            short_id: "100".into(),
                            name: None,
                            active_tab: 0,
                            worktrees: vec![],
                            tabs: vec![
                                make_tab(1000, "idle-shell", Some(AgentState::Idle), None),
                                make_tab(1001, "done-agent", Some(AgentState::Done), None),
                                make_tab(1002, "notify-shell", Some(AgentState::Working), None),
                            ],
                        }],
                    }],
                },
                WorkspaceView {
                    id: 2,
                    short_id: "2".into(),
                    name: "beta".into(),
                    color: None,
                    icon: None,
                    active_screen: 0,
                    screens: vec![ScreenView {
                        id: 20,
                        name: None,
                        layout: Node::Leaf(200),
                        active_pane: 200,
                        zoomed: None,
                        panes: vec![PaneView {
                            id: 200,
                            short_id: "200".into(),
                            name: None,
                            active_tab: 0,
                            worktrees: vec![],
                            tabs: vec![
                                make_tab(
                                    2000,
                                    "claude",
                                    Some(AgentState::Blocked),
                                    Some("Approve git push?"),
                                ),
                                make_tab(2001, "codex", Some(AgentState::Blocked), None),
                            ],
                        }],
                    }],
                },
            ],
        }
    }

    fn notif(id: u64, surface: SurfaceId, title: &str, body: &str, unread: bool) -> NotificationItem {
        NotificationItem {
            id,
            surface,
            title: title.to_string(),
            body: body.to_string(),
            timestamp_ms: id * 1000,
            unread,
        }
    }

    #[test]
    fn attention_targets_prioritize_blocked_then_unread_then_done() {
        let tree = make_tree();
        let unread = vec![notif(1, 1002, "Build", "tests failed", true)];
        let targets = collect_attention_targets(&tree, &unread);
        let ordered: Vec<(SurfaceId, AttentionPriority)> =
            targets.iter().map(|t| (t.surface, t.priority)).collect();
        assert_eq!(
            ordered,
            vec![
                (2000, AttentionPriority::Blocked),
                (2001, AttentionPriority::Blocked),
                (1002, AttentionPriority::Unread),
                (1001, AttentionPriority::Done),
            ]
        );
        assert_eq!(targets[0].message.as_deref(), Some("Approve git push?"));
        assert_eq!(targets[2].message.as_deref(), Some("Build: tests failed"));
    }

    #[test]
    fn attention_jump_cycles_across_targets_and_wraps() {
        let tree = make_tree();
        let unread = vec![notif(1, 1002, "Build", "tests failed", true)];
        let targets = collect_attention_targets(&tree, &unread);

        // From an unrelated surface, starts at index 0 (highest priority).
        let (i0, t0) = next_attention_target(&targets, Some(1000)).unwrap();
        assert_eq!((i0, t0.surface), (0, 2000));

        // Cycling advances through all targets and wraps back to 0.
        let (i1, t1) = next_attention_target(&targets, Some(2000)).unwrap();
        assert_eq!((i1, t1.surface), (1, 2001));
        let (i2, t2) = next_attention_target(&targets, Some(2001)).unwrap();
        assert_eq!((i2, t2.surface), (2, 1002));
        let (i3, t3) = next_attention_target(&targets, Some(1002)).unwrap();
        assert_eq!((i3, t3.surface), (3, 1001));
        let (i4, t4) = next_attention_target(&targets, Some(1001)).unwrap();
        assert_eq!((i4, t4.surface), (0, 2000));

        assert!(next_attention_target(&[], Some(1000)).is_none());
    }

    #[test]
    fn attention_toast_hints_answer_mode_for_blocked_targets() {
        let tree = make_tree();
        let targets = collect_attention_targets(&tree, &[]);
        let toast = attention_toast_message(&targets[0], 0, targets.len());
        assert!(toast.contains("Blocked (1/3)"), "got: {toast}");
        assert!(toast.contains("C-b a"), "blocked toast should hint C-b a, got: {toast}");
    }

    #[test]
    fn build_inbox_items_puts_blocked_first_and_notifications_newest_first() {
        let tree = make_tree();
        let notifs = vec![
            notif(1, 1000, "Old", "first", true),
            notif(2, 1002, "Read", "already acked", false),
            notif(5, 1002, "New", "latest\nmultiline", true),
        ];
        let items = build_inbox_items(&tree, &notifs);
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].kind, InboxItemKind::BlockedAgent);
        assert_eq!(items[0].surface, 2000);
        assert_eq!(items[0].snippet, "Approve git push?");
        assert_eq!(items[1].kind, InboxItemKind::BlockedAgent);
        assert_eq!(items[1].surface, 2001);
        assert_eq!(items[1].snippet, "Waiting for input");
        assert_eq!(items[2].kind, InboxItemKind::Notification { id: 5, timestamp_ms: 5000 });
        assert_eq!(items[2].snippet, "New: latest multiline");
        assert_eq!(items[3].kind, InboxItemKind::Notification { id: 1, timestamp_ms: 1000 });
        assert_eq!(items[3].snippet, "Old: first");
    }

    #[test]
    fn inbox_navigation_scroll_and_hit_testing_agree() {
        let screen = Rect { x: 0, y: 0, width: 100, height: 40 };
        let rect = inbox_rect(screen).unwrap();
        let visible = InboxState::rows_visible(screen);
        assert!(visible >= 1);

        let total = visible + 5;
        let items: Vec<InboxItem> = (0..total as u64)
            .map(|i| InboxItem {
                kind: InboxItemKind::Notification { id: i, timestamp_ms: i },
                surface: i,
                workspace_name: "ws".into(),
                pane_label: format!("pane-{i}"),
                snippet: format!("msg-{i}"),
            })
            .collect();
        let mut state = InboxState::new(items);

        for _ in 0..(visible + 2) {
            state.move_cursor(1, visible);
        }
        assert_eq!(state.cursor, visible + 2);
        assert_eq!(state.scroll, 3);

        let rows_y = rect.y + ROWS_TOP_OFFSET;
        assert_eq!(inbox_row_at(screen, rect.x + 5, rows_y, state.scroll), Some(3));
        assert_eq!(inbox_row_at(screen, rect.x + 5, rect.y + 1, state.scroll), None);
        assert_eq!(inbox_row_at(screen, 0, 0, state.scroll), None);

        // Wrapping up from 0 lands on last item.
        state.cursor = 0;
        state.scroll = 0;
        state.move_cursor(-1, visible);
        assert_eq!(state.cursor, total - 1);
        assert!(state.cursor >= state.scroll && state.cursor < state.scroll + visible);

        // Shrinking items clamps cursor and scroll cleanly.
        state.set_items(vec![]);
        assert_eq!(state.cursor, 0);
        assert_eq!(state.scroll, 0);
        assert!(state.selected().is_none());
    }
}
