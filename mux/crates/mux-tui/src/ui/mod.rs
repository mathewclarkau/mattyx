//! Frame drawing: sidebar, panes (border box with tab bar, mux-vt
//! render state, and scrollbar), status bar, and overlays (context menu,
//! rename prompt). Every renderer that draws something interactive also
//! pushes a [`Hit`] so clicks always match what is on screen.

pub mod graphics;
pub mod graphics_writer;
pub(crate) mod input;
pub mod omnibar;
mod overlay;
mod pane;
mod scrollbar;
mod sidebar;

use mux_core::{AgentState, AgentStateSource, Rect};
use ratatui::layout::Position;
use ratatui::style::{Color, Modifier, Style};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, Hit};
use crate::session::{NotificationItem, TreeView};

pub(crate) use scrollbar::thumb_geometry;

/// Color for an agent-state indicator dot, per issue #75's Herdr-parity
/// mapping: green=idle, amber=working, red=blocked, light-blue=done, gray=unknown.
pub(crate) fn agent_glyph_color(state: AgentState) -> Color {
    match state {
        AgentState::Idle => Color::Green,
        AgentState::Working => Color::Yellow,
        AgentState::Blocked => Color::Red,
        AgentState::Done => Color::LightBlue,
        AgentState::Unknown => Color::Indexed(242),
    }
}

/// Glyph for an agent-state indicator: hollow `○` for heuristic-grade screen
/// scans, filled `●` for report-grade (detected/socket/hook/osc7501).
pub(crate) fn agent_state_glyph(source: Option<AgentStateSource>) -> &'static str {
    if source == Some(AgentStateSource::Heuristic) { "○" } else { "●" }
}

/// Session-wide agent & notification counts for the status-bar fleet badge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FleetSummary {
    pub working: usize,
    pub blocked: usize,
    pub done: usize,
    pub unread: usize,
}

impl FleetSummary {
    pub fn from_tree(tree: &TreeView, notifications: &[NotificationItem]) -> Self {
        let mut out = FleetSummary::default();
        for ws in &tree.workspaces {
            for screen in &ws.screens {
                for pane in &screen.panes {
                    for tab in &pane.tabs {
                        match tab.agent_state {
                            Some(AgentState::Working) => out.working += 1,
                            Some(AgentState::Blocked) => out.blocked += 1,
                            Some(AgentState::Done) => out.done += 1,
                            _ => {}
                        }
                    }
                }
            }
        }
        out.unread = notifications.iter().filter(|n| n.unread).count();
        out
    }

    pub fn is_empty(self) -> bool {
        self.working == 0 && self.blocked == 0 && self.done == 0 && self.unread == 0
    }
}

/// Styled segments (`(text, fg, bold)`) for the compact fleet status badge
/// (e.g. `2W`, `1B`, `1D`, `3N`). Only non-zero counts are emitted.
pub(crate) fn fleet_badge_segments(summary: FleetSummary) -> Vec<(String, Color, bool)> {
    let mut parts = Vec::new();
    if summary.working > 0 {
        parts.push((format!("{}W", summary.working), Color::Yellow, false));
    }
    if summary.blocked > 0 {
        parts.push((format!("{}B", summary.blocked), Color::Red, true));
    }
    if summary.done > 0 {
        parts.push((format!("{}D", summary.done), Color::LightBlue, false));
    }
    if summary.unread > 0 {
        parts.push((format!("{}N", summary.unread), Color::LightCyan, false));
    }
    parts
}

pub fn draw(app: &mut App, frame: &mut Frame) {
    let area = frame.area();
    if area.height == 0 {
        return;
    }

    app.hits.clear();
    if app.sidebar_width > 0 {
        sidebar::draw(app, frame);
    }

    let cursor = pane::draw_all(app, frame);
    draw_status_bar(app, frame);
    overlay::draw_toast(app, frame);
    overlay::draw_menu(app, frame);

    // The dialog owns the terminal cursor while it is open (draw_prompt
    // sets it on the input row). Help is the next overlay, followed by the
    // fuzzy finder.
    if app.prompt.is_some() {
        overlay::draw_prompt(app, frame);
    } else if app.help.is_some() {
        crate::help::draw(app, frame);
    } else if app.answer.is_some() {
        crate::answer::draw(app, frame);
    } else if app.inbox.is_some() {
        crate::inbox::draw(app, frame);
    } else if app.finder.is_some() {
        crate::finder::draw(app, frame);
    } else if app.session_manager.is_some() {
        crate::session_manager::draw(app, frame);
    } else if app.menu.is_none() {
        if let Some((x, y)) = cursor {
            frame.set_cursor_position(Position::new(x, y));
        }
    }
}

const MOUSE_OFF_INDICATOR: &str = " MOUSE OFF (C-b m) ";

