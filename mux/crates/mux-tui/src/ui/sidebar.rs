//! Left sidebar: a "workspaces" header (with a blank line under it),
//! then two lines per workspace (name, then an agent-state dot + git
//! branch + the active pane's title) with a blank line between
//! workspaces, and a new-workspace row at the end. Uses the terminal's
//! default background so it blends with pane content; only the active
//! workspace rows get a highlight. Owns its full column including the
//! status-bar row (the status bar starts after the sidebar). Rebuilds
//! the click hit map as it draws.

use std::time::Instant;

use mux_core::{AgentState, AgentStateSource, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::{agent_glyph_color, agent_state_glyph, truncate};
use crate::app::{flash_active, App, Hit};
use crate::session::tree::WorkspaceView;

/// Priority rank for workspace-wide agent state roll-up
/// (`blocked > working > done > idle > unknown`).
fn agent_state_priority(state: AgentState) -> u8 {
    match state {
        AgentState::Blocked => 5,
        AgentState::Working => 4,
        AgentState::Done => 3,
        AgentState::Idle => 2,
        AgentState::Unknown => 1,
    }
}

/// Rolled-up agent summary across every screen, pane, and tab in a workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorkspaceAgentSummary {
    pub state: AgentState,
    /// True only when every surface contributing to the winning priority tier
    /// is heuristic-grade (`○`); if any report-grade surface is at that tier,
    /// renders filled (`●`).
    pub heuristic_only: bool,
    /// Number of surfaces in the workspace currently in `AgentState::Blocked`.
    pub blocked_count: usize,
}

/// Compute the priority roll-up across ALL screens, panes, and tabs in `ws`.
pub(crate) fn workspace_agent_summary(ws: &WorkspaceView) -> Option<WorkspaceAgentSummary> {
    let mut best_state: Option<AgentState> = None;
    let mut best_priority: u8 = 0;
    let mut best_has_report_grade = false;
    let mut blocked_count = 0usize;

    for screen in &ws.screens {
        for pane in &screen.panes {
            for tab in &pane.tabs {
                let Some(state) = tab.agent_state else { continue };
                if state == AgentState::Blocked {
                    blocked_count += 1;
                }
                let prio = agent_state_priority(state);
                let is_report_grade = tab.agent_source != Some(AgentStateSource::Heuristic);
                if prio > best_priority {
                    best_state = Some(state);
                    best_priority = prio;
                    best_has_report_grade = is_report_grade;
                } else if prio == best_priority {
                    best_has_report_grade |= is_report_grade;
                }
            }
        }
    }

    best_state.map(|state| WorkspaceAgentSummary {
        state,
        heuristic_only: !best_has_report_grade,
        blocked_count,
    })
}

/// Suffix rendered beside the workspace dot when one or more surfaces are
/// blocked (`"!"` for 1, `" 2!"` for 2+, empty when none).
fn blocked_badge(blocked_count: usize) -> String {
    match blocked_count {
        0 => String::new(),
        1 => "!".to_string(),
        n => format!(" {n}!"),
    }
}

fn workspace_has_unread(
    ws: &WorkspaceView,
    unread_surfaces: &std::collections::HashSet<mux_core::SurfaceId>,
) -> bool {
    ws.screens
        .iter()
        .flat_map(|s| s.panes.iter())
        .flat_map(|p| p.tabs.iter())
        .any(|t| unread_surfaces.contains(&t.surface))
}

/// The sidebar rail glyph's color for a workspace, if it should be drawn
/// at all. A user-assigned workspace color always wins (shown whether or
/// not the workspace is active); otherwise the rail only shows, in the
/// theme's color, when the workspace is active.
fn rail_color(workspace_color: Option<Color>, active: bool, theme_rail: Color) -> Option<Color> {
    workspace_color.or(if active { Some(theme_rail) } else { None })
}

/// Attention tint for a workspace's sidebar rail when no explicit user
/// `workspace_color` is configured: red for blocked, light blue for done,
/// yellow for unread notifications.
fn attention_rail_color(
    summary: Option<WorkspaceAgentSummary>,
    has_unread: bool,
) -> Option<Color> {
    if summary.is_some_and(|s| s.state == AgentState::Blocked) {
        Some(Color::Red)
    } else if has_unread {
        Some(Color::Yellow)
    } else if summary.is_some_and(|s| s.state == AgentState::Done) {
        Some(Color::LightBlue)
    } else {
        None
    }
}

