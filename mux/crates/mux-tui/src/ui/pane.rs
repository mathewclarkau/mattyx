//! Pane drawing: each pane renders a border box in its rect. The top
//! border row doubles as the tab bar (always visible, with overflow
//! scrolling), the scrollbar is either a dedicated column inside the box
//! or overlays the right border, and the interior is the terminal content
//! from the `mux-vt` render state (with selection highlight). The active
//! pane's border is highlighted — this is also where flashing
//! notifications will hook in later.

use std::collections::HashSet;
use std::time::Instant;

use mux_vt::{Cell as VtCell, ColorSpec, RenderState, Rgb};
use mux_core::{AgentState, BrowserStatus, PaneId, Rect, SurfaceId, SurfaceKind};
use ratatui::buffer::CellDiffOption;
use ratatui::style::{Color, Modifier, Style};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::{agent_glyph_color, agent_state_glyph, thumb_geometry, truncate};
use crate::app::{flash_active, App, Hit, PaneArea, PaneEdge, Selection};
use crate::config::{tab_label, Theme};
use crate::session::tree::{PaneView, TabView};

/// Attention accent state for a pane's border box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaneAttention {
    None,
    Done,
    Unread,
    Blocked,
    Flashing,
}

/// Border style for a pane box: flashing pulses white, blocked gets red,
/// unread attention gets amber, done gets light blue, active gets the accent
/// color, idle stays dim.
fn border_style(theme: &Theme, focused: bool, attention: PaneAttention) -> Style {
    match attention {
        PaneAttention::Flashing => Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
        PaneAttention::Blocked => {
            let s = Style::default().fg(Color::Red);
            if focused { s.add_modifier(Modifier::BOLD) } else { s }
        }
        PaneAttention::Unread => {
            let s = Style::default().fg(Color::Yellow);
            if focused { s.add_modifier(Modifier::BOLD) } else { s }
        }
        PaneAttention::Done => {
            let s = Style::default().fg(Color::LightBlue);
            if focused { s.add_modifier(Modifier::BOLD) } else { s }
        }
        PaneAttention::None => {
            if focused {
                Style::default().fg(theme.border_active)
            } else {
                Style::default().fg(theme.border_inactive)
            }
        }
    }
}

fn pane_attention_for(
    pane: Option<&PaneView>,
    unread_surfaces: &HashSet<SurfaceId>,
    flashing: bool,
) -> PaneAttention {
    if flashing {
        return PaneAttention::Flashing;
    }
    let Some(pane) = pane else { return PaneAttention::None };
    if pane.tabs.iter().any(|tab| tab.agent_state == Some(AgentState::Blocked)) {
        return PaneAttention::Blocked;
    }
    if pane.tabs.iter().any(|tab| unread_surfaces.contains(&tab.surface)) {
        return PaneAttention::Unread;
    }
    if pane.tabs.iter().any(|tab| tab.agent_state == Some(AgentState::Done)) {
        return PaneAttention::Done;
    }
    PaneAttention::None
}

/// Agent-state (or unread-notification) indicator dot for a single tab chip.
fn tab_dot(tab: &TabView, unread: bool) -> Option<(&'static str, Color, bool)> {
    if let Some(state) = tab.agent_state {
        Some((
            agent_state_glyph(tab.agent_source),
            agent_glyph_color(state),
            state == AgentState::Blocked,
        ))
    } else if unread {
        Some(("•", Color::Yellow, false))
    } else {
        None
    }
}

/// Format a tab chip string, optionally prepending an agent/notification dot
/// inside the chip padding (leaving col 0 free for the active tab rail `▎`).
/// Returns the rendered chip text and the char index of the dot, if any.
fn format_tab_chip(label: &str, min_w: usize, dot: Option<&str>) -> (String, Option<usize>) {
    let inner = match dot {
        Some(glyph) => format!(" {glyph} {} ", truncate(label, 14)),
        None => format!(" {} ", truncate(label, 16)),
    };
    let short = min_w.saturating_sub(UnicodeWidthStr::width(inner.as_str()));
    let left_pad = short / 2;
    let right_pad = short - left_pad;
    let text = format!("{}{}{}", " ".repeat(left_pad), inner, " ".repeat(right_pad));
    let dot_offset = dot.map(|_| left_pad + 1);
    (text, dot_offset)
}

fn active_tab_background(
    workspace_color: Option<Color>,
    theme_background: Option<Color>,
    focused: bool,
) -> Color {
    workspace_color.or(theme_background).unwrap_or(if focused {
        Color::Indexed(240)
    } else {
        Color::Indexed(238)
    })
}