/// Status bar: the active workspace's screens, one clickable segment per
/// screen plus a trailing `+` for a new one. It spans only the pane
/// region (it does not extend under the sidebar).
fn draw_status_bar(app: &mut App, frame: &mut Frame) {
    let area = frame.area();
    let status_y = area.height - 1;
    let bar_x = app.sidebar_width.min(area.width);
    let base = Style::default().bg(Color::Indexed(236)).fg(Color::Indexed(250));
    for x in bar_x..area.width {
        frame.buffer_mut()[(x, status_y)].set_symbol(" ").set_style(base);
    }

    let active_style = Style::default()
        .bg(Color::Indexed(240))
        .fg(Color::Indexed(255))
        .add_modifier(Modifier::BOLD);
    let mut x: u16 = bar_x;
    let mut hits = Vec::new();
    let put = |frame: &mut Frame, x: &mut u16, text: &str, style: Style| -> (u16, u16) {
        let start = *x;
        let width = (text.chars().count() as u16).min(area.width.saturating_sub(*x));
        if width > 0 {
            frame.buffer_mut().set_stringn(*x, status_y, text, width as usize, style);
            *x += width;
        }
        (start, width)
    };

    let Some(ws) = app.tree.active_workspace().cloned() else { return };
    put(frame, &mut x, " screens ", base.fg(Color::Indexed(244)));
    for (i, screen) in ws.screens.iter().enumerate() {
        let active = i == ws.active_screen;
        let zoom_badge = if screen.zoomed.is_some() { "[Z] " } else { "" };
        let label = format!(" {zoom_badge}{} ", truncate(&screen.display_name(i), 20));
        let (start, width) = put(frame, &mut x, &label, if active { active_style } else { base });
        if width > 0 {
            hits.push((
                Rect { x: start, y: status_y, width, height: 1 },
                Hit::ScreenEntry { index: i, id: screen.id },
            ));
        }
    }
    let (start, width) = put(frame, &mut x, " + ", base.fg(Color::Indexed(244)));
    if width > 0 {
        hits.push((Rect { x: start, y: status_y, width, height: 1 }, Hit::NewScreen));
    }
    app.hits.extend(hits);

    // Session label / status message, right-aligned. The prefix/answer badge
    // replaces it. `MOUSE OFF` is a persistent mode badge, not a transient
    // one: it only replaces the session label — a status message keeps
    // rendering, to the left of the badge. A compact fleet badge (`2W 1B`) is
    // placed to the left of the right-hand indicator/label whenever agents are
    // active/blocked/notifying and horizontal room allows.
    let mouse_off_w = if app.mouse_capture || app.prefix_armed || app.answer.is_some() {
        0
    } else {
        MOUSE_OFF_INDICATOR.chars().count() as u16
    };
    let label = app
        .status_message
        .as_ref()
        .map(|msg| {
            format!(
                " {} ",
                truncate(msg, area.width.saturating_sub(x).saturating_sub(mouse_off_w) as usize)
            )
        })
        .unwrap_or_else(|| {
            let ws_name = &ws.name;
            let surface_part = if let Some(sid) = app.active_surface() {
                format!(" · surface:{sid}")
            } else {
                String::new()
            };
            format!("[{} · ws:{ws_name}{surface_part}] ", app.session_label)
        });
    let label_w = label.chars().count() as u16;
    let fleet = FleetSummary::from_tree(&app.tree, &app.unread_notifications);
    let fleet_segments = if fleet.is_empty() { Vec::new() } else { fleet_badge_segments(fleet) };
    let fleet_w: u16 = if fleet_segments.is_empty() {
        0
    } else {
        // Leading space + tokens separated by spaces + trailing space.
        let tokens_w: usize = fleet_segments.iter().map(|(t, _, _)| t.chars().count()).sum();
        (tokens_w + fleet_segments.len().saturating_sub(1) + 2) as u16
    };

    let right_reserved: u16 = if app.prefix_armed {
        let indicator = " C-b ";
        let ix = area.width.saturating_sub(indicator.len() as u16);
        frame.buffer_mut().set_stringn(
            ix,
            status_y,
            indicator,
            indicator.len(),
            Style::default().bg(Color::Yellow).fg(Color::Black),
        );
        indicator.len() as u16
    } else if app.answer.is_some() {
        let indicator = " ANSWER (Esc close) ";
        let ix = area.width.saturating_sub(indicator.len() as u16);
        frame.buffer_mut().set_stringn(
            ix,
            status_y,
            indicator,
            indicator.len(),
            Style::default().bg(Color::Cyan).fg(Color::Black),
        );
        indicator.len() as u16
    } else {
        if !app.mouse_capture {
            let indicator = MOUSE_OFF_INDICATOR;
            let ix = area.width.saturating_sub(mouse_off_w);
            frame.buffer_mut().set_stringn(
                ix,
                status_y,
                indicator,
                indicator.len(),
                Style::default().bg(Color::Magenta).fg(Color::White),
            );
        }
        let show_label = app.mouse_capture || app.status_message.is_some();
        let drawn_label_w = if show_label
            && x + label_w + mouse_off_w < area.width
            && (app.status_message.is_some()
                || fleet_w == 0
                || x + fleet_w + label_w + mouse_off_w < area.width)
        {
            let style = if let Some(msg) = app.status_message.as_deref() {
                if msg.contains("keys reached the pane") {
                    base.fg(Color::Indexed(244))
                } else {
                    base.fg(Color::Red).add_modifier(Modifier::BOLD)
                }
            } else {
                base.fg(Color::Indexed(244))
            };
            frame.buffer_mut().set_stringn(
                area.width - label_w - mouse_off_w,
                status_y,
                &label,
                label_w as usize,
                style,
            );
            label_w
        } else {
            0
        };
        mouse_off_w + drawn_label_w
    };

    if fleet_w > 0 && x + fleet_w + right_reserved < area.width {
        let badge_x = area.width - right_reserved - fleet_w;
        let mut cx = badge_x;
        let badge_bg = base.bg(Color::Indexed(238));
        for dx in 0..fleet_w {
            frame.buffer_mut()[(badge_x + dx, status_y)].set_symbol(" ").set_style(badge_bg);
        }
        cx += 1;
        for (idx, (token, fg, bold)) in fleet_segments.iter().enumerate() {
            if idx > 0 {
                cx += 1;
            }
            let mut s = badge_bg.fg(*fg);
            if *bold {
                s = s.add_modifier(Modifier::BOLD);
            }
            let w = token.chars().count() as u16;
            frame.buffer_mut().set_stringn(cx, status_y, token, w as usize, s);
            cx += w;
        }
        app.hits.push((
            Rect { x: badge_x, y: status_y, width: fleet_w, height: 1 },
            Hit::InboxBadge,
        ));
    }
}