/// Final sidebar rail color: manual flash > explicit workspace color >
/// workspace attention tint (blocked/unread/done) > active theme rail.
fn effective_rail_color(
    workspace_color: Option<Color>,
    active: bool,
    theme_rail: Color,
    flashing: bool,
    summary: Option<WorkspaceAgentSummary>,
    has_unread: bool,
) -> Option<Color> {
    if flashing {
        return Some(FLASH_COLOR);
    }
    if let Some(color) = workspace_color {
        return Some(color);
    }
    if let Some(color) = attention_rail_color(summary, has_unread) {
        return Some(color);
    }
    rail_color(None, active, theme_rail)
}

fn active_row_background(workspace_color: Option<Color>, theme_background: Color) -> Color {
    workspace_color.unwrap_or(theme_background)
}

/// Sidebar badge for the active pane's detected agent (issue #78 AC6):
/// `" [claude]"` — short, bracketed, appended to the pane subtitle.
/// Long names truncate to 8 characters so the badge never starves the
/// title. `None`/empty renders no badge.
fn agent_badge(name: Option<&str>) -> String {
    match name.filter(|n| !n.is_empty()) {
        Some(name) => format!(" [{}]", truncate(name, 8)),
        None => String::new(),
    }
}

/// Bright, fixed pulse color for a manual flash: deliberately ignores
/// the workspace's own color/active state so it reads as "look here"
/// regardless of context. Layered on top of `rail_color`'s result, not a
/// replacement for it.
const FLASH_COLOR: Color = Color::White;