/// Draw every pane of the current frame. Returns the terminal cursor
/// position for the focused pane, if visible.
pub fn draw_all(app: &mut App, frame: &mut Frame) -> Option<(u16, u16)> {
    let active_pane = app.tree.active_screen().map(|screen| screen.active_pane);
    let areas = app.pane_areas.clone();
    let unread_surfaces = crate::inbox::unread_surface_set(&app.unread_notifications);
    let now = Instant::now();
    let mut cursor = None;
    for area in &areas {
        let focused = Some(area.pane) == active_pane;
        let attention = pane_attention(app, area.pane, &unread_surfaces, now);
        draw_box(app, frame, area, focused, attention);
        if area.bar.is_some() {
            draw_tab_bar(app, frame, area, focused, attention, &unread_surfaces);
        }
        if let Some(c) = draw_content(app, frame, area, focused) {
            cursor = Some(c);
        }
        draw_scrollbar(app, frame, area, focused);
        push_resize_hits(app, area);
    }
    cursor
}

fn pane_attention(
    app: &App,
    pane_id: PaneId,
    unread_surfaces: &HashSet<SurfaceId>,
    now: Instant,
) -> PaneAttention {
    let flashing = app
        .flashing_panes
        .get(&pane_id)
        .is_some_and(|start| flash_active(now.duration_since(*start)));
    let pane = app.tree.active_screen().and_then(|s| s.pane(pane_id));
    pane_attention_for(pane, unread_surfaces, flashing)
}

/// The pane's border box. The top row is left to the tab bar; here we
/// draw the left/right/bottom edges and the corners.
fn draw_box(
    app: &mut App,
    frame: &mut Frame,
    area: &PaneArea,
    focused: bool,
    attention: PaneAttention,
) {
    let rect = area.rect;
    if area.bar.is_none() || rect.width < 2 || rect.height < 2 {
        return;
    }
    let screen = frame.area();
    let theme = app.config.theme;
    let buf = frame.buffer_mut();
    let style = border_style(&theme, focused, attention);
    let (x0, y0) = (rect.x, rect.y);
    let (x1, y1) = (rect.x + rect.width - 1, rect.y + rect.height - 1);
    if x1 >= screen.width || y1 >= screen.height {
        return;
    }
    for x in x0 + 1..x1 {
        buf[(x, y1)].set_symbol("─").set_style(style);
    }
    for y in y0 + 1..y1 {
        buf[(x0, y)].set_symbol("│").set_style(style);
        buf[(x1, y)].set_symbol("│").set_style(style);
    }
    buf[(x0, y0)].set_symbol("┌").set_style(style);
    buf[(x1, y0)].set_symbol("┐").set_style(style);
    buf[(x0, y1)].set_symbol("└").set_style(style);
    buf[(x1, y1)].set_symbol("┘").set_style(style);
}

