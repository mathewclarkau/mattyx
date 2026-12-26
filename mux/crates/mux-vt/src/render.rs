//! Viewport frame snapshot (`RenderState`) decoupled from `Terminal` so TUI
//! drawing never holds the terminal mutex while painting.

use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell as TermCell, Flags};
use alacritty_terminal::term::{TermDamage, TermMode};
use alacritty_terminal::vte::ansi::{
    Color, CursorShape as VteCursorShape, NamedColor,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::terminal::{
    default_palette_256, is_unwritten_blank, Rgb, Terminal, FLAG_BLINK,
};
use crate::Result;

/// Global dirty state after a [`RenderState::update`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dirty {
    Clean,
    Partial,
    Full,
}

/// Cursor visual shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorShape {
    Bar,
    Block,
    Underline,
    BlockHollow,
}

/// Cursor state within the viewport.
#[derive(Debug, Clone, Copy)]
pub struct CursorInfo {
    pub x: u16,
    pub y: u16,
    pub shape: CursorShape,
    pub blinking: bool,
}

/// A terminal color as authored by the application, before palette resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorSpec {
    #[default]
    Default,
    Palette(u8),
    Rgb(Rgb),
}

/// One rendered cell.
///
/// `text` is empty for blank cells (draw a space with `bg`). Wide
/// graphemes occupy the head cell; the following spacer cell also has
/// empty text. Colors preserve palette indices unless the application
/// authored direct RGB.
///
/// ## ABI Decision: `underline: bool` and no `hyperlink` field
/// `Cell` intentionally preserves `pub underline: bool` (matching
/// `Flags::ALL_UNDERLINES`) and omits any `hyperlink` field because `mux-tui`'s
/// `ratatui` renderer (`mux-tui/src/ui/pane.rs`) consumes only
/// `Modifier::UNDERLINED` and has no hyperlink rendering. Meanwhile,
/// [`Terminal::vt_replay`] preserves all SGR `4:x` underline styles (`4`,
/// `4:2`, `4:3`, `4:4`, `4:5`), SGR `58` underline color, and `OSC 8` hyperlinks
/// losslessly across attach/detach.
#[derive(Debug, Clone, Default)]
pub struct Cell {
    pub text: String,
    pub fg: ColorSpec,
    pub bg: ColorSpec,
    pub bold: bool,
    pub faint: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub inverse: bool,
    pub blink: bool,
    pub invisible: bool,
    /// True when this cell is the leading column of a 2-column wide glyph.
    pub wide: bool,
    /// True when this cell is a wide-character continuation spacer (`WIDE_CHAR_SPACER`
    /// or `LEADING_WIDE_CHAR_SPACER`).
    pub wide_spacer: bool,
}

#[derive(Default)]
struct RowSnapshot {
    dirty: bool,
    cells: Vec<Cell>,
}

/// Snapshot of everything needed to draw one frame of a terminal.
///
/// Update it while holding exclusive access to the [`Terminal`]; reading
/// afterwards no longer touches the terminal, so pty IO can continue
/// concurrently.
pub struct RenderState {
    cols: u16,
    rows_len: u16,
    dirty: Dirty,
    rows: Vec<RowSnapshot>,
    cursor: Option<CursorInfo>,
    default_bg: Rgb,
    default_fg: Rgb,
    palette: [Rgb; 256],
    default_palette: [Rgb; 256],
}

impl RenderState {
    pub fn new() -> Result<Self> {
        let def = *default_palette_256();
        Ok(Self {
            cols: 0,
            rows_len: 0,
            dirty: Dirty::Clean,
            rows: Vec::new(),
            cursor: None,
            default_bg: Rgb { r: 0, g: 0, b: 0 },
            default_fg: Rgb { r: 255, g: 255, b: 255 },
            palette: def,
            default_palette: def,
        })
    }