pub fn draw(app: &mut App, frame: &mut Frame) {
    let area = frame.area();
    let width = app.sidebar_width;
    let height = area.height;
    if width < 3 || height == 0 {
        return;
    }
    let content_w = (width - 1) as usize; // last column is the border
    let rail = app.config.theme.sidebar_rail;
    let workspace_drag = app.workspace_drag();
    let buf = frame.buffer_mut();

    let now = Instant::now();
    let unread_surfaces = crate::inbox::unread_surface_set(&app.unread_notifications);
    let base = Style::default();
    let dim = base.fg(Color::Indexed(242));
    let border = base.fg(Color::Indexed(237));

    for y in 0..height {
        for x in 0..width - 1 {
            buf[(x, y)].set_symbol(" ").set_style(base);
        }
        buf[(width - 1, y)].set_symbol("│").set_style(border);
    }

    let set_line = |buf: &mut ratatui::buffer::Buffer, y: u16, text: &str, style: Style| {
        buf.set_stringn(0, y, text, content_w, style);
    };
    let set_line_from =
        |buf: &mut ratatui::buffer::Buffer, x: u16, y: u16, text: &str, style: Style| {
            buf.set_stringn(x, y, text, content_w.saturating_sub(x as usize), style);
        };
    let row_rect = |y: u16| Rect { x: 0, y, width: width.saturating_sub(1), height: 1 };

    set_line(buf, 0, " workspaces", dim);

    // Header, a blank line, then per workspace: two reserved lines (name
    // + active pane title) and one blank separator line.
    let mut hits = Vec::new();
    let mut y: u16 = 2;
    for (i, ws) in app.tree.workspaces.iter().enumerate() {
        if y + 1 >= height {
            break;
        }
        let active = i == app.tree.active_workspace;
        let active_style = Style::default()
            .bg(active_row_background(ws.color, app.config.theme.sidebar_active_bg))
            .fg(Color::Indexed(255))
            .add_modifier(Modifier::BOLD);
        let flashing =
            app.flashing.get(&ws.id).is_some_and(|start| flash_active(now.duration_since(*start)));
        let mut style = if active { active_style } else { base };
        if workspace_drag.is_some_and(|(id, _)| id == ws.id) {
            style = style.add_modifier(Modifier::DIM);
        }
        // The active highlight paints the full rows. The rail marks BOTH
        // lines of the entry: in the workspace's own color if it has one
        // set (active or not), else in the theme color while active.
        if active {
            for x in 0..width - 1 {
                buf[(x, y)].set_style(active_style);
                buf[(x, y + 1)].set_style(active_style);
            }
        }
        let summary = workspace_agent_summary(ws);
        let has_unread = workspace_has_unread(ws, &unread_surfaces);
        let rail_pulse =
            effective_rail_color(ws.color, active, rail, flashing, summary, has_unread);
        if let Some(color) = rail_pulse {
            let rail_style = (if active { active_style } else { base }).fg(color);
            buf[(0, y)].set_symbol("▎").set_style(rail_style);
            buf[(0, y + 1)].set_symbol("▎").set_style(rail_style);
        }
        let label = match ws.icon.as_deref() {
            Some(icon) => format!("{icon} {}", ws.name),
            None => ws.name.clone(),
        };
        set_line_from(buf, 1, y, &truncate(&label, content_w - 1), style);
        hits.push((row_rect(y), Hit::Workspace { index: i, id: ws.id }));

        let screen = ws.active_screen_ref();
        let pane = screen.and_then(|s| s.pane(s.active_pane));
        let title = pane.map(|p| p.display_name()).unwrap_or("shell");
        // Issue #77 AC5: when the pane owns worktree records, the badge
        // shows the latest worktree's branch plus its short HEAD sha
        // (`feat-auth: abc1234`), read from the worktree itself so it
        // stays correct even after the pane cd's around. Without a
        // record, fall back to the repo branch of the active tab's cwd.
        let prefix = if let Some(worktree) = pane.and_then(|p| p.active_worktree()) {
            match app.git_info.head_short_for(&worktree.path) {
                Some(sha) => format!("{}: {} · ", worktree.branch, sha),
                None => format!("{} · ", worktree.branch),
            }
        } else {
            pane.and_then(|p| p.active_cwd())
                .and_then(|cwd| app.git_info.branch_for(cwd))
                .map(|b| format!("{b} · "))
                .unwrap_or_default()
        };
        let prefix_w = UnicodeWidthStr::width(prefix.as_str());
        // Issue #78 AC6: the active pane's detected agent as a short
        // bracketed badge appended to the subtitle (e.g. `main.rs [claude]`).
        let badge = agent_badge(pane.and_then(|p| p.active_agent_name()));
        let badge_w = UnicodeWidthStr::width(badge.as_str());
        let screen_count = ws.screens.len();
        let sub_style = if active { active_style.add_modifier(Modifier::DIM) } else { dim };
        let mut sub_x: u16 = 2;
        if let Some(summary) = summary {
            // Issue #140 AC6: heuristic-grade state renders hollow (○) while
            // report-grade state keeps the filled chip (●). Color follows the
            // rolled-up priority state (`blocked > working > done > idle`).
            let source = if summary.heuristic_only {
                Some(AgentStateSource::Heuristic)
            } else {
                None
            };
            let glyph = agent_state_glyph(source);
            let mut glyph_style =
                sub_style.fg(agent_glyph_color(summary.state)).remove_modifier(Modifier::DIM);
            if summary.state == AgentState::Blocked {
                glyph_style = glyph_style.add_modifier(Modifier::BOLD);
            }
            buf[(1, y + 1)].set_symbol(glyph).set_style(glyph_style);

            let badge = blocked_badge(summary.blocked_count);
            if !badge.is_empty() && content_w > 3 {
                set_line_from(buf, 2, y + 1, &badge, glyph_style);
                sub_x = (2 + badge.chars().count() as u16 + 1).min(content_w as u16);
            } else if content_w > 3 {
                sub_x = 3;
            }
        } else if has_unread {
            let unread_style = sub_style.fg(Color::Yellow).remove_modifier(Modifier::DIM);
            buf[(1, y + 1)].set_symbol("•").set_style(unread_style);
            if content_w > 3 {
                sub_x = 3;
            }
        }

        let extra_left = (sub_x as usize).saturating_sub(2);
        let subtitle = if screen_count > 1 {
            format!(
                " {prefix}{}{badge} ({screen_count} screens)",
                truncate(title, content_w.saturating_sub(13 + prefix_w + badge_w + extra_left))
            )
        } else {
            format!(
                " {prefix}{}{badge}",
                truncate(title, content_w.saturating_sub(3 + prefix_w + badge_w + extra_left))
            )
        };
        set_line_from(buf, sub_x, y + 1, subtitle.trim_start(), sub_style);
        hits.push((row_rect(y + 1), Hit::Workspace { index: i, id: ws.id }));
        y += 3; // two content lines + one blank separator line
    }

    if let Some((_, Some(index))) = workspace_drag {
        let marker_y = 2u16.saturating_add(index as u16 * 3).saturating_sub(1);
        if marker_y < height {
            for x in 0..width - 1 {
                buf[(x, marker_y)]
                    .set_symbol("─")
                    .set_style(Style::default().fg(app.config.theme.border_active));
            }
        }
    }

    if y < height {
        set_line(buf, y, " + new workspace", dim);
        hits.push((row_rect(y), Hit::NewWorkspace));
    }
    hits.push((Rect { x: width - 1, y: 0, width: 1, height }, Hit::SidebarResize));
    app.hits.extend(hits);
}