/// The top border row: `┌` + tabs + `+` + `─...─` + `┐`, with `‹`/`›`
/// overflow arrows when the tabs don't fit. Always visible so a new tab
/// is always one click away.
fn draw_tab_bar(
    app: &mut App,
    frame: &mut Frame,
    area: &PaneArea,
    focused: bool,
    attention: PaneAttention,
    unread_surfaces: &HashSet<SurfaceId>,
) {
    let Some(bar) = area.bar else { return };
    let Some(screen_view) = app.tree.active_screen() else { return };
    let Some(pane) = screen_view.pane(area.pane) else { return };
    let tab_cfg = app.config.tabs.clone();
    let tabs: Vec<(String, Option<(&'static str, Color, bool)>)> = pane
        .tabs
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let label = tab_label(&tab_cfg, i, &t.title, t.name.as_deref());
            let dot = tab_dot(t, unread_surfaces.contains(&t.surface));
            (label, dot)
        })
        .collect();
    let active_tab = pane.active_tab;
    let pane_id = area.pane;
    let hover = app.hover;
    let tab_drag = app.tab_drag();
    let drop_index = tab_drag
        .and_then(|drag| drag.target)
        .and_then(|(target_pane, index)| (target_pane == pane_id).then_some(index));

    let screen = frame.area();
    if bar.width < 2 || bar.y >= screen.height {
        return;
    }
    let theme = app.config.theme;
    let workspace_color = app.tree.active_workspace().and_then(|workspace| workspace.color);
    let style = border_style(&theme, focused, attention);
    let (base, active_style) = if tab_cfg.solid_background {
        // Solid tab chips on the border line.
        (
            Style::default().bg(theme.tab_bg).fg(Color::Indexed(248)),
            if focused {
                Style::default()
                    .bg(active_tab_background(workspace_color, theme.tab_active_bg, true))
                    .fg(Color::Indexed(255))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .bg(active_tab_background(workspace_color, theme.tab_active_bg, false))
                    .fg(Color::Indexed(252))
            },
        )
    } else {
        (
            Style::default().fg(Color::Indexed(246)),
            if focused {
                Style::default().fg(Color::Indexed(255)).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Indexed(250))
            },
        )
    };
    // Hover highlight for the bar's controls (+, ‹, ›).
    let hovered_ctrl = |rect: Rect| hover.is_some_and(|(hx, hy)| rect.contains(hx, hy));
    let ctrl_style = |rect: Rect| {
        if hovered_ctrl(rect) {
            Style::default().fg(Color::Indexed(255)).add_modifier(Modifier::BOLD)
        } else {
            base
        }
    };

    // Fill the whole top row with the border line first; tabs overlay it.
    let buf = frame.buffer_mut();
    let (x0, x1) = (bar.x, bar.x + bar.width - 1);
    buf[(x0, bar.y)].set_symbol("┌").set_style(style);
    buf[(x1, bar.y)].set_symbol("┐").set_style(style);
    for x in x0 + 1..x1 {
        buf[(x, bar.y)].set_symbol("─").set_style(style);
    }

    // Layout the tab labels: " ● 1 zsh " ... " + ", scrolled so the range
    // starting at tab_scroll fits; the active tab is always kept visible.
    let min_w = tab_cfg.min_width as usize;
    let chips: Vec<(String, Option<usize>)> = tabs
        .iter()
        .map(|(t, dot)| format_tab_chip(t, min_w, dot.map(|(glyph, _, _)| glyph)))
        .collect();
    let widths: Vec<u16> =
        chips.iter().map(|(l, _)| UnicodeWidthStr::width(l.as_str()) as u16).collect();
    let inner_w = bar.width.saturating_sub(2); // between the corners
    let plus_w: u16 = 3; // " + "
    let arrow_w: u16 = 1;

    // Clamp the requested scroll, then bump it until the active tab fits.
    let max_scroll = tabs.len().saturating_sub(1);
    let mut scroll = app.tab_scroll.get(&pane_id).copied().unwrap_or(0).min(max_scroll);
    let fits = |scroll: usize| {
        let left_arrow = if scroll > 0 { arrow_w } else { 0 };
        let mut budget = inner_w.saturating_sub(left_arrow + plus_w + arrow_w);
        for w in &widths[scroll..=active_tab.max(scroll)] {
            if *w > budget {
                return false;
            }
            budget -= *w;
        }
        true
    };
    while scroll < active_tab && !fits(scroll) {
        scroll += 1;
    }
    app.tab_scroll.insert(pane_id, scroll);

    let mut hits = Vec::new();
    let mut x = x0 + 1;
    let max_x = x1; // exclusive
    if scroll > 0 {
        let rect = Rect { x, y: bar.y, width: arrow_w, height: 1 };
        buf.set_stringn(x, bar.y, "‹", 1, ctrl_style(rect));
        hits.push((rect, Hit::TabScroll { pane: pane_id, delta: -1 }));
        x += arrow_w;
    }
    let mut overflow = false;
    for (i, (label, dot_offset)) in chips.iter().enumerate().skip(scroll) {
        let w = widths[i];
        // Reserve room for the + button and a possible right arrow.
        if x + w + plus_w + arrow_w > max_x {
            overflow = true;
            break;
        }
        let is_active = i == active_tab;
        let mut style = if is_active { active_style } else { base };
        if tab_drag.is_some_and(|drag| pane.tabs[i].surface == drag.surface) {
            style = style.add_modifier(Modifier::DIM);
        }
        buf.set_stringn(x, bar.y, label, w as usize, style);
        if let (Some(offset), Some((_, color, bold))) = (dot_offset, tabs[i].1) {
            let dot_x = x + *offset as u16;
            if dot_x < max_x {
                let mut dot_style = style.fg(color);
                if bold {
                    dot_style = dot_style.add_modifier(Modifier::BOLD);
                }
                buf[(dot_x, bar.y)].set_style(dot_style);
            }
        }
        if tab_cfg.solid_background && is_active {
            buf[(x, bar.y)].set_symbol("▎").set_style(style.fg(theme.tab_rail));
        }
        if drop_index == Some(i) && x < max_x {
            buf[(x, bar.y)]
                .set_symbol("▌")
                .set_style(Style::default().fg(theme.tab_rail).add_modifier(Modifier::BOLD));
        }
        hits.push((
            Rect { x, y: bar.y, width: w, height: 1 },
            Hit::Tab { pane: pane_id, index: i },
        ));
        x += w;
    }
    if drop_index == Some(tabs.len()) && x < max_x {
        buf[(x, bar.y)]
            .set_symbol("▌")
            .set_style(Style::default().fg(theme.tab_rail).add_modifier(Modifier::BOLD));
    }
    if overflow && x + arrow_w <= max_x {
        let rect = Rect { x, y: bar.y, width: arrow_w, height: 1 };
        buf.set_stringn(x, bar.y, "›", 1, ctrl_style(rect));
        hits.push((rect, Hit::TabScroll { pane: pane_id, delta: 1 }));
        x += arrow_w;
    }
    if x + plus_w <= max_x {
        let rect = Rect { x, y: bar.y, width: plus_w, height: 1 };
        buf.set_stringn(x, bar.y, " + ", plus_w as usize, ctrl_style(rect));
        hits.push((rect, Hit::NewTab { pane: pane_id }));
    }
    if screen_view.zoomed == Some(pane_id) && bar.width >= 6 {
        let z_badge = "[Z]";
        let z_x = x1.saturating_sub(3);
        buf.set_stringn(z_x, bar.y, z_badge, 3, style.add_modifier(Modifier::BOLD));
    }
    app.hits.extend(hits);
}