    /// Snapshot the terminal's viewport into this render state.
    pub fn update(&mut self, terminal: &mut Terminal) -> Result<()> {
        terminal.flush_expired_sync();

        let cols = terminal.cols();
        let rows_len = terminal.rows();
        let size_changed = self.cols != cols || self.rows_len != rows_len;
        self.cols = cols;
        self.rows_len = rows_len;

        // Resize row buffers preserving existing Cell/String capacities.
        let nrows = rows_len as usize;
        let ncols = cols as usize;
        if self.rows.len() < nrows {
            self.rows.resize_with(nrows, RowSnapshot::default);
        } else {
            self.rows.truncate(nrows);
        }

        // Extract damage from `Term` and reset `Term`'s damage tracker.
        {
            let forced_full = std::mem::replace(&mut terminal.handler.force_full_damage, false);
            let term = &mut terminal.handler.term;
            match term.damage() {
                TermDamage::Full => {
                    self.dirty = Dirty::Full;
                    for row in &mut self.rows {
                        row.dirty = true;
                    }
                }
                TermDamage::Partial(iter) => {
                    let mut any_row = false;
                    for bounds in iter {
                        if bounds.line < self.rows.len() {
                            self.rows[bounds.line].dirty = true;
                            any_row = true;
                        }
                    }
                    if size_changed || forced_full {
                        self.dirty = Dirty::Full;
                        for row in &mut self.rows {
                            row.dirty = true;
                        }
                    } else if any_row && self.dirty == Dirty::Clean {
                        self.dirty = Dirty::Partial;
                    }
                }
            }
            term.reset_damage();
        }

        // Snapshot palette and default colors.
        let def_pal = default_palette_256();
        self.default_palette = *def_pal;
        let colors = terminal.handler.term.colors();
        for idx in 0..256 {
            self.palette[idx] = colors[idx].map(Rgb::from).unwrap_or(def_pal[idx]);
        }
        self.default_bg = colors[NamedColor::Background]
            .map(Rgb::from)
            .or(terminal.host_default_bg)
            .unwrap_or(Rgb { r: 0, g: 0, b: 0 });
        self.default_fg = colors[NamedColor::Foreground]
            .map(Rgb::from)
            .or(terminal.host_default_fg)
            .unwrap_or(Rgb { r: 255, g: 255, b: 255 });

        let reverse_screen = terminal.handler.extra_modes.reverse_colors;

        // Snapshot viewport cells (`Line(-display_offset)` .. `Line(nrows - display_offset)`).
        let grid = terminal.handler.term.grid();
        let display_offset = grid.display_offset();
        for (r_idx, row_snap) in self.rows.iter_mut().enumerate() {
            let line = Line(r_idx as i32 - display_offset as i32);
            let grid_row = &grid[line];
            if row_snap.cells.len() < ncols {
                row_snap.cells.resize_with(ncols, Cell::default);
            } else {
                row_snap.cells.truncate(ncols);
            }
            for (c_idx, dst) in row_snap.cells.iter_mut().enumerate() {
                fill_cell_from_term(&grid_row[Column(c_idx)], dst, reverse_screen);
            }
        }

        // Snapshot cursor state (visible & inside viewport when not scrolled past it).
        let tm = *terminal.handler.term.mode();
        let style = terminal.handler.term.cursor_style();
        let cursor_visible =
            tm.contains(TermMode::SHOW_CURSOR) && style.shape != VteCursorShape::Hidden;
        if cursor_visible {
            let pt = grid.cursor.point;
            let vp_y = pt.line.0 + display_offset as i32;
            let vp_x = pt.column.0;
            if vp_y >= 0 && (vp_y as usize) < nrows && vp_x < ncols {
                let shape = match style.shape {
                    VteCursorShape::Beam => CursorShape::Bar,
                    VteCursorShape::Underline => CursorShape::Underline,
                    VteCursorShape::HollowBlock => CursorShape::BlockHollow,
                    VteCursorShape::Block | VteCursorShape::Hidden => CursorShape::Block,
                };
                self.cursor = Some(CursorInfo {
                    x: vp_x as u16,
                    y: vp_y as u16,
                    shape,
                    blinking: style.blinking,
                });
            } else {
                self.cursor = None;
            }
        } else {
            self.cursor = None;
        }

        Ok(())
    }