#[cfg(test)]
mod tests {
    use super::*;

    const THEME_RAIL: Color = Color::Indexed(1);

    #[test]
    fn active_row_background_prefers_workspace_color() {
        assert_eq!(active_row_background(Some(Color::Blue), Color::Black), Color::Blue);
        assert_eq!(active_row_background(None, Color::Black), Color::Black);
    }

    #[test]
    fn rail_color_prefers_workspace_color_whether_active_or_not() {
        assert_eq!(rail_color(Some(Color::Red), false, THEME_RAIL), Some(Color::Red));
        assert_eq!(rail_color(Some(Color::Red), true, THEME_RAIL), Some(Color::Red));
    }

    #[test]
    fn rail_color_falls_back_to_theme_color_when_active_without_workspace_color() {
        assert_eq!(rail_color(None, true, THEME_RAIL), Some(THEME_RAIL));
    }

    #[test]
    fn rail_color_hidden_when_inactive_without_workspace_color() {
        assert_eq!(rail_color(None, false, THEME_RAIL), None);
    }

    /// Issue #78 AC6: the badge is a short, bracketed suffix on the pane
    /// subtitle — never long enough to starve the title.
    #[test]
    fn agent_badge_text_is_short_and_bracketed() {
        assert_eq!(agent_badge(None), "");
        assert_eq!(agent_badge(Some("")), "");
        assert_eq!(agent_badge(Some("claude")), " [claude]");
        assert_eq!(agent_badge(Some("pi")), " [pi]");
        // Longer than 8 chars truncates with the shared ellipsis helper.
        assert_eq!(agent_badge(Some("cursor-agent")), " [cursor-…]");
    }

    #[test]
    fn agent_glyph_color_matches_issue_75_mapping() {
        // Issue #75 AC7: green=idle, amber(=yellow)=working, red=blocked,
        // light-blue=done (readable on dark terminal backgrounds), gray=unknown.
        assert_eq!(agent_glyph_color(AgentState::Idle), Color::Green);
        assert_eq!(agent_glyph_color(AgentState::Working), Color::Yellow);
        assert_eq!(agent_glyph_color(AgentState::Blocked), Color::Red);
        assert_eq!(agent_glyph_color(AgentState::Done), Color::LightBlue);
        assert_eq!(agent_glyph_color(AgentState::Unknown), Color::Indexed(242));
    }

    #[test]
    fn effective_rail_color_surfaces_attention_when_no_workspace_color_is_set() {
        let done = Some(WorkspaceAgentSummary {
            state: AgentState::Done,
            heuristic_only: false,
            blocked_count: 0,
        });
        let blocked = Some(WorkspaceAgentSummary {
            state: AgentState::Blocked,
            heuristic_only: false,
            blocked_count: 1,
        });
        // Explicit user workspace color always wins over attention tint.
        assert_eq!(
            effective_rail_color(Some(Color::Green), false, THEME_RAIL, false, done, false),
            Some(Color::Green)
        );
        // Without a user workspace color, Done / Unread / Blocked show on the rail.
        assert_eq!(
            effective_rail_color(None, false, THEME_RAIL, false, done, false),
            Some(Color::LightBlue)
        );
        assert_eq!(
            effective_rail_color(None, false, THEME_RAIL, false, None, true),
            Some(Color::Yellow)
        );
        assert_eq!(
            effective_rail_color(None, false, THEME_RAIL, false, blocked, false),
            Some(Color::Red)
        );
        // Flash overrides everything.
        assert_eq!(
            effective_rail_color(Some(Color::Green), false, THEME_RAIL, true, blocked, false),
            Some(FLASH_COLOR)
        );
    }