/// Draw one pane's terminal content; returns the frame cursor position
/// when this pane is focused and its cursor is visible.
fn draw_content(
    app: &mut App,
    frame: &mut Frame,
    area: &PaneArea,
    focused: bool,
) -> Option<(u16, u16)> {
    let rect = area.content;
    if rect.width == 0 || rect.height == 0 {
        return None;
    }
    let surface = app.session.surface(area.surface)?;
    surface.take_dirty();
    if surface.kind() == SurfaceKind::Browser {
        super::omnibar::draw(app, frame, area);
        draw_browser_content(app, frame, area, &surface);
        return None;
    }

    let selection: Option<Selection> =
        app.selection.filter(|s| s.surface == area.surface && s.anchor != s.head);
    let selection_offset = selection.map(|_| app.surface_scroll_offset(area.surface)).unwrap_or(0);
    let theme = app.config.theme;

    let rs = app
        .render_states
        .entry(area.surface)
        .or_insert_with(|| RenderState::new().expect("render state alloc"));
    if surface.snapshot(rs).is_err() {
        return None;
    }
    rs.set_clean();

    let screen = frame.area();
    let buf = frame.buffer_mut();
    let max_cols = rect.width.min(screen.width.saturating_sub(rect.x)) as usize;
    let max_rows = rect.height.min(screen.height.saturating_sub(rect.y)) as usize;
    let colors = PaletteResolver::from_render_state(rs);

    rs.walk_rows(|row, _dirty, cells| {
        if row >= max_rows {
            return;
        }
        let y = rect.y + row as u16;
        render_vt_row(
            buf,
            rect.x,
            y,
            max_cols,
            cells,
            &colors,
            |col| {
                selection.is_some_and(|s| {
                    s.contains_viewport(col as u16, row as u16, selection_offset)
                })
            },
            &theme,
        );
    })
    .ok()?;

    // Rows beyond what the snapshot provided.
    let (_, snap_rows) = rs.size();
    for row in (snap_rows as usize)..max_rows {
        let y = rect.y + row as u16;
        for col in 0..max_cols {
            let x = rect.x + col as u16;
            buf[(x, y)]
                .set_symbol(" ")
                .set_style(Style::default())
                .set_diff_option(CellDiffOption::None);
        }
    }

    if focused {
        if let Some(cursor) = rs.cursor() {
            if (cursor.x as usize) < max_cols && (cursor.y as usize) < max_rows {
                return Some((rect.x + cursor.x, rect.y + cursor.y));
            }
        }
    }
    None
}

fn draw_browser_content(
    app: &mut App,
    frame: &mut Frame,
    area: &PaneArea,
    surface: &crate::session::SurfaceHandle,
) {
    let rect = area.content;
    let screen = frame.area();
    let max_cols = rect.width.min(screen.width.saturating_sub(rect.x));
    let max_rows = rect.height.min(screen.height.saturating_sub(rect.y));
    let buf = frame.buffer_mut();
    for row in 0..max_rows {
        for col in 0..max_cols {
            buf[(rect.x + col, rect.y + row)].set_symbol(" ").set_style(Style::default());
        }
    }

    let message = if matches!(surface.browser_status(), Some(BrowserStatus::Failed(_))) {
        let error = match surface.browser_status() {
            Some(BrowserStatus::Failed(error)) => error,
            _ => String::new(),
        };
        Some(format!("browser failed: {error}"))
    } else if matches!(surface.browser_status(), Some(BrowserStatus::Starting)) {
        Some("starting browser...".to_string())
    } else if surface.browser_url().is_none() {
        Some("browser panes are not supported over attach yet".to_string())
    } else if !app.graphics_supported {
        Some("terminal has no kitty graphics support".to_string())
    } else if surface.browser_frame().is_none() {
        let url = surface
            .browser_url()
            .or_else(|| {
                app.tree
                    .active_screen()
                    .and_then(|screen| screen.pane(area.pane))
                    .and_then(|pane| pane.tabs.get(pane.active_tab))
                    .map(|tab| tab.title.clone())
            })
            .unwrap_or_else(|| "browser".to_string());
        Some(format!("loading {}...", truncate(&url, 48)))
    } else {
        None
    };

    let Some(message) = message else { return };
    if max_cols == 0 || max_rows == 0 {
        return;
    }
    let text = truncate(&message, max_cols as usize);
    let text_w = text.chars().count() as u16;
    let x = rect.x + max_cols.saturating_sub(text_w) / 2;
    let y = rect.y + max_rows / 2;
    frame.buffer_mut().set_stringn(
        x,
        y,
        &text,
        max_cols as usize,
        Style::default().fg(Color::Indexed(244)),
    );
}