    pub fn dirty(&self) -> Dirty {
        self.dirty
    }

    /// Reset the global dirty flag after drawing a frame.
    pub fn set_clean(&mut self) {
        self.dirty = Dirty::Clean;
    }

    /// Viewport size as (cols, rows).
    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows_len)
    }

    /// Default background and foreground for this frame.
    pub fn default_colors(&self) -> (Rgb, Rgb) {
        (self.default_bg, self.default_fg)
    }

    /// Current palette entry for this frame, including OSC 4 overrides.
    pub fn palette_color(&self, idx: u8) -> Rgb {
        self.palette[idx as usize]
    }

    /// Whether this frame's palette entry differs from the terminal default.
    pub fn palette_overridden(&self, idx: u8) -> bool {
        let idx = idx as usize;
        self.palette[idx] != self.default_palette[idx]
    }

    /// Cursor state, or `None` when the cursor is invisible or outside the
    /// viewport (e.g. scrolled back).
    pub fn cursor(&self) -> Option<CursorInfo> {
        self.cursor
    }

    /// Walk every row of the snapshot top to bottom. The callback receives
    /// the row index, the row's dirty flag, and its cells. Row dirty flags
    /// are cleared as part of the walk.
    pub fn walk_rows(&mut self, mut f: impl FnMut(usize, bool, &[Cell])) -> Result<()> {
        for (idx, row) in self.rows.iter_mut().enumerate() {
            let dirty = row.dirty;
            row.dirty = false;
            f(idx, dirty, &row.cells);
        }
        Ok(())
    }

    /// Convenience: the viewport rendered as plain text lines (used by
    /// tests and debugging, not by the TUI hot path).
    pub fn text_lines(&mut self) -> Result<Vec<String>> {
        let mut lines = Vec::with_capacity(self.rows.len());
        self.walk_rows(|_, _, cells| {
            let mut line = String::new();
            for cell in cells {
                if cell.text.is_empty() {
                    line.push(' ');
                } else {
                    line.push_str(&cell.text);
                }
            }
            lines.push(line.trim_end().to_string());
        })?;
        Ok(lines)
    }
}

fn fill_cell_from_term(src: &TermCell, dst: &mut Cell, reverse_screen: bool) {
    dst.text.clear();
    let flags = src.flags;
    dst.wide = flags.contains(Flags::WIDE_CHAR);
    dst.wide_spacer = flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER);

    if !dst.wide_spacer && !is_unwritten_blank(src) {
        sanitize_cell_text(src.c, src.zerowidth(), dst.wide, &mut dst.text);
    }

    dst.fg = map_color_spec(src.fg);
    dst.bg = map_color_spec(src.bg);
    dst.bold = flags.contains(Flags::BOLD);
    dst.faint = flags.contains(Flags::DIM);
    dst.italic = flags.contains(Flags::ITALIC);
    dst.underline = flags.intersects(Flags::ALL_UNDERLINES);
    dst.strikethrough = flags.contains(Flags::STRIKEOUT);
    dst.inverse = flags.contains(Flags::INVERSE) ^ reverse_screen;
    dst.blink = flags.contains(FLAG_BLINK);
    dst.invisible = flags.contains(Flags::HIDDEN);
}