    fn tab(
        surface: u64,
        state: Option<AgentState>,
        source: Option<AgentStateSource>,
    ) -> crate::session::tree::TabView {
        crate::session::tree::TabView {
            surface,
            short_id: surface.to_string(),
            name: None,
            title: "sh".into(),
            cwd: None,
            agent_state: state,
            agent_source: source,
            agent_session: None,
            agent_name: None,
            agent_message: None,
            kind: mux_core::SurfaceKind::Pty,
            browser_source: None,
            browser_frames_stalled: false,
        }
    }

    fn workspace_with_screens(screens: Vec<crate::session::tree::ScreenView>) -> WorkspaceView {
        WorkspaceView {
            id: 1,
            short_id: "1".into(),
            name: "work".into(),
            color: None,
            icon: None,
            active_screen: 0,
            screens,
        }
    }

    #[test]
    fn workspace_rollup_checks_all_screens_panes_and_tabs_by_priority() {
        use crate::session::tree::{PaneView, ScreenView};
        use mux_core::Node;

        // Active screen/pane/tab is Idle, while a background tab on screen 1
        // is Working and a non-active pane on screen 2 has two Blocked tabs.
        let ws = workspace_with_screens(vec![
            ScreenView {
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
                        tab(1, Some(AgentState::Idle), Some(AgentStateSource::Hook)),
                        tab(2, Some(AgentState::Working), Some(AgentStateSource::Hook)),
                    ],
                }],
            },
            ScreenView {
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
                        tab(3, Some(AgentState::Done), Some(AgentStateSource::Hook)),
                        tab(4, Some(AgentState::Blocked), Some(AgentStateSource::Heuristic)),
                        tab(5, Some(AgentState::Blocked), Some(AgentStateSource::Hook)),
                    ],
                }],
            },
        ]);

        let summary = workspace_agent_summary(&ws).unwrap();
        assert_eq!(summary.state, AgentState::Blocked);
        assert_eq!(summary.blocked_count, 2);
        assert!(
            !summary.heuristic_only,
            "any report-grade blocked surface upgrades the dot from hollow to filled"
        );
        assert_eq!(blocked_badge(summary.blocked_count), " 2!");
    }

    #[test]
    fn workspace_rollup_preserves_heuristic_only_distinction_and_priority_order() {
        use crate::session::tree::{PaneView, ScreenView};
        use mux_core::Node;

        let make_ws = |tabs| {
            workspace_with_screens(vec![ScreenView {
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
                    tabs,
                }],
            }])
        };

        // Heuristic-only blocked still overrides report-grade working, keeping ○.
        let ws = make_ws(vec![
            tab(1, Some(AgentState::Working), Some(AgentStateSource::Hook)),
            tab(2, Some(AgentState::Blocked), Some(AgentStateSource::Heuristic)),
        ]);
        let summary = workspace_agent_summary(&ws).unwrap();
        assert_eq!(summary.state, AgentState::Blocked);
        assert_eq!(summary.blocked_count, 1);
        assert!(summary.heuristic_only);
        assert_eq!(blocked_badge(1), "!");

        // Working > Done > Idle > Unknown.
        let working_vs_done = make_ws(vec![
            tab(1, Some(AgentState::Done), Some(AgentStateSource::Hook)),
            tab(2, Some(AgentState::Working), Some(AgentStateSource::Hook)),
        ]);
        assert_eq!(workspace_agent_summary(&working_vs_done).unwrap().state, AgentState::Working);

        let done_vs_idle = make_ws(vec![
            tab(1, Some(AgentState::Idle), Some(AgentStateSource::Hook)),
            tab(2, Some(AgentState::Done), Some(AgentStateSource::Hook)),
        ]);
        assert_eq!(workspace_agent_summary(&done_vs_idle).unwrap().state, AgentState::Done);

        let none_ws = make_ws(vec![tab(1, None, None)]);
        assert_eq!(workspace_agent_summary(&none_ws), None);
        assert_eq!(blocked_badge(0), "");
    }
}