/// Scrollbar track. Visible whenever the surface has any scrollback
/// (total > viewport); hidden only when no scrolling is possible at all.
/// The whole track is clickable/draggable.
fn draw_scrollbar(app: &mut App, frame: &mut Frame, area: &PaneArea, focused: bool) {
    let Some(track) = area.track else { return };
    if track.height == 0 {
        return;
    }
    let dedicated_column = track.x + 1 < area.rect.x + area.rect.width;
    let screen = frame.area();
    let buf = frame.buffer_mut();
    if dedicated_column {
        for dy in 0..track.height {
            let y = track.y + dy;
            if track.x < screen.width && y < screen.height {
                buf[(track.x, y)].set_symbol(" ").set_style(Style::default());
            }
        }
    }
    let Some(surface) = app.session.surface(area.surface) else { return };
    if surface.kind() == SurfaceKind::Browser {
        return;
    }
    let Some(sb) = surface.with_terminal(|t| t.scrollbar()).flatten() else { return };
    if sb.total <= sb.len {
        return; // nothing to scroll: no scrollbar
    }

    let (thumb_y, thumb_len) = thumb_geometry(&sb, track.height);

    // Hovering/dragging the track grows the thumb glyph for a bigger target.
    let hovered = app.hover.is_some_and(|(hx, hy)| track.contains(hx, hy));
    let dragging = app.dragging_scrollbar() == Some(area.surface);
    let active = hovered || dragging;
    let glyph = if active { "▐" } else { "▕" };

    let thumb_style = if active || focused {
        Style::default().fg(Color::Indexed(252))
    } else {
        Style::default().fg(Color::Indexed(246))
    };
    for dy in 0..track.height {
        let y = track.y + dy;
        if track.x >= screen.width || y >= screen.height {
            continue;
        }
        // The track stays the border line (drawn by draw_box); only the
        // thumb overlays it with a solid bar.
        if dy >= thumb_y && dy < thumb_y + thumb_len {
            buf[(track.x, y)].set_symbol(glyph).set_style(thumb_style);
        }
    }
    app.hits.push((track, Hit::Scrollbar { surface: area.surface, track }));
}

fn push_resize_hits(app: &mut App, area: &PaneArea) {
    let rect = area.rect;
    if area.bar.is_none() || rect.width < 2 || rect.height < 2 {
        return;
    }
    let (x0, y0) = (rect.x, rect.y);
    let (x1, y1) = (rect.x + rect.width - 1, rect.y + rect.height - 1);
    let pane = area.pane;
    let cell = |x, y, horizontal, vertical| {
        (Rect { x, y, width: 1, height: 1 }, Hit::PaneResize { horizontal, vertical })
    };
    let mut hits = vec![
        cell(x0, y0, Some((pane, PaneEdge::Left)), Some((pane, PaneEdge::Top))),
        cell(x1, y0, Some((pane, PaneEdge::Right)), Some((pane, PaneEdge::Top))),
        cell(x0, y1, Some((pane, PaneEdge::Left)), Some((pane, PaneEdge::Bottom))),
        cell(x1, y1, Some((pane, PaneEdge::Right)), Some((pane, PaneEdge::Bottom))),
    ];
    if rect.height > 2 {
        hits.push((
            Rect { x: x0, y: y0 + 1, width: 1, height: rect.height - 2 },
            Hit::PaneResize { horizontal: Some((pane, PaneEdge::Left)), vertical: None },
        ));
        hits.push((
            Rect { x: x1, y: y0 + 1, width: 1, height: rect.height - 2 },
            Hit::PaneResize { horizontal: Some((pane, PaneEdge::Right)), vertical: None },
        ));
    }
    if rect.width > 2 {
        hits.push((
            Rect { x: x0 + 1, y: y0, width: rect.width - 2, height: 1 },
            Hit::PaneResize { horizontal: None, vertical: Some((pane, PaneEdge::Top)) },
        ));
        hits.push((
            Rect { x: x0 + 1, y: y1, width: rect.width - 2, height: 1 },
            Hit::PaneResize { horizontal: None, vertical: Some((pane, PaneEdge::Bottom)) },
        ));
    }
    app.hits.extend(hits);
}