/// Sanitize a VT cell's base character + combining/zerowidth characters so
/// emitting it to a host terminal never injects raw control codes or inflates
/// a cell beyond its allocated VT column width (`1` for normal, `2` for wide).
///
/// Key protections:
/// - C0/DEL/C1 control characters are replaced/dropped so Ratatui never writes
///   raw escapes or cursor-motion bytes to the host terminal.
/// - Emoji Variation Selector-16 (`U+FE0F`) is dropped on 1-column cells:
///   `alacritty_terminal` packs `U+FE0F` into `zerowidth()` without widening
///   the cell, while host terminals (Ghostty, iTerm2, Kitty, Terminal.app)
///   render `<sym>\u{fe0f}` at width 2, shifting the row onto pane borders.
/// - Zero-Width Joiner (`U+200D`) terminates the cluster so multi-emoji ZWJ
///   sequences cannot expand to width 2 or 4 in terminals without ligature
///   support.
/// - Final `UnicodeWidthStr::width` is clamped to `allowed_width`.
fn sanitize_cell_text(base: char, zerowidth: Option<&[char]>, wide: bool, out: &mut String) {
    let allowed_width = if wide { 2 } else { 1 };
    let clean_base = if base.is_control() { ' ' } else { base };
    let base_width = UnicodeWidthChar::width(clean_base).unwrap_or(0);
    if base_width > allowed_width {
        out.push(' ');
        return;
    }
    out.push(clean_base);

    if let Some(zw) = zerowidth {
        for &ch in zw {
            if ch.is_control() {
                continue;
            }
            // Stop at ZWJ so joined emoji clusters cannot widen past the cell.
            if ch == '\u{200d}' {
                break;
            }
            // Drop Emoji Presentation Selector (FE0F) and skin-tone modifiers
            // on 1-column cells so host terminals do not widen them to 2 cols.
            if !wide && (ch == '\u{fe0f}' || ('\u{1f3fb}'..='\u{1f3ff}').contains(&ch)) {
                continue;
            }
            let prev_len = out.len();
            out.push(ch);
            if UnicodeWidthStr::width(out.as_str()) > allowed_width {
                out.truncate(prev_len);
            }
        }
    }
}

fn map_color_spec(color: Color) -> ColorSpec {
    match color {
        Color::Named(NamedColor::Foreground | NamedColor::Background | NamedColor::Cursor) => {
            ColorSpec::Default
        }
        Color::Named(named) => {
            let n = named as usize;
            if n < 16 {
                ColorSpec::Palette(n as u8)
            } else if (259..267).contains(&n) {
                ColorSpec::Palette((n - 259) as u8)
            } else if n == NamedColor::BrightForeground as usize {
                ColorSpec::Palette(15)
            } else {
                ColorSpec::Default
            }
        }
        Color::Indexed(idx) => ColorSpec::Palette(idx),
        Color::Spec(rgb) => ColorSpec::Rgb(Rgb::from(rgb)),
    }
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<RenderState>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_control_chars_from_base_and_zerowidth() {
        let mut out = String::new();
        sanitize_cell_text('\x1b', Some(&['\r', '\n', '\x7f']), false, &mut out);
        assert_eq!(out, " ");
    }

    #[test]
    fn sanitize_strips_fe0f_and_zwj_from_single_width_cells_but_keeps_accents() {
        let mut warn = String::new();
        sanitize_cell_text('⚠', Some(&['\u{fe0f}']), false, &mut warn);
        assert_eq!(warn, "⚠");
        assert_eq!(UnicodeWidthStr::width(warn.as_str()), 1);

        let mut accented = String::new();
        sanitize_cell_text('e', Some(&['\u{0301}']), false, &mut accented);
        assert_eq!(accented, "e\u{0301}");
        assert_eq!(UnicodeWidthStr::width(accented.as_str()), 1);

        let mut zwj = String::new();
        sanitize_cell_text('👨', Some(&['\u{200d}', '💻']), true, &mut zwj);
        assert_eq!(zwj, "👨");
        assert!(UnicodeWidthStr::width(zwj.as_str()) <= 2);
    }

    #[test]
    fn sanitize_clamps_wide_base_char_when_cell_not_marked_wide() {
        let mut out = String::new();
        sanitize_cell_text('中', None, false, &mut out);
        assert_eq!(out, " ");
    }
}