/// Truncate `s` to at most `max` terminal display columns, stripping C0/C1/DEL
/// control characters and width-inflating `\u{fe0f}`/`\u{200d}` modifiers so
/// untrusted titles (OSC 2) never overflow borders or sidebar rails.
pub(crate) fn truncate(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let clean: String = s
        .chars()
        .filter(|&c| !c.is_control() && c != '\u{fe0f}' && c != '\u{200d}')
        .collect();
    if UnicodeWidthStr::width(clean.as_str()) <= max {
        return clean;
    }
    let budget = max.saturating_sub(1);
    let mut out = String::new();
    let mut width = 0usize;
    for ch in clean.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + cw > budget {
            break;
        }
        out.push(ch);
        width += cw;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mux_core::{Node, SurfaceKind};

    use crate::session::tree::{PaneView, ScreenView, TabView, WorkspaceView};

    #[test]
    fn fleet_summary_counts_across_all_workspaces_and_formats_compactly() {
        let tab = |surface, agent_state| TabView {
            surface,
            short_id: surface.to_string(),
            name: None,
            title: "sh".into(),
            cwd: None,
            agent_state,
            agent_source: None,
            agent_session: None,
            agent_name: None,
            agent_message: None,
            kind: SurfaceKind::Pty,
            browser_source: None,
            browser_frames_stalled: false,
        };
        let tree = TreeView {
            active_workspace: 0,
            workspaces: vec![
                WorkspaceView {
                    id: 1,
                    short_id: "1".into(),
                    name: "a".into(),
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
                                tab(1, Some(AgentState::Working)),
                                tab(2, Some(AgentState::Idle)),
                            ],
                        }],
                    }],
                },
                WorkspaceView {
                    id: 2,
                    short_id: "2".into(),
                    name: "b".into(),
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
                                tab(3, Some(AgentState::Working)),
                                tab(4, Some(AgentState::Blocked)),
                            ],
                        }],
                    }],
                },
            ],
        };
        let notifs = vec![NotificationItem {
            id: 1,
            surface: 3,
            title: "T".into(),
            body: "B".into(),
            timestamp_ms: 1,
            unread: true,
        }];
        let summary = FleetSummary::from_tree(&tree, &notifs);
        assert_eq!(summary, FleetSummary { working: 2, blocked: 1, done: 0, unread: 1 });
        assert!(!summary.is_empty());

        let segs = fleet_badge_segments(summary);
        let texts: Vec<&str> = segs.iter().map(|(t, _, _)| t.as_str()).collect();
        assert_eq!(texts, vec!["2W", "1B", "1N"]);
        assert!(segs[1].2, "blocked count should render bold");

        assert!(FleetSummary::default().is_empty());
        assert!(fleet_badge_segments(FleetSummary::default()).is_empty());
    }

    #[test]
    fn truncate_respects_display_width_and_strips_control_chars() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("abcdef", 4), "abc…");
        // Wide CJK / emoji characters occupy 2 columns each; output must never
        // exceed `max` display columns.
        let wide = truncate("🚀deploy🚀", 6);
        assert!(UnicodeWidthStr::width(wide.as_str()) <= 6, "got {wide:?}");
        assert!(wide.ends_with('…'));
        // Control characters and FE0F are stripped from untrusted titles.
        assert_eq!(truncate("bad\x1b[31mtitle\r\n", 20), "bad[31mtitle");
    }
}