#[derive(Clone, Copy)]
struct PaletteResolver {
    colors: [Rgb; 256],
    overridden: [bool; 256],
}

impl PaletteResolver {
    fn from_render_state(rs: &RenderState) -> Self {
        Self {
            colors: std::array::from_fn(|idx| rs.palette_color(idx as u8)),
            overridden: std::array::from_fn(|idx| rs.palette_overridden(idx as u8)),
        }
    }

    fn resolve(&self, spec: ColorSpec) -> Color {
        match spec {
            ColorSpec::Default => Color::Reset,
            ColorSpec::Rgb(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
            ColorSpec::Palette(idx) => {
                resolve_palette_color(idx, self.overridden[idx as usize], self.colors[idx as usize])
            }
        }
    }
}

fn resolve_palette_color(idx: u8, overridden: bool, rgb: Rgb) -> Color {
    if overridden {
        return Color::Rgb(rgb.r, rgb.g, rgb.b);
    }
    if idx < 16 {
        return BASIC_PALETTE_COLORS[idx as usize];
    }
    Color::Indexed(idx)
}

// ANSI palette slots 0-15 as host-terminal colors. Ratatui maps these to crossterm's
// dark/bright variants; crossterm 0.28 serializes them as the indexed equivalent of
// SGR 30-37 and 90-97 (foreground) or 40-47 and 100-107 (background).
const BASIC_PALETTE_COLORS: [Color; 16] = [
    Color::Black,        // 0: 30/40
    Color::Red,          // 1: 31/41
    Color::Green,        // 2: 32/42
    Color::Yellow,       // 3: 33/43
    Color::Blue,         // 4: 34/44
    Color::Magenta,      // 5: 35/45
    Color::Cyan,         // 6: 36/46
    Color::Gray,         // 7: 37/47
    Color::DarkGray,     // 8: 90/100
    Color::LightRed,     // 9: 91/101
    Color::LightGreen,   // 10: 92/102
    Color::LightYellow,  // 11: 93/103
    Color::LightBlue,    // 12: 94/104
    Color::LightMagenta, // 13: 95/105
    Color::LightCyan,    // 14: 96/106
    Color::White,        // 15: 97/107
];

/// Paint one VT snapshot row into Ratatui's buffer inside `[start_x, start_x + max_cols)`.
///
/// Guarantees that:
/// - A 2-column wide glyph at `col + 1 >= max_cols` is clipped to a styled blank
///   so it can never spill onto the pane's right border `│` or scrollbar.
/// - The trailing continuation column of a 2-column glyph is marked `skip = true`
///   so Ratatui's diff renderer never overwrites its right half or desyncs the
///   host terminal cursor.
/// - Any trailing columns beyond `cells.len()` are explicitly blanked with
///   `skip = false`.
#[allow(clippy::too_many_arguments)]
fn render_vt_row(
    buf: &mut ratatui::buffer::Buffer,
    start_x: u16,
    y: u16,
    max_cols: usize,
    cells: &[VtCell],
    colors: &PaletteResolver,
    is_selected: impl Fn(usize) -> bool,
    theme: &Theme,
) {
    let mut col = 0usize;
    while col < max_cols {
        let x = start_x + col as u16;
        let Some(cell) = cells.get(col) else {
            buf[(x, y)]
                .set_symbol(" ")
                .set_style(Style::default())
                .set_diff_option(CellDiffOption::None);
            col += 1;
            continue;
        };
        let sel = is_selected(col).then_some(theme);
        if cell.wide_spacer {
            // Orphaned continuation spacer: draw a clean blank so no stale glyph lingers.
            apply_blank_cell(&mut buf[(x, y)], cell, colors, sel);
            col += 1;
            continue;
        }
        let text_width = UnicodeWidthStr::width(cell.text.as_str());
        let is_wide = cell.wide || text_width > 1;
        if is_wide {
            if col + 1 >= max_cols || text_width > 2 {
                // Clip at right pane boundary (or abnormal >2-col cluster) so
                // the pane's right border `│` is never touched.
                apply_blank_cell(&mut buf[(x, y)], cell, colors, sel);
                col += 1;
                continue;
            }
            apply_cell(&mut buf[(x, y)], cell, colors, sel);
            buf[(x, y)].set_diff_option(CellDiffOption::None);
            let next_x = start_x + (col + 1) as u16;
            if let Some(spacer) = cells.get(col + 1) {
                let next_sel = is_selected(col + 1).then_some(theme);
                apply_blank_cell(&mut buf[(next_x, y)], spacer, colors, next_sel);
            } else {
                buf[(next_x, y)].set_symbol(" ").set_style(Style::default());
            }
            buf[(next_x, y)].set_diff_option(CellDiffOption::Skip);
            col += 2;
            continue;
        }
        apply_cell(&mut buf[(x, y)], cell, colors, sel);
        buf[(x, y)].set_diff_option(CellDiffOption::None);
        col += 1;
    }
}

fn cell_style(cell: &VtCell, colors: &PaletteResolver, selected: Option<&Theme>) -> Style {
    let mut style = Style::default();
    style = style.fg(colors.resolve(cell.fg));
    style = style.bg(colors.resolve(cell.bg));
    let mut modifier = Modifier::empty();
    if cell.bold {
        modifier |= Modifier::BOLD;
    }
    if cell.faint {
        modifier |= Modifier::DIM;
    }
    if cell.italic {
        modifier |= Modifier::ITALIC;
    }
    if cell.underline {
        modifier |= Modifier::UNDERLINED;
    }
    if cell.strikethrough {
        modifier |= Modifier::CROSSED_OUT;
    }
    if cell.inverse {
        modifier |= Modifier::REVERSED;
    }
    if cell.blink {
        modifier |= Modifier::SLOW_BLINK;
    }
    if cell.invisible {
        modifier |= Modifier::HIDDEN;
    }
    style = style.add_modifier(modifier);
    // Selection paints the themed background over the cell (the color
    // comes from mux.json, else the user's Ghostty selection-background,
    // else a dark grey default).
    if let Some(theme) = selected {
        style = style.bg(theme.selection_bg);
        if let Some(fg) = theme.selection_fg {
            style = style.fg(fg);
        }
        style = style.remove_modifier(Modifier::REVERSED);
    }
    style
}

fn apply_blank_cell(
    target: &mut ratatui::buffer::Cell,
    cell: &VtCell,
    colors: &PaletteResolver,
    selected: Option<&Theme>,
) {
    target.set_symbol(" ");
    target.set_style(cell_style(cell, colors, selected));
    target.set_diff_option(CellDiffOption::None);
}

fn apply_cell(
    target: &mut ratatui::buffer::Cell,
    cell: &VtCell,
    colors: &PaletteResolver,
    selected: Option<&Theme>,
) {
    if cell.text.is_empty() {
        target.set_symbol(" ");
    } else {
        target.set_symbol(&cell.text);
    }
    target.set_style(cell_style(cell, colors, selected));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_tab_background_prefers_workspace_then_theme_then_default() {
        assert_eq!(active_tab_background(Some(Color::Blue), Some(Color::Red), true), Color::Blue);
        assert_eq!(active_tab_background(None, Some(Color::Red), true), Color::Red);
        assert_eq!(active_tab_background(None, None, false), Color::Indexed(238));
    }

    #[test]
    fn palette_color_mapping_preserves_host_palette_when_not_overridden() {
        let rgb = Rgb { r: 1, g: 2, b: 3 };
        let expected = [
            Color::Black,
            Color::Red,
            Color::Green,
            Color::Yellow,
            Color::Blue,
            Color::Magenta,
            Color::Cyan,
            Color::Gray,
            Color::DarkGray,
            Color::LightRed,
            Color::LightGreen,
            Color::LightYellow,
            Color::LightBlue,
            Color::LightMagenta,
            Color::LightCyan,
            Color::White,
        ];

        for (idx, color) in expected.into_iter().enumerate() {
            assert_eq!(resolve_palette_color(idx as u8, false, rgb), color);
        }
        assert_eq!(resolve_palette_color(16, false, rgb), Color::Indexed(16));
        assert_eq!(resolve_palette_color(196, false, rgb), Color::Indexed(196));
    }

    #[test]
    fn palette_color_mapping_renders_overrides_as_rgb() {
        let rgb = Rgb { r: 1, g: 2, b: 3 };
        assert_eq!(resolve_palette_color(1, true, rgb), Color::Rgb(1, 2, 3));
        assert_eq!(resolve_palette_color(196, true, rgb), Color::Rgb(1, 2, 3));
    }

    #[test]
    fn border_style_distinguishes_flashing_blocked_unread_and_focus() {
        let theme = Theme::default();
        assert_eq!(
            border_style(&theme, false, PaneAttention::Flashing).fg,
            Some(Color::White)
        );
        assert_eq!(
            border_style(&theme, false, PaneAttention::Blocked).fg,
            Some(Color::Red)
        );
        assert!(border_style(&theme, true, PaneAttention::Blocked)
            .add_modifier
            .contains(Modifier::BOLD));
        assert_eq!(
            border_style(&theme, false, PaneAttention::Unread).fg,
            Some(Color::Yellow)
        );
        assert_eq!(
            border_style(&theme, false, PaneAttention::Done).fg,
            Some(Color::LightBlue)
        );
        assert_eq!(
            border_style(&theme, true, PaneAttention::None).fg,
            Some(theme.border_active)
        );
        assert_eq!(
            border_style(&theme, false, PaneAttention::None).fg,
            Some(theme.border_inactive)
        );
    }

    #[test]
    fn pane_attention_prioritizes_flashing_then_blocked_then_unread_across_all_tabs() {
        let make_tab = |surface, agent_state| TabView {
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
        let pane = PaneView {
            id: 1,
            short_id: "1".into(),
            name: None,
            active_tab: 0,
            worktrees: vec![],
            tabs: vec![
                make_tab(10, Some(AgentState::Idle)),
                make_tab(11, Some(AgentState::Blocked)),
            ],
        };
        let mut unread = HashSet::new();
        unread.insert(10);

        assert_eq!(pane_attention_for(Some(&pane), &unread, true), PaneAttention::Flashing);
        assert_eq!(pane_attention_for(Some(&pane), &unread, false), PaneAttention::Blocked);

        let pane_unread_only = PaneView {
            tabs: vec![make_tab(10, Some(AgentState::Working))],
            ..pane.clone()
        };
        assert_eq!(
            pane_attention_for(Some(&pane_unread_only), &unread, false),
            PaneAttention::Unread
        );
        assert_eq!(
            pane_attention_for(Some(&pane_unread_only), &HashSet::new(), false),
            PaneAttention::None
        );

        let pane_done_only = PaneView {
            tabs: vec![make_tab(12, Some(AgentState::Done))],
            ..pane
        };
        assert_eq!(
            pane_attention_for(Some(&pane_done_only), &HashSet::new(), false),
            PaneAttention::Done
        );
    }

    #[test]
    fn format_tab_chip_keeps_dot_clear_of_active_rail_column() {
        let (chip, offset) = format_tab_chip("1 claude", 7, Some("●"));
        assert_eq!(chip, " ● 1 claude ");
        assert_eq!(offset, Some(1), "column 0 stays free for active tab rail");

        let (padded, offset_padded) = format_tab_chip("1", 11, Some("○"));
        let idx = offset_padded.unwrap();
        assert!(idx >= 1);
        assert_eq!(padded.chars().nth(idx), Some('○'));

        let (plain, no_offset) = format_tab_chip("1", 7, None);
        assert_eq!(plain, "   1   ");
        assert_eq!(no_offset, None);
    }

    #[test]
    fn render_vt_row_marks_wide_spacer_skipped_and_clips_right_edge() {
        let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 6, 1));
        // Paint a right border at x = 5 to confirm content in x = 1..5 never touches it.
        buf[(5, 0)].set_symbol("│");
        let rs = RenderState::new().unwrap();
        let colors = PaletteResolver::from_render_state(&rs);
        let theme = Theme::default();

        let cells = vec![
            VtCell { text: "中".into(), wide: true, ..Default::default() },
            VtCell { text: String::new(), wide_spacer: true, ..Default::default() },
            VtCell { text: "a".into(), ..Default::default() },
            // Wide char landing at the last content column (col 3 of max_cols=4):
            // must be clipped to space so it cannot overwrite the border at x=5.
            VtCell { text: "🚀".into(), wide: true, ..Default::default() },
        ];

        render_vt_row(&mut buf, 1, 0, 4, &cells, &colors, |_| false, &theme);

        assert_eq!(buf[(1, 0)].symbol(), "中");
        assert_eq!(buf[(1, 0)].diff_option, CellDiffOption::None);
        assert_eq!(
            buf[(2, 0)].diff_option,
            CellDiffOption::Skip,
            "wide-char trailing column must be marked CellDiffOption::Skip"
        );
        assert_eq!(buf[(3, 0)].symbol(), "a");
        assert_eq!(buf[(3, 0)].diff_option, CellDiffOption::None);
        assert_eq!(buf[(4, 0)].symbol(), " ", "right-edge wide char must clip to space");
        assert_eq!(buf[(4, 0)].diff_option, CellDiffOption::None);
        assert_eq!(buf[(5, 0)].symbol(), "│", "right pane border must remain untouched");
    }
}
