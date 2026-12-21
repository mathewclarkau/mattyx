//! Pure-Rust terminal state machine wrapping `alacritty_terminal::Term` and
//! `alacritty_terminal::vte::ansi::Processor`.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, GridCell, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell as TermCell, CellExtra, Flags, LineLength};
use alacritty_terminal::term::{Config as TermConfig, Term, TermMode, MIN_COLUMNS};
use alacritty_terminal::vte::ansi::{
    self, Attr, CharsetIndex, ClearMode, Color, CursorShape as VteCursorShape, CursorStyle,
    Handler, Hyperlink as VteHyperlink, KeyboardModes, KeyboardModesApplyBehavior, LineClearMode,
    ModifyOtherKeys, NamedColor, PrivateMode, Processor, Rgb as VteRgb, ScpCharPath, ScpUpdateMode,
    StandardCharset, StdSyncHandler, TabulationClearMode,
};

use crate::key::KeyboardState;
use crate::Result;

/// Unused bit 15 in `alacritty_terminal::term::cell::Flags` (`0x0001..=0x4000`
/// are occupied by `INVERSE..=DASHED_UNDERLINE`), repurposed to preserve SGR 5/6
/// blink through cell storage and `RenderState` snapshots.
pub(crate) const FLAG_BLINK: Flags = Flags::from_bits_retain(0x8000);

const _: () = {
    assert!(FLAG_BLINK.bits() == 0x8000);
    assert!(Flags::all().bits() & FLAG_BLINK.bits() == 0);
};

/// Shared zero-cost marker `CellExtra` attached to explicitly printed `' '`
/// cells (`Handler::input(' ')`) when no underline color or hyperlink is set.
///
/// Unwritten and erased cells (`\x1b[K`, `\x1b[2J`, `\x1b[X`, `Cell::default()`,
/// `Cell::from(bg)`) always leave `extra == None`, allowing `RenderState` and
/// `vt_replay` to distinguish an application-authored `' '` (`cell.text == " "`)
/// from an unwritten/erased blank cell (`cell.text == ""`).
fn explicit_space_extra() -> &'static Arc<CellExtra> {
    static EXTRA: OnceLock<Arc<CellExtra>> = OnceLock::new();
    EXTRA.get_or_init(|| Arc::new(CellExtra::default()))
}

/// Standard xterm 256-color palette (16 ANSI colors, 6x6x6 color cube, 24-step
/// grayscale ramp).
pub(crate) fn default_palette_256() -> &'static [Rgb; 256] {
    static PALETTE: OnceLock<[Rgb; 256]> = OnceLock::new();
    PALETTE.get_or_init(|| {
        let mut p = [Rgb::default(); 256];
        const ANSI16: [(u8, u8, u8); 16] = [
            (0, 0, 0),
            (205, 0, 0),
            (0, 205, 0),
            (205, 205, 0),
            (0, 0, 238),
            (205, 0, 205),
            (0, 205, 205),
            (229, 229, 229),
            (127, 127, 127),
            (255, 0, 0),
            (0, 255, 0),
            (255, 255, 0),
            (92, 92, 255),
            (255, 0, 255),
            (0, 255, 255),
            (255, 255, 255),
        ];
        for (i, &(r, g, b)) in ANSI16.iter().enumerate() {
            p[i] = Rgb { r, g, b };
        }
        let cube_level = |v: usize| -> u8 {
            if v == 0 {
                0
            } else {
                (55 + v * 40) as u8
            }
        };
        for idx in 16..232 {
            let n = idx - 16;
            p[idx] = Rgb {
                r: cube_level(n / 36),
                g: cube_level((n / 6) % 6),
                b: cube_level(n % 6),
            };
        }
        for idx in 232..256 {
            let v = (8 + (idx - 232) * 10) as u8;
            p[idx] = Rgb { r: v, g: v, b: v };
        }
        p
    })
}

/// RGB color triple.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl From<VteRgb> for Rgb {
    fn from(c: VteRgb) -> Self {
        Self { r: c.r, g: c.g, b: c.b }
    }
}

impl From<Rgb> for VteRgb {
    fn from(c: Rgb) -> Self {
        Self { r: c.r, g: c.g, b: c.b }
    }
}

/// Which screen buffer is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Primary,
    Alternate,
}

/// Scrollbar geometry for the viewport, in rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scrollbar {
    /// Total scrollable rows (scrollback + screen).
    pub total: u64,
    /// Row offset of the viewport within `total`.
    pub offset: u64,
    /// Viewport height in rows.
    pub len: u64,
}

impl Scrollbar {
    /// Whether the viewport is scrolled away from the live bottom.
    pub fn scrolled_back(&self) -> bool {
        self.offset + self.len < self.total
    }
}

/// Callback invoked with bytes the terminal wants written to the pty.
pub type PtyWriteFn = Box<dyn FnMut(&[u8]) + Send>;
/// Parameterless notification callback (title changed, bell).
pub type NotifyFn = Box<dyn FnMut() + Send>;
/// Callback invoked when a child emits an OSC 52 clipboard write (`ClipboardStore`).
pub type ClipboardStoreFn = Box<dyn FnMut(&str) + Send>;

/// Maximum OSC 52 payload forwarded per event (1 MiB) to bound event-bus memory.
const MAX_OSC52_BYTES: usize = 1024 * 1024;

/// Host callbacks invoked synchronously during [`Terminal::vt_write`].
///
/// Callbacks must not touch the [`Terminal`] that invoked them; queue work and
/// act on it after `vt_write` returns.
#[derive(Default)]
pub struct Callbacks {
    /// The terminal needs to write bytes back to the pty (query responses,
    /// device status reports, ...).
    pub on_pty_write: Option<PtyWriteFn>,
    /// The terminal title changed (OSC 0/2). Read it with
    /// [`Terminal::title`] after `vt_write` returns.
    pub on_title_changed: Option<NotifyFn>,
    /// BEL received.
    pub on_bell: Option<NotifyFn>,
    /// Child PTY wrote text to the clipboard via OSC 52 (`\x1b]52;c;<b64>...`).
    pub on_clipboard_store: Option<ClipboardStoreFn>,
}

#[derive(Clone, Copy)]
struct TermDims {
    cols: usize,
    lines: usize,
}

impl Dimensions for TermDims {
    fn total_lines(&self) -> usize {
        self.lines
    }

    fn screen_lines(&self) -> usize {
        self.lines
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

#[derive(Clone, Default)]
pub(crate) struct EventQueue {
    events: Arc<Mutex<Vec<Event>>>,
}

impl EventQueue {
    fn drain(&self) -> Vec<Event> {
        let mut guard = self.events.lock().unwrap();
        std::mem::take(&mut *guard)
    }
}

impl EventListener for EventQueue {
    fn send_event(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ExtraModes {
    /// DEC `?3` (`DECCOLM` 132-column mode, gated by DEC `?40`).
    pub column_mode_132: bool,
    /// DEC `?5` (`DECSCNM` reverse video).
    pub reverse_colors: bool,
    /// DEC `?9` (X10 mouse click reporting).
    pub x10_mouse: bool,
    /// DEC `?40` (allow `DECCOLM` `?3h`/`?3l`, default `false`).
    pub allow_deccolm: bool,
    /// DEC `?67` (`DECBKM` backarrow sends BS `0x08`).
    pub backarrow_is_bs: bool,
    /// DEC `?1036` / `?1039` (Meta/Alt sends ESC prefix).
    pub alt_sends_esc: bool,
}

impl Default for ExtraModes {
    fn default() -> Self {
        Self {
            column_mode_132: false,
            reverse_colors: false,
            x10_mouse: false,
            allow_deccolm: false,
            backarrow_is_bs: false,
            alt_sends_esc: true,
        }
    }
}

/// Wrapper around `alacritty_terminal::Term` intercepting `vte::ansi::Handler`
/// events so we track title stack, custom tabstops, scroll region, active
/// charset, `modifyOtherKeys`, SGR blink, explicit spaces, and DEC private
/// modes not natively tracked or gated by `Term` (`?3`, `?5`, `?9`, `?40`,
/// `?47`, `?67`, `?1036`, `?1039`, `?1047`).
pub(crate) struct HandlerWrapper {
    pub term: Term<EventQueue>,
    pub events: EventQueue,
    pub max_scrollback: usize,
    pub title: Option<String>,
    pub title_stack: Vec<Option<String>>,
    pub extra_modes: ExtraModes,
    pub modify_other_keys: u8,
    pub scroll_region: (usize, usize),
    pub tabs: Vec<bool>,
    pub active_charset: CharsetIndex,
    pub force_full_damage: bool,
}

impl HandlerWrapper {
    fn new(cols: usize, rows: usize, max_scrollback: usize) -> Self {
        let config = TermConfig {
            scrolling_history: max_scrollback,
            kitty_keyboard: true,
            ..TermConfig::default()
        };
        let dims = TermDims { cols, lines: rows };
        let events = EventQueue::default();
        let term = Term::new(config, &dims, events.clone());
        let tabs = (0..cols).map(|i| i % 8 == 0).collect();
        Self {
            term,
            events,
            max_scrollback,
            title: None,
            title_stack: Vec::new(),
            extra_modes: ExtraModes::default(),
            modify_other_keys: 0,
            scroll_region: (0, rows),
            tabs,
            active_charset: CharsetIndex::G0,
            force_full_damage: false,
        }
    }

    fn resize(&mut self, cols: usize, rows: usize) {
        let old_cols = self.term.columns();
        let is_alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        let old_history = self.term.history_size();
        if !is_alt && cols < old_cols && self.max_scrollback == 0 {
            self.term.grid_mut().update_history(rows);
        }

        self.term.resize(TermDims { cols, lines: rows });

        // `alacritty_terminal`'s `shrink_columns` pushes newly wrapped lines
        // into scrollback even when blank unwritten rows remain below the
        // cursor. Pull those wrapped lines back into the viewport up to the
        // count of trailing empty rows below the cursor.
        if !is_alt && cols < old_cols {
            let new_history = self.term.history_size();
            if new_history > old_history {
                let cursor_line = (self.term.grid().cursor.point.line.0.max(0) as usize)
                    .min(rows.saturating_sub(1));
                let mut empty_below = 0usize;
                for r in ((cursor_line + 1)..rows).rev() {
                    let row = &self.term.grid()[Line(r as i32)];
                    if (0..cols).all(|c| row[Column(c)].is_empty()) {
                        empty_below += 1;
                    } else {
                        break;
                    }
                }
                let reclaim = (new_history - old_history).min(empty_below);
                if reclaim > 0 {
                    self.term.resize(TermDims { cols, lines: rows + reclaim });
                    self.term.resize(TermDims { cols, lines: rows });
                }
            }
            if self.max_scrollback == 0 {
                self.term.grid_mut().update_history(0);
            }
        }

        self.scroll_region = (0, rows);
        if old_cols != cols {
            let mut idx = self.tabs.len();
            self.tabs.resize_with(cols, || {
                let stop = idx % 8 == 0;
                idx += 1;
                stop
            });
        }
    }
}

impl Handler for HandlerWrapper {
    fn set_title(&mut self, title: Option<String>) {
        self.title.clone_from(&title);
        self.term.set_title(title);
    }

    fn set_cursor_style(&mut self, style: Option<CursorStyle>) {
        self.term.set_cursor_style(style);
    }

    fn set_cursor_shape(&mut self, shape: VteCursorShape) {
        self.term.set_cursor_shape(shape);
    }

    fn input(&mut self, c: char) {
        if c == ' ' && self.term.grid().cursor.template.extra.is_none() {
            self.term.grid_mut().cursor.template.extra = Some(Arc::clone(explicit_space_extra()));
            self.term.input(c);
            self.term.grid_mut().cursor.template.extra = None;
        } else {
            self.term.input(c);
        }
    }

    fn goto(&mut self, line: i32, col: usize) {
        self.term.goto(line, col);
    }

    fn goto_line(&mut self, line: i32) {
        self.term.goto_line(line);
    }

    fn goto_col(&mut self, col: usize) {
        self.term.goto_col(col);
    }

    fn insert_blank(&mut self, count: usize) {
        self.term.insert_blank(count);
    }

    fn move_up(&mut self, rows: usize) {
        self.term.move_up(rows);
    }

    fn move_down(&mut self, rows: usize) {
        self.term.move_down(rows);
    }

    fn identify_terminal(&mut self, intermediate: Option<char>) {
        self.term.identify_terminal(intermediate);
    }

    fn device_status(&mut self, arg: usize) {
        self.term.device_status(arg);
    }

    fn move_forward(&mut self, cols: usize) {
        self.term.move_forward(cols);
    }

    fn move_backward(&mut self, cols: usize) {
        self.term.move_backward(cols);
    }

    fn move_down_and_cr(&mut self, rows: usize) {
        self.term.move_down_and_cr(rows);
    }

    fn move_up_and_cr(&mut self, rows: usize) {
        self.term.move_up_and_cr(rows);
    }

    fn put_tab(&mut self, count: u16) {
        self.term.put_tab(count);
    }

    fn backspace(&mut self) {
        self.term.backspace();
    }

    fn carriage_return(&mut self) {
        self.term.carriage_return();
    }

    fn linefeed(&mut self) {
        self.term.linefeed();
    }

    fn bell(&mut self) {
        self.term.bell();
    }

    fn substitute(&mut self) {
        self.term.substitute();
    }

    fn newline(&mut self) {
        self.term.newline();
    }

    fn set_horizontal_tabstop(&mut self) {
        let col = self.term.grid().cursor.point.column.0;
        if col < self.tabs.len() {
            self.tabs[col] = true;
        }
        self.term.set_horizontal_tabstop();
    }

    fn scroll_up(&mut self, rows: usize) {
        self.term.scroll_up(rows);
    }

    fn scroll_down(&mut self, rows: usize) {
        self.term.scroll_down(rows);
    }

    fn insert_blank_lines(&mut self, count: usize) {
        self.term.insert_blank_lines(count);
    }

    fn delete_lines(&mut self, count: usize) {
        self.term.delete_lines(count);
    }

    fn erase_chars(&mut self, count: usize) {
        self.term.erase_chars(count);
    }

    fn delete_chars(&mut self, count: usize) {
        self.term.delete_chars(count);
    }

    fn move_backward_tabs(&mut self, count: u16) {
        self.term.move_backward_tabs(count);
    }

    fn move_forward_tabs(&mut self, count: u16) {
        self.term.move_forward_tabs(count);
    }

    fn save_cursor_position(&mut self) {
        self.term.save_cursor_position();
    }

    fn restore_cursor_position(&mut self) {
        self.term.restore_cursor_position();
    }

    fn clear_line(&mut self, mode: LineClearMode) {
        self.term.clear_line(mode);
    }

    fn clear_screen(&mut self, mode: ClearMode) {
        if matches!(mode, ClearMode::All) && !self.term.mode().contains(TermMode::ALT_SCREEN) {
            // ECMA-48 `ED 2` (`\x1b[2J`): erase the active viewport in place
            // without scrolling its rows into scrollback history.
            self.term.grid_mut().reset_region(..);
            self.term.selection = None;
            self.force_full_damage = true;
        } else {
            self.term.clear_screen(mode);
        }
    }

    fn clear_tabs(&mut self, mode: TabulationClearMode) {
        match mode {
            TabulationClearMode::Current => {
                let col = self.term.grid().cursor.point.column.0;
                if col < self.tabs.len() {
                    self.tabs[col] = false;
                }
            }
            TabulationClearMode::All => {
                self.tabs.fill(false);
            }
        }
        self.term.clear_tabs(mode);
    }

    fn set_tabs(&mut self, interval: u16) {
        self.term.set_tabs(interval);
    }

    fn reset_state(&mut self) {
        self.term.reset_state();
        self.title = None;
        self.title_stack.clear();
        self.extra_modes = ExtraModes::default();
        self.modify_other_keys = 0;
        let rows = self.term.screen_lines();
        let cols = self.term.columns();
        self.scroll_region = (0, rows);
        self.tabs = (0..cols).map(|i| i % 8 == 0).collect();
        self.active_charset = CharsetIndex::G0;
    }

    fn reverse_index(&mut self) {
        self.term.reverse_index();
    }

    fn terminal_attribute(&mut self, attr: Attr) {
        match attr {
            Attr::BlinkSlow | Attr::BlinkFast => {
                self.term.grid_mut().cursor.template.flags.insert(FLAG_BLINK);
            }
            Attr::CancelBlink => {
                self.term.grid_mut().cursor.template.flags.remove(FLAG_BLINK);
            }
            _ => self.term.terminal_attribute(attr),
        }
    }

    fn set_mode(&mut self, mode: ansi::Mode) {
        self.term.set_mode(mode);
    }

    fn unset_mode(&mut self, mode: ansi::Mode) {
        self.term.unset_mode(mode);
    }

    fn report_mode(&mut self, mode: ansi::Mode) {
        self.term.report_mode(mode);
    }

    fn set_private_mode(&mut self, mode: PrivateMode) {
        match mode {
            PrivateMode::Named(ansi::NamedPrivateMode::ColumnMode) => {
                if !self.extra_modes.allow_deccolm {
                    self.extra_modes.column_mode_132 = false;
                    return;
                }
                self.extra_modes.column_mode_132 = true;
                self.scroll_region = (0, self.term.screen_lines());
                self.term.set_private_mode(mode);
            }
            PrivateMode::Unknown(5) => {
                self.extra_modes.reverse_colors = true;
            }
            PrivateMode::Unknown(9) => {
                self.extra_modes.x10_mouse = true;
            }
            PrivateMode::Unknown(40) => {
                self.extra_modes.allow_deccolm = true;
            }
            PrivateMode::Unknown(47 | 1047) => {
                if !self.term.mode().contains(TermMode::ALT_SCREEN) {
                    self.term.swap_alt();
                }
            }
            PrivateMode::Unknown(67) => {
                self.extra_modes.backarrow_is_bs = true;
            }
            PrivateMode::Unknown(1036 | 1039) => {
                self.extra_modes.alt_sends_esc = true;
            }
            _ => {
                if matches!(
                    mode,
                    PrivateMode::Named(
                        ansi::NamedPrivateMode::ReportMouseClicks
                            | ansi::NamedPrivateMode::ReportCellMouseMotion
                            | ansi::NamedPrivateMode::ReportAllMouseMotion
                    )
                ) {
                    // Mouse reporting modes are mutually exclusive.
                    self.extra_modes.x10_mouse = false;
                }
                self.term.set_private_mode(mode);
            }
        }
    }

    fn unset_private_mode(&mut self, mode: PrivateMode) {
        match mode {
            PrivateMode::Named(ansi::NamedPrivateMode::ColumnMode) => {
                if !self.extra_modes.allow_deccolm {
                    self.extra_modes.column_mode_132 = false;
                    return;
                }
                self.extra_modes.column_mode_132 = false;
                self.scroll_region = (0, self.term.screen_lines());
                self.term.unset_private_mode(mode);
            }
            PrivateMode::Unknown(5) => {
                self.extra_modes.reverse_colors = false;
            }
            PrivateMode::Unknown(9) => {
                self.extra_modes.x10_mouse = false;
            }
            PrivateMode::Unknown(40) => {
                self.extra_modes.allow_deccolm = false;
            }
            PrivateMode::Unknown(47 | 1047) => {
                if self.term.mode().contains(TermMode::ALT_SCREEN) {
                    self.term.swap_alt();
                }
            }
            PrivateMode::Unknown(67) => {
                self.extra_modes.backarrow_is_bs = false;
            }
            PrivateMode::Unknown(1036 | 1039) => {
                self.extra_modes.alt_sends_esc = false;
            }
            _ => self.term.unset_private_mode(mode),
        }
    }

    fn report_private_mode(&mut self, mode: PrivateMode) {
        let custom_state = match mode {
            PrivateMode::Named(ansi::NamedPrivateMode::ColumnMode) => {
                Some((3u16, self.extra_modes.allow_deccolm && self.extra_modes.column_mode_132))
            }
            PrivateMode::Unknown(5) => Some((5u16, self.extra_modes.reverse_colors)),
            PrivateMode::Unknown(9) => Some((9u16, self.extra_modes.x10_mouse)),
            PrivateMode::Unknown(40) => Some((40u16, self.extra_modes.allow_deccolm)),
            PrivateMode::Unknown(47) => {
                Some((47u16, self.term.mode().contains(TermMode::ALT_SCREEN)))
            }
            PrivateMode::Unknown(67) => Some((67u16, self.extra_modes.backarrow_is_bs)),
            PrivateMode::Unknown(1036) => Some((1036u16, self.extra_modes.alt_sends_esc)),
            PrivateMode::Unknown(1039) => Some((1039u16, self.extra_modes.alt_sends_esc)),
            PrivateMode::Unknown(1047) => {
                Some((1047u16, self.term.mode().contains(TermMode::ALT_SCREEN)))
            }
            _ => None,
        };
        if let Some((num, set)) = custom_state {
            let code = if set { 1 } else { 2 };
            self.events.send_event(Event::PtyWrite(format!("\x1b[?{num};{code}$y")));
        } else {
            self.term.report_private_mode(mode);
        }
    }

    fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>) {
        let screen_lines = self.term.screen_lines();
        let bottom_val = bottom.unwrap_or(screen_lines);
        if top < bottom_val && top >= 1 {
            let start = (top - 1).min(screen_lines);
            let end = bottom_val.min(screen_lines);
            self.scroll_region = (start, end);
        }
        self.term.set_scrolling_region(top, bottom);
    }

    fn set_keypad_application_mode(&mut self) {
        self.term.set_keypad_application_mode();
    }

    fn unset_keypad_application_mode(&mut self) {
        self.term.unset_keypad_application_mode();
    }

    fn set_active_charset(&mut self, index: CharsetIndex) {
        self.active_charset = index;
        self.term.set_active_charset(index);
    }

    fn configure_charset(&mut self, index: CharsetIndex, charset: StandardCharset) {
        self.term.configure_charset(index, charset);
    }

    fn set_color(&mut self, index: usize, color: VteRgb) {
        self.term.set_color(index, color);
    }

    fn dynamic_color_sequence(&mut self, prefix: String, index: usize, terminator: &str) {
        self.term.dynamic_color_sequence(prefix, index, terminator);
    }

    fn reset_color(&mut self, index: usize) {
        self.term.reset_color(index);
    }

    fn clipboard_store(&mut self, clipboard: u8, base64: &[u8]) {
        self.term.clipboard_store(clipboard, base64);
    }

    fn clipboard_load(&mut self, clipboard: u8, terminator: &str) {
        self.term.clipboard_load(clipboard, terminator);
    }

    fn decaln(&mut self) {
        let rows = self.term.screen_lines();
        self.scroll_region = (0, rows);
        self.term.decaln();
    }

    fn push_title(&mut self) {
        if self.title_stack.len() >= 4096 {
            self.title_stack.remove(0);
        }
        self.title_stack.push(self.title.clone());
        self.term.push_title();
    }

    fn pop_title(&mut self) {
        if let Some(popped) = self.title_stack.pop() {
            self.title = popped;
        }
        self.term.pop_title();
    }

    fn text_area_size_pixels(&mut self) {
        self.term.text_area_size_pixels();
    }

    fn text_area_size_chars(&mut self) {
        self.term.text_area_size_chars();
    }

    fn set_hyperlink(&mut self, hyperlink: Option<VteHyperlink>) {
        self.term.set_hyperlink(hyperlink);
    }

    fn report_keyboard_mode(&mut self) {
        self.term.report_keyboard_mode();
    }

    fn push_keyboard_mode(&mut self, mode: KeyboardModes) {
        self.term.push_keyboard_mode(mode);
    }

    fn pop_keyboard_modes(&mut self, to_pop: u16) {
        self.term.pop_keyboard_modes(to_pop);
    }

    fn set_keyboard_mode(&mut self, mode: KeyboardModes, behavior: KeyboardModesApplyBehavior) {
        self.term.set_keyboard_mode(mode, behavior);
    }

    fn set_modify_other_keys(&mut self, mode: ModifyOtherKeys) {
        self.modify_other_keys = match mode {
            ModifyOtherKeys::Reset => 0,
            ModifyOtherKeys::EnableExceptWellDefined => 1,
            ModifyOtherKeys::EnableAll => 2,
        };
    }

    fn report_modify_other_keys(&mut self) {
        self.events.send_event(Event::PtyWrite(format!("\x1b[>4;{}m", self.modify_other_keys)));
    }

    fn set_scp(&mut self, char_path: ScpCharPath, update_mode: ScpUpdateMode) {
        self.term.set_scp(char_path, update_mode);
    }
}

/// Streaming byte scanner for `OSC 7` (`\x1b]7;<payload>(\x07|\x1b\\)`),
/// fixing the upstream `libghostty-vt` `.report_pwd => {}` bug and decoding
/// `file://<host>/<percent-encoded-path>` URIs into real filesystem paths.
#[derive(Default)]
struct Osc7Scanner {
    state: Osc7State,
    buf: Vec<u8>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Osc7State {
    #[default]
    Ground,
    Esc,
    OscCode,
    Payload,
    PayloadEsc,
    IgnoreOsc,
    IgnoreOscEsc,
}

const MAX_OSC7_PAYLOAD: usize = 8192;

impl Osc7Scanner {
    fn feed(&mut self, bytes: &[u8], pwd_out: &mut Option<String>) {
        for &b in bytes {
            match self.state {
                Osc7State::Ground => {
                    if b == 0x1b {
                        self.state = Osc7State::Esc;
                    }
                }
                Osc7State::Esc => {
                    if b == b']' {
                        self.buf.clear();
                        self.state = Osc7State::OscCode;
                    } else if b == 0x1b {
                        self.state = Osc7State::Esc;
                    } else {
                        self.state = Osc7State::Ground;
                    }
                }
                Osc7State::OscCode => match b {
                    b'0'..=b'9' => {
                        if self.buf.len() < 8 {
                            self.buf.push(b);
                        } else {
                            self.state = Osc7State::IgnoreOsc;
                        }
                    }
                    b';' => {
                        if self.buf.as_slice() == b"7" {
                            self.buf.clear();
                            self.state = Osc7State::Payload;
                        } else {
                            self.buf.clear();
                            self.state = Osc7State::IgnoreOsc;
                        }
                    }
                    0x07 => {
                        if self.buf.as_slice() == b"7" {
                            *pwd_out = None;
                        }
                        self.buf.clear();
                        self.state = Osc7State::Ground;
                    }
                    0x1b => {
                        self.buf.clear();
                        self.state = Osc7State::IgnoreOscEsc;
                    }
                    _ => {
                        self.buf.clear();
                        self.state = Osc7State::IgnoreOsc;
                    }
                },
                Osc7State::Payload => match b {
                    0x07 => {
                        self.finish_payload(pwd_out);
                        self.state = Osc7State::Ground;
                    }
                    0x1b => {
                        self.state = Osc7State::PayloadEsc;
                    }
                    0x18 | 0x1a => {
                        self.buf.clear();
                        self.state = Osc7State::Ground;
                    }
                    _ => {
                        if self.buf.len() < MAX_OSC7_PAYLOAD {
                            self.buf.push(b);
                        } else {
                            self.buf.clear();
                            self.state = Osc7State::IgnoreOsc;
                        }
                    }
                },
                Osc7State::PayloadEsc => {
                    if b == b'\\' {
                        self.finish_payload(pwd_out);
                        self.state = Osc7State::Ground;
                    } else if b == b']' {
                        self.buf.clear();
                        self.state = Osc7State::OscCode;
                    } else {
                        self.buf.clear();
                        self.state = Osc7State::Ground;
                    }
                }
                Osc7State::IgnoreOsc => match b {
                    0x07 | 0x18 | 0x1a => self.state = Osc7State::Ground,
                    0x1b => self.state = Osc7State::IgnoreOscEsc,
                    _ => {}
                },
                Osc7State::IgnoreOscEsc => match b {
                    b'\\' => self.state = Osc7State::Ground,
                    b']' => {
                        self.buf.clear();
                        self.state = Osc7State::OscCode;
                    }
                    0x1b => self.state = Osc7State::IgnoreOscEsc,
                    _ => self.state = Osc7State::Ground,
                },
            }
        }
    }

    fn finish_payload(&mut self, pwd_out: &mut Option<String>) {
        let raw = String::from_utf8_lossy(&self.buf);
        if raw.is_empty() {
            *pwd_out = None;
        } else if let Some(decoded) = decode_osc7_pwd(&raw) {
            *pwd_out = Some(decoded);
        }
        self.buf.clear();
    }
}

fn decode_osc7_pwd(raw: &str) -> Option<String> {
    if let Some(rest) =
        raw.strip_prefix("file://").or_else(|| raw.strip_prefix("kitty-shell-cwd://"))
    {
        let slash = rest.find('/')?;
        let decoded = percent_decode(&rest[slash..]);
        return Some(normalize_file_uri_path(&decoded));
    }
    if raw.starts_with('/')
        || (raw.len() >= 2 && raw.as_bytes()[0].is_ascii_alphabetic() && raw.as_bytes()[1] == b':')
    {
        return Some(raw.to_string());
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode_path_for_osc7(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 8);
    if !path.starts_with('/') {
        // Windows `C:/...` -> `file:///C:/...`
        out.push('/');
    }
    for &b in path.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if unreserved {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn normalize_file_uri_path(decoded: &str) -> String {
    let b = decoded.as_bytes();
    // `file:///C:/Users/...` -> `C:/Users/...`
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        decoded[1..].to_string()
    } else {
        decoded.to_string()
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// A terminal instance: pure-Rust VT parser plus full screen/scrollback state.
///
/// ## Compatibility & Query-Response Policy
///
/// ### `DECCOLM` (`?3h`/`?3l`) and DEC mode `40` (`?40h`/`?40l`)
/// - `DECCOLM` is gated on DEC mode `40` (`ExtraModes::allow_deccolm`, default
///   `false`). When mode `40` is unset, `?3h`/`?3l` are complete no-ops
///   preserving grid contents, scroll region, and cursor position.
/// - When mode `40` is set, `?3h`/`?3l` clear the grid, reset the scroll region
///   to full screen height, and home the cursor to `(0, 0)` **without**
///   unilaterally resizing `logical_cols` out of sync with `Mux`/PTY geometry.
///
/// ### `DECLRMM` (`?69`) and `DECSLRM` (`CSI Pl ; Pr s`)
/// Intentionally unsupported (`alacritty_terminal::Term` supports vertical
/// `DECSTBM` scroll regions only, and `vte::ansi::Processor` dispatches `CSI s`
/// unconditionally to `save_cursor_position` / `SCOSC`):
/// - `DECRPM ?69$p` reports `\x1b[?69;0$y` (`not_recognized`).
/// - `?69h`/`?69l` remain `Unknown(69)` no-ops (`mode(69, false) == false`).
/// - `CSI s` maps to `SCOSC` (save cursor).
/// - [`Terminal::vt_replay`] emits vertical `DECSTBM` (`CSI Pt ; Pb r`) only.
///
/// ### Query-Response Table
/// | Sequence | Policy | Notes |
/// |---|---|---|
/// | `DA1` (`CSI c` / `CSI 0 c` / `ESC Z`) | Reply `\x1b[?6c` | VT102 identity via `Term::identify_terminal(None)` |
/// | `DA2` (`CSI > c` / `CSI > 0 c`) | Reply `\x1b[>0;<ver>;1c` | Secondary DA via `Term::identify_terminal(Some('>'))` |
/// | `DA3` (`CSI = c` / `CSI = 0 c`) | No reply | Dropped by `Term::identify_terminal` |
/// | `XTVERSION` (`CSI > q` / `CSI > 0 q`) | No reply | Ignored by `vte::ansi::Processor`; panes use `TERM=xterm-256color` |
/// | Kitty APC graphics (`\x1b_G...\x1b\\`) | No reply | Consumed by `vte::Parser`; `mux-vt` has no in-pane image store |
/// | `OSC 52` store (`\x1b]52;c;<b64>\x07`) & query (`\x1b]52;c;?\x07`) | Store forwarded via `on_clipboard_store`; no PTY reply / denied load | `alacritty_terminal` defaults to `Osc52::OnlyCopy`; store forwards write-only text while `?` query stays denied |
pub struct Terminal {
    pub(crate) handler: HandlerWrapper,
    processor: Processor<StdSyncHandler>,
    osc7: Osc7Scanner,
    pwd: Option<String>,
    logical_cols: u16,
    logical_rows: u16,
    cell_width_px: u16,
    cell_height_px: u16,
    pub(crate) host_default_fg: Option<Rgb>,
    pub(crate) host_default_bg: Option<Rgb>,
    callbacks: Callbacks,
}

impl Terminal {
    pub fn new(cols: u16, rows: u16, max_scrollback: usize, callbacks: Callbacks) -> Result<Self> {
        let logical_cols = cols.max(1);
        let logical_rows = rows.max(1);
        let internal_cols = (logical_cols as usize).max(MIN_COLUMNS);
        let internal_rows = logical_rows as usize;
        Ok(Self {
            handler: HandlerWrapper::new(internal_cols, internal_rows, max_scrollback),
            processor: Processor::new(),
            osc7: Osc7Scanner::default(),
            pwd: None,
            logical_cols,
            logical_rows,
            cell_width_px: 8,
            cell_height_px: 16,
            host_default_fg: None,
            host_default_bg: None,
            callbacks,
        })
    }

    pub(crate) fn flush_expired_sync(&mut self) {
        if let Some(deadline) = self.processor.sync_timeout().sync_timeout() {
            if Instant::now() >= deadline {
                self.processor.stop_sync(&mut self.handler);
                self.drain_events();
            }
        }
    }

    fn drain_events(&mut self) {
        let events = self.handler.events.drain();
        for event in events {
            match event {
                Event::PtyWrite(text) => {
                    if let Some(cb) = self.callbacks.on_pty_write.as_mut() {
                        cb(text.as_bytes());
                    }
                }
                Event::Title(_) | Event::ResetTitle => {
                    if let Some(cb) = self.callbacks.on_title_changed.as_mut() {
                        cb();
                    }
                }
                Event::Bell => {
                    if let Some(cb) = self.callbacks.on_bell.as_mut() {
                        cb();
                    }
                }
                Event::ColorRequest(index, formatter) => {
                    let resolved: Option<Rgb> = match index {
                        0..=255 => Some(
                            self.handler
                                .term
                                .colors()[index]
                                .map(Rgb::from)
                                .unwrap_or_else(|| default_palette_256()[index]),
                        ),
                        x if x == NamedColor::Foreground as usize => self
                            .handler
                            .term
                            .colors()[x]
                            .map(Rgb::from)
                            .or(self.host_default_fg),
                        x if x == NamedColor::Background as usize => self
                            .handler
                            .term
                            .colors()[x]
                            .map(Rgb::from)
                            .or(self.host_default_bg),
                        x if x == NamedColor::Cursor as usize => self
                            .handler
                            .term
                            .colors()[x]
                            .map(Rgb::from)
                            .or(self.host_default_fg),
                        _ => self.handler.term.colors()[index].map(Rgb::from),
                    };
                    if let Some(rgb) = resolved {
                        let reply = formatter(rgb.into());
                        if let Some(cb) = self.callbacks.on_pty_write.as_mut() {
                            cb(reply.as_bytes());
                        }
                    }
                }
                Event::TextAreaSizeRequest(formatter) => {
                    let ws = WindowSize {
                        num_lines: self.logical_rows,
                        num_cols: self.logical_cols,
                        cell_width: self.cell_width_px,
                        cell_height: self.cell_height_px,
                    };
                    let reply = formatter(ws);
                    if let Some(cb) = self.callbacks.on_pty_write.as_mut() {
                        cb(reply.as_bytes());
                    }
                }
                Event::ClipboardStore(_, text) => {
                    if !text.is_empty() && text.len() <= MAX_OSC52_BYTES {
                        if let Some(cb) = self.callbacks.on_clipboard_store.as_mut() {
                            cb(&text);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Feed VT-encoded bytes (pty output) into the terminal.
    pub fn vt_write(&mut self, data: &[u8]) {
        self.flush_expired_sync();
        if data.is_empty() {
            return;
        }
        self.osc7.feed(data, &mut self.pwd);
        self.processor.advance(&mut self.handler, data);
        self.drain_events();
    }

    /// Set host-provided default foreground/background colors.
    ///
    /// `None` leaves that channel unchanged.
    pub fn set_default_colors(&mut self, fg: Option<Rgb>, bg: Option<Rgb>) {
        if let Some(fg) = fg {
            self.host_default_fg = Some(fg);
        }
        if let Some(bg) = bg {
            self.host_default_bg = Some(bg);
        }
    }

    pub fn resize(
        &mut self,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<()> {
        let logical_cols = cols.max(1);
        let logical_rows = rows.max(1);
        self.logical_cols = logical_cols;
        self.logical_rows = logical_rows;
        self.cell_width_px = cell_width_px.min(u16::MAX as u32) as u16;
        self.cell_height_px = cell_height_px.min(u16::MAX as u32) as u16;
        let internal_cols = (logical_cols as usize).max(MIN_COLUMNS);
        let internal_rows = logical_rows as usize;
        self.handler.resize(internal_cols, internal_rows);
        let _ = self.handler.events.drain();
        Ok(())
    }

    pub fn cols(&self) -> u16 {
        self.logical_cols
    }

    pub fn rows(&self) -> u16 {
        self.logical_rows
    }

    pub fn active_screen(&self) -> Screen {
        if self.handler.term.mode().contains(TermMode::ALT_SCREEN) {
            Screen::Alternate
        } else {
            Screen::Primary
        }
    }

    /// Whether any mouse tracking mode is enabled by the application.
    pub fn mouse_tracking(&self) -> bool {
        self.handler.extra_modes.x10_mouse
            || self.handler.term.mode().intersects(TermMode::MOUSE_MODE)
    }

    /// Whether the application consumes wheel events itself via DEC
    /// button-event (1002) or any-event (1003) mouse tracking.
    ///
    /// Those are the only two mouse modes that report wheel motion;
    /// click-only tracking (X10 mode 9 and normal mode 1000) leaves wheel
    /// events to the terminal host, so an alternate-scroll fallback still
    /// applies for them. Use this (not [`Self::mouse_tracking`]) when
    /// deciding whether a wheel event should be translated to arrows.
    pub fn mouse_wheel_tracking(&self) -> bool {
        self.mode(1002, false) || self.mode(1003, false)
    }

    /// Encode a mouse wheel event as a terminal escape sequence using the
    /// app's current mouse reporting format. Returns `None` when mouse
    /// reporting is not active (the caller should fall back to arrow keys
    /// or scrollback in that case).
    ///
    /// `down` = wheel down (button 5), `!down` = wheel up (button 4).
    /// `col` / `row` are 0-indexed cell coordinates where the wheel
    /// event occurred.
    pub fn encode_mouse_wheel(&self, down: bool, col: u16, row: u16) -> Option<Vec<u8>> {
        if !self.mouse_tracking() {
            return None;
        }

        let button_code: u8 = if down { 65 } else { 64 };
        let col1 = col.saturating_add(1) as u32;
        let row1 = row.saturating_add(1) as u32;

        if self.mode(1006, false) {
            Some(format!("\x1b[<{button_code};{col1};{row1}M").into_bytes())
        } else {
            let col_byte = col1.min(223) as u8;
            let row_byte = row1.min(223) as u8;
            Some(vec![0x1b, b'[', b'M', 32 + button_code, 32 + col_byte, 32 + row_byte])
        }
    }

    /// Number of scrollback rows above the viewport.
    pub fn scrollback_rows(&self) -> usize {
        self.handler.term.history_size()
    }

    /// Terminal title as set by OSC 0/2, if any.
    pub fn title(&self) -> Option<String> {
        self.handler.title.as_deref().filter(|s| !s.is_empty()).map(str::to_owned)
    }

    /// Working directory reported via OSC 7, if any.
    pub fn pwd(&self) -> Option<String> {
        self.pwd.clone()
    }

    /// Query a terminal mode (DEC private when `ansi` is false).
    pub fn mode(&self, mode: u16, ansi: bool) -> bool {
        let tm = *self.handler.term.mode();
        if ansi {
            return match mode {
                4 => tm.contains(TermMode::INSERT),
                20 => tm.contains(TermMode::LINE_FEED_NEW_LINE),
                _ => false,
            };
        }
        match mode {
            1 => tm.contains(TermMode::APP_CURSOR),
            3 => self.handler.extra_modes.allow_deccolm && self.handler.extra_modes.column_mode_132,
            5 => self.handler.extra_modes.reverse_colors,
            6 => tm.contains(TermMode::ORIGIN),
            7 => tm.contains(TermMode::LINE_WRAP),
            9 => self.handler.extra_modes.x10_mouse,
            12 => self.handler.term.cursor_style().blinking,
            25 => tm.contains(TermMode::SHOW_CURSOR),
            40 => self.handler.extra_modes.allow_deccolm,
            47 | 1047 | 1049 => tm.contains(TermMode::ALT_SCREEN),
            66 => tm.contains(TermMode::APP_KEYPAD),
            67 => self.handler.extra_modes.backarrow_is_bs,
            1000 => tm.contains(TermMode::MOUSE_REPORT_CLICK),
            1002 => tm.contains(TermMode::MOUSE_DRAG),
            1003 => tm.contains(TermMode::MOUSE_MOTION),
            1004 => tm.contains(TermMode::FOCUS_IN_OUT),
            1005 => tm.contains(TermMode::UTF8_MOUSE),
            1006 => tm.contains(TermMode::SGR_MOUSE),
            1007 => tm.contains(TermMode::ALTERNATE_SCROLL),
            1036 | 1039 => self.handler.extra_modes.alt_sends_esc,
            1042 => tm.contains(TermMode::URGENCY_HINTS),
            2004 => tm.contains(TermMode::BRACKETED_PASTE),
            2026 => self.processor.sync_timeout().sync_timeout().is_some(),
            _ => false,
        }
    }

    pub(crate) fn keyboard_state(&self) -> KeyboardState {
        let tm = *self.handler.term.mode();
        let mut kitty = KeyboardModes::NO_MODE;
        if tm.contains(TermMode::DISAMBIGUATE_ESC_CODES) {
            kitty |= KeyboardModes::DISAMBIGUATE_ESC_CODES;
        }
        if tm.contains(TermMode::REPORT_EVENT_TYPES) {
            kitty |= KeyboardModes::REPORT_EVENT_TYPES;
        }
        if tm.contains(TermMode::REPORT_ALTERNATE_KEYS) {
            kitty |= KeyboardModes::REPORT_ALTERNATE_KEYS;
        }
        if tm.contains(TermMode::REPORT_ALL_KEYS_AS_ESC) {
            kitty |= KeyboardModes::REPORT_ALL_KEYS_AS_ESC;
        }
        if tm.contains(TermMode::REPORT_ASSOCIATED_TEXT) {
            kitty |= KeyboardModes::REPORT_ASSOCIATED_TEXT;
        }
        KeyboardState {
            app_cursor: tm.contains(TermMode::APP_CURSOR),
            backarrow_is_bs: self.handler.extra_modes.backarrow_is_bs,
            alt_sends_esc: self.handler.extra_modes.alt_sends_esc,
            linefeed_newline: tm.contains(TermMode::LINE_FEED_NEW_LINE),
            modify_other_keys: self.handler.modify_other_keys,
            kitty_flags: kitty,
        }
    }

    pub fn scroll_delta(&mut self, delta: isize) {
        if delta == 0 {
            return;
        }
        let scroll_lines = (-delta).clamp(i32::MIN as isize, i32::MAX as isize) as i32;
        self.handler.term.scroll_display(Scroll::Delta(scroll_lines));
    }

    pub fn scroll_to_bottom(&mut self) {
        self.handler.term.scroll_display(Scroll::Bottom);
    }

    /// Scrollbar geometry for the current viewport.
    pub fn scrollbar(&self) -> Option<Scrollbar> {
        let len = self.logical_rows as u64;
        if len == 0 {
            return None;
        }
        let history = self.handler.term.history_size() as u64;
        let display_offset = (self.handler.term.grid().display_offset() as u64).min(history);
        let total = history + len;
        let offset = history - display_offset;
        Some(Scrollbar { total, offset, len })
    }

    /// Plain text of a selection range given in viewport coordinates
    /// (inclusive). Returns `None` when either endpoint is out of bounds.
    pub fn selection_text(&mut self, start: (u16, u16), end: (u16, u16)) -> Option<String> {
        self.flush_expired_sync();
        if start.0 >= self.logical_cols
            || end.0 >= self.logical_cols
            || start.1 >= self.logical_rows
            || end.1 >= self.logical_rows
        {
            return None;
        }
        if (end.1, end.0) < (start.1, start.0) {
            return None;
        }
        let display_offset = self.handler.term.grid().display_offset() as i32;
        let start_line = Line(start.1 as i32 - display_offset);
        let end_line = Line(end.1 as i32 - display_offset);
        Some(self.extract_range(
            (start_line, start.0 as usize),
            (end_line, end.0 as usize),
            true,
            false,
        ))
    }

    /// Plain text of a selection range given in absolute screen
    /// coordinates (scrollbar offset + viewport row), inclusive.
    /// Clamps the end row when scrollback has trimmed rows after the
    /// selection was captured.
    pub fn selection_text_absolute(
        &mut self,
        start: (u16, u64),
        end: (u16, u64),
    ) -> Option<String> {
        self.flush_expired_sync();
        if start.0 >= self.logical_cols || end.0 >= self.logical_cols {
            return None;
        }
        let sb = self.scrollbar()?;
        let last_row = sb.total.checked_sub(1)?;
        if start.1 > last_row {
            return None;
        }
        let end = (end.0, end.1.min(last_row));
        if (end.1, end.0) < (start.1, start.0) {
            return None;
        }
        let history = self.handler.term.history_size() as i64;
        let start_line = Line((start.1 as i64 - history) as i32);
        let end_line = Line((end.1 as i64 - history) as i32);
        Some(self.extract_range(
            (start_line, start.0 as usize),
            (end_line, end.0 as usize),
            true,
            false,
        ))
    }

    /// Plain-text dump of the active screen buffer (scrollback + viewport),
    /// with trailing spaces on each row trimmed and trailing blank rows at
    /// the bottom omitted.
    pub fn plain_text(&mut self) -> Result<String> {
        self.flush_expired_sync();
        let history = self.handler.term.history_size() as i32;
        let last_line = self.logical_rows as i32 - 1;
        let last_col = self.logical_cols.saturating_sub(1) as usize;
        Ok(self.extract_range((Line(-history), 0), (Line(last_line), last_col), false, true))
    }

    /// Plain-text dump of the active screen buffer with soft line-wraps
    /// undone (`unwrap: true`).
    pub fn plain_text_unwrapped(&mut self) -> Result<String> {
        self.flush_expired_sync();
        let history = self.handler.term.history_size() as i32;
        let last_line = self.logical_rows as i32 - 1;
        let last_col = self.logical_cols.saturating_sub(1) as usize;
        Ok(self.extract_range((Line(-history), 0), (Line(last_line), last_col), true, true))
    }

    /// Plain text of the VIEWPORT rows only (issue #75's `--source visible`).
    /// `unwrap: true` re-joins soft-wrapped rows.
    pub fn plain_text_viewport(&mut self, unwrap: bool) -> Result<String> {
        self.flush_expired_sync();
        let display_offset = self.handler.term.grid().display_offset() as i32;
        let start_line = Line(-display_offset);
        let end_line = Line(self.logical_rows as i32 - 1 - display_offset);
        let last_col = self.logical_cols.saturating_sub(1) as usize;
        Ok(self.extract_range((start_line, 0), (end_line, last_col), unwrap, true))
    }

    /// Plain text of the last `lines` rows of the screen, SCROLLBACK
    /// included (issue #75's `--source recent`).
    pub fn plain_text_recent(&mut self, lines: usize, unwrap: bool) -> Result<String> {
        self.flush_expired_sync();
        if let Some(sb) = self.scrollbar() {
            if sb.len <= sb.total && sb.total > 0 {
                let span = (lines.max(sb.len as usize) as u64).min(sb.total);
                let start = sb.total - span;
                let history = self.handler.term.history_size() as i64;
                let start_line = Line((start as i64 - history) as i32);
                let end_line = Line(((sb.total - 1) as i64 - history) as i32);
                let last_col = self.logical_cols.saturating_sub(1) as usize;
                return Ok(self.extract_range((start_line, 0), (end_line, last_col), unwrap, true));
            }
        }
        if unwrap {
            self.plain_text_unwrapped()
        } else {
            self.plain_text()
        }
    }

    fn extract_range(
        &self,
        start: (Line, usize),
        end: (Line, usize),
        unwrap: bool,
        omit_trailing_blank_lines: bool,
    ) -> String {
        let grid = self.handler.term.grid();
        let cols = self.logical_cols as usize;
        if cols == 0 || start.0 > end.0 {
            return String::new();
        }

        let mut logical_lines: Vec<String> = Vec::new();
        let mut current = String::new();

        for line_idx in start.0 .0..=end.0 .0 {
            let line = Line(line_idx);
            let row = &grid[line];
            let mut c0 = if line == start.0 { start.1 } else { 0 };
            let c1 = if line == end.0 { end.1.min(cols - 1) } else { cols - 1 };

            if c0 < cols && row[Column(c0)].flags.contains(Flags::WIDE_CHAR_SPACER) && c0 > 0 {
                c0 -= 1;
            }

            let row_wrapped = unwrap
                && line < end.0
                && c1 + 1 == cols
                && (row[Column(cols - 1)].flags.contains(Flags::WRAPLINE)
                    || (cols >= 2
                        && row[Column(cols - 1)].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
                        && row[Column(cols - 2)].flags.contains(Flags::WRAPLINE)));

            // Measure row content up to `c1 + 1`; for non-wrapped lines we trim
            // trailing whitespace, while for soft-wrapped lines we retain all
            // columns up to the wrap boundary so spaces across a wrap survive.
            let limit = if row_wrapped {
                c1 + 1
            } else {
                row.line_length().0.min(c1 + 1)
            };

            let mut tab_mode = false;
            let mut seg = String::new();
            if c0 < limit {
                for col in c0..limit {
                    let cell = &row[Column(col)];
                    if tab_mode {
                        if self.handler.tabs.get(col).copied().unwrap_or(false) || cell.c != ' ' {
                            tab_mode = false;
                        } else {
                            continue;
                        }
                    }
                    if cell.c == '\t' {
                        tab_mode = true;
                    }
                    if !cell
                        .flags
                        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                    {
                        seg.push(cell.c);
                        if let Some(zw) = cell.zerowidth() {
                            for &ch in zw {
                                seg.push(ch);
                            }
                        }
                    }
                }
            }

            // If selection ends on a LEADING_WIDE_CHAR_SPACER at the end of `end.0`,
            // include the wrapped wide glyph from column 0 of the next line.
            if line == end.0
                && c1 + 1 == cols
                && row[Column(cols - 1)].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
                && (line_idx as usize) < self.logical_rows as usize - 1
            {
                let next_cell = &grid[Line(line_idx + 1)][Column(0)];
                seg.push(next_cell.c);
            }

            if row_wrapped {
                current.push_str(&seg);
            } else {
                current.push_str(&seg);
                let trimmed = current.trim_end_matches(' ').to_string();
                logical_lines.push(trimmed);
                current.clear();
            }
        }

        if omit_trailing_blank_lines {
            while logical_lines.last().is_some_and(|l| l.is_empty()) {
                logical_lines.pop();
            }
        }

        logical_lines.join("\n")
    }

    /// VT-sequence replay of the terminal's current state: feeding the
    /// returned bytes into a fresh terminal of the same size reproduces
    /// the screen contents, styles, cursor, modes, palette, keyboard
    /// state, charsets, and tabstops. This is the attach primitive: a new
    /// frontend replays this, then follows the live pty stream.
    ///
    /// Non-mutating (`&self`): when DEC `?2026` synchronized update mode is
    /// active, this serializes the committed pre-sync grid without ending or
    /// flushing the live terminal's sync buffer, and omits `\x1b[?2026h` so
    /// one-shot replay consumers are not stalled awaiting ESU.
    pub fn vt_replay(&self) -> Result<Vec<u8>> {
        let cols = self.logical_cols as usize;
        let screen_lines = self.logical_rows as usize;
        let history = self.handler.term.history_size();
        let total_rows = history + screen_lines;

        let mut out = Vec::with_capacity(total_rows * (cols + 8) + 256);

        // 1. Ensure predictable emission modes: SGR reset, line-wrap ON,
        //    insert OFF, LNM OFF, origin OFF, full scroll region, G0 ASCII, home.
        out.extend_from_slice(b"\x1b[0m\x1b[?7h\x1b[4l\x1b[20l\x1b[?6l\x1b[r\x0f\x1b(B\x1b[H");

        // 2. Palette & dynamic color overrides (OSC 4 / 10 / 11 / 12).
        let colors = self.handler.term.colors();
        for idx in 0..256 {
            if let Some(rgb) = colors[idx] {
                let _ = write!(
                    IoFmt(&mut out),
                    "\x1b]4;{idx};rgb:{:02x}/{:02x}/{:02x}\x1b\\",
                    rgb.r,
                    rgb.g,
                    rgb.b
                );
            }
        }
        if let Some(rgb) = colors[NamedColor::Foreground] {
            let _ = write!(
                IoFmt(&mut out),
                "\x1b]10;rgb:{:02x}/{:02x}/{:02x}\x1b\\",
                rgb.r,
                rgb.g,
                rgb.b
            );
        }
        if let Some(rgb) = colors[NamedColor::Background] {
            let _ = write!(
                IoFmt(&mut out),
                "\x1b]11;rgb:{:02x}/{:02x}/{:02x}\x1b\\",
                rgb.r,
                rgb.g,
                rgb.b
            );
        }
        if let Some(rgb) = colors[NamedColor::Cursor] {
            let _ = write!(
                IoFmt(&mut out),
                "\x1b]12;rgb:{:02x}/{:02x}/{:02x}\x1b\\",
                rgb.r,
                rgb.g,
                rgb.b
            );
        }

        // 3. Window title (OSC 2) and working directory (OSC 7).
        if let Some(title) = self.title() {
            let clean: String =
                title.chars().filter(|&c| c != '\x07' && c != '\x1b' && !c.is_control()).collect();
            let _ = write!(IoFmt(&mut out), "\x1b]2;{clean}\x1b\\");
        }
        if let Some(pwd) = &self.pwd {
            let encoded = percent_encode_path_for_osc7(pwd);
            let _ = write!(IoFmt(&mut out), "\x1b]7;file://{encoded}\x1b\\");
        }

        // 4. Switch to alternate screen before painting if currently in alt screen,
        //    and apply DEC `?40h` / `?3h` (`DECCOLM`) BEFORE Step 5 row painting
        //    and Step 7 `DECSTBM`, because `Term::deccolm()` clears the grid and
        //    resets the scroll region.
        let is_alt = self.handler.term.mode().contains(TermMode::ALT_SCREEN);
        if is_alt {
            out.extend_from_slice(b"\x1b[?1049h\x1b[H");
        }
        if self.handler.extra_modes.allow_deccolm {
            out.extend_from_slice(b"\x1b[?40h");
            if self.handler.extra_modes.column_mode_132 {
                out.extend_from_slice(b"\x1b[?3h");
            }
        }

        // 5. Emit all rows (`-history .. screen_lines`), preserving scrollback
        //    depth, soft wraps, wide spacers, SGR styles, hyperlinks, and
        //    background-colored erased runs.
        let grid = self.handler.term.grid();
        let mut cur_style = ReplayStyle::default();
        let mut cur_hyperlink: Option<(String, String)> = None;
        let mut prev_row_soft_wrapped = false;

        for idx in 0..total_rows {
            let line = Line(idx as i32 - history as i32);
            let row = &grid[line];

            // Determine if a uniform trailing unwritten/erased suffix exists from
            // `written_end..cols`.
            let mut trailing_bg = row[Column(cols - 1)].bg;
            let mut written_end = cols;
            while written_end > 0 {
                let cell = &row[Column(written_end - 1)];
                if is_unwritten_blank(cell) && cell.bg == trailing_bg {
                    written_end -= 1;
                } else {
                    break;
                }
            }
            if written_end == cols {
                trailing_bg = Color::Named(NamedColor::Background);
            }

            let row_has_leading_wide_spacer = cols >= 2
                && row[Column(cols - 1)].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER);
            let row_soft_wraps = idx + 1 < total_rows
                && cols >= 2
                && (row[Column(cols - 1)].flags.contains(Flags::WRAPLINE)
                    || (row_has_leading_wide_spacer
                        && row[Column(cols - 2)].flags.contains(Flags::WRAPLINE)));

            // If the previous row ended with `input_needs_wrap` (`WRAPLINE`) and
            // was NOT a `LEADING_WIDE_CHAR_SPACER` (whose wide char at col 0 of
            // this row naturally wraps it), ensure col 0 triggers `wrapline()`.
            if prev_row_soft_wrapped {
                let first_cell_triggers_input =
                    written_end > 0 && !is_unwritten_blank(&row[Column(0)]);
                if !first_cell_triggers_input {
                    // Emit dummy space to trigger `wrapline()` onto `(this_row, 0)`,
                    // then step back and `ECH 1` with `row[0].bg` to leave col 0
                    // unwritten (`extra == None`).
                    emit_hyperlink(&mut out, &mut cur_hyperlink, None);
                    let erase_style = ReplayStyle {
                        bg: row[Column(0)].bg,
                        ..ReplayStyle::default()
                    };
                    emit_style(&mut out, &mut cur_style, &erase_style);
                    out.extend_from_slice(b" \x1b[1D\x1b[1X");
                }
            }

            let emit_limit = if row_has_leading_wide_spacer && row_soft_wraps {
                // Skip emitting the `LEADING_WIDE_CHAR_SPACER` at `cols - 1`;
                // printing the `WIDE_CHAR` at col 0 of `idx + 1` while cursor is
                // at `cols - 1` makes `Term::input` synthesize it automatically!
                written_end.min(cols - 1)
            } else {
                written_end
            };

            let mut col = 0usize;
            while col < emit_limit {
                let cell = &row[Column(col)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    col += 1;
                    continue;
                }

                if is_unwritten_blank(cell) {
                    // Coalesce contiguous unwritten/erased blank cells sharing `cell.bg`.
                    let run_bg = cell.bg;
                    let start_col = col;
                    while col < emit_limit {
                        let next = &row[Column(col)];
                        if is_unwritten_blank(next) && next.bg == run_bg {
                            col += 1;
                        } else {
                            break;
                        }
                    }
                    let count = col - start_col;
                    if run_bg != Color::Named(NamedColor::Background) {
                        emit_hyperlink(&mut out, &mut cur_hyperlink, None);
                        let bg_style = ReplayStyle { bg: run_bg, ..cur_style };
                        emit_style(&mut out, &mut cur_style, &bg_style);
                        let _ = write!(IoFmt(&mut out), "\x1b[{count}X");
                    }
                    let _ = write!(IoFmt(&mut out), "\x1b[{count}C");
                    continue;
                }

                let target_hl = cell.hyperlink().map(|h| (h.id().to_owned(), h.uri().to_owned()));
                emit_hyperlink(&mut out, &mut cur_hyperlink, target_hl.as_ref());

                let target_style = ReplayStyle::from_cell(cell);
                emit_style(&mut out, &mut cur_style, &target_style);

                let mut buf = [0u8; 4];
                // Escape C0 controls if any ever landed in `cell.c`.
                let ch = if cell.c < ' ' { ' ' } else { cell.c };
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                if let Some(zw) = cell.zerowidth() {
                    for &z in zw {
                        out.extend_from_slice(z.encode_utf8(&mut buf).as_bytes());
                    }
                }
                col += 1;
            }

            // If this row has a non-default erased suffix `written_end..cols`, paint
            // it with `\x1b[K` (`EL 0`) so `extra` stays `None`.
            if written_end < cols && trailing_bg != Color::Named(NamedColor::Background) {
                emit_hyperlink(&mut out, &mut cur_hyperlink, None);
                let bg_style = ReplayStyle { bg: trailing_bg, ..cur_style };
                emit_style(&mut out, &mut cur_style, &bg_style);
                out.extend_from_slice(b"\x1b[K");
            }

            if row_soft_wraps {
                // If `row_has_leading_wide_spacer` and `emit_limit < cols - 1`,
                // advance cursor to `cols - 1` so the next row's wide char wraps.
                if row_has_leading_wide_spacer && emit_limit < cols - 1 {
                    let delta = (cols - 1) - emit_limit;
                    let _ = write!(IoFmt(&mut out), "\x1b[{delta}C");
                }
                prev_row_soft_wrapped = !row_has_leading_wide_spacer;
            } else {
                prev_row_soft_wrapped = false;
                if idx + 1 < total_rows {
                    emit_hyperlink(&mut out, &mut cur_hyperlink, None);
                    if cur_style.bg != Color::Named(NamedColor::Background) {
                        let reset_bg = ReplayStyle {
                            bg: Color::Named(NamedColor::Background),
                            ..cur_style
                        };
                        emit_style(&mut out, &mut cur_style, &reset_bg);
                    }
                    out.extend_from_slice(b"\r\n");
                }
            }
        }

        emit_hyperlink(&mut out, &mut cur_hyperlink, None);
        emit_style(&mut out, &mut cur_style, &ReplayStyle::default());

        // 6. Custom tabstops (only if different from default every-8).
        let default_tabs = self.handler.tabs.iter().enumerate().all(|(i, &s)| s == (i % 8 == 0));
        if !default_tabs {
            out.extend_from_slice(b"\x1b[3g");
            for (col, &stop) in self.handler.tabs.iter().take(cols).enumerate() {
                if stop {
                    let _ = write!(IoFmt(&mut out), "\x1b[1;{}H\x1bH", col + 1);
                }
            }
        }

        // 7. Scrolling region (`DECSTBM`), if non-default.
        let (sr_top, sr_bot) = self.handler.scroll_region;
        if sr_top != 0 || sr_bot != screen_lines {
            let _ = write!(IoFmt(&mut out), "\x1b[{};{}r", sr_top + 1, sr_bot);
        }

        // 8.Charsets (`G0`..`G3` + active shift).
        let charsets = &grid.cursor.charsets;
        const DESIGNATORS: [(CharsetIndex, u8); 4] = [
            (CharsetIndex::G0, b'('),
            (CharsetIndex::G1, b')'),
            (CharsetIndex::G2, b'*'),
            (CharsetIndex::G3, b'+'),
        ];
        for (idx, desig) in DESIGNATORS {
            if charsets[idx] == StandardCharset::SpecialCharacterAndLineDrawing {
                out.extend_from_slice(&[0x1b, desig, b'0']);
            }
        }
        match self.handler.active_charset {
            CharsetIndex::G0 => {}
            CharsetIndex::G1 => out.push(0x0e),
            CharsetIndex::G2 => out.extend_from_slice(b"\x1bn"),
            CharsetIndex::G3 => out.extend_from_slice(b"\x1bo"),
        }

        // 9. Cursor shape (`DECSCUSR`).
        let cursor_style = self.handler.term.cursor_style();
        if cursor_style != CursorStyle::default() {
            let ps: Option<u8> = match (cursor_style.shape, cursor_style.blinking) {
                (VteCursorShape::Block, true) => Some(1),
                (VteCursorShape::Block, false) => Some(2),
                (VteCursorShape::Underline, true) => Some(3),
                (VteCursorShape::Underline, false) => Some(4),
                (VteCursorShape::Beam, true) => Some(5),
                (VteCursorShape::Beam, false) => Some(6),
                _ => None,
            };
            if let Some(ps) = ps {
                let _ = write!(IoFmt(&mut out), "\x1b[{ps} q");
            }
        }

        // 10. Non-default ANSI & DEC private modes (excluding `?6` DECOM until
        //     after absolute `CUP` cursor positioning).
        let tm = *self.handler.term.mode();
        if tm.contains(TermMode::INSERT) {
            out.extend_from_slice(b"\x1b[4h");
        }
        if tm.contains(TermMode::LINE_FEED_NEW_LINE) {
            out.extend_from_slice(b"\x1b[20h");
        }
        if tm.contains(TermMode::APP_CURSOR) {
            out.extend_from_slice(b"\x1b[?1h");
        }
        if self.handler.extra_modes.reverse_colors {
            out.extend_from_slice(b"\x1b[?5h");
        }
        if !tm.contains(TermMode::LINE_WRAP) {
            out.extend_from_slice(b"\x1b[?7l");
        }
        if self.handler.extra_modes.x10_mouse {
            out.extend_from_slice(b"\x1b[?9h");
        }
        if !tm.contains(TermMode::SHOW_CURSOR) {
            out.extend_from_slice(b"\x1b[?25l");
        }
        if tm.contains(TermMode::APP_KEYPAD) {
            out.extend_from_slice(b"\x1b=");
        }
        if self.handler.extra_modes.backarrow_is_bs {
            out.extend_from_slice(b"\x1b[?67h");
        }
        if tm.contains(TermMode::MOUSE_REPORT_CLICK) {
            out.extend_from_slice(b"\x1b[?1000h");
        }
        if tm.contains(TermMode::MOUSE_DRAG) {
            out.extend_from_slice(b"\x1b[?1002h");
        }
        if tm.contains(TermMode::MOUSE_MOTION) {
            out.extend_from_slice(b"\x1b[?1003h");
        }
        if tm.contains(TermMode::FOCUS_IN_OUT) {
            out.extend_from_slice(b"\x1b[?1004h");
        }
        if tm.contains(TermMode::UTF8_MOUSE) {
            out.extend_from_slice(b"\x1b[?1005h");
        }
        if tm.contains(TermMode::SGR_MOUSE) {
            out.extend_from_slice(b"\x1b[?1006h");
        }
        if !tm.contains(TermMode::ALTERNATE_SCROLL) {
            out.extend_from_slice(b"\x1b[?1007l");
        }
        if !self.handler.extra_modes.alt_sends_esc {
            out.extend_from_slice(b"\x1b[?1036l");
        }
        if !tm.contains(TermMode::URGENCY_HINTS) {
            out.extend_from_slice(b"\x1b[?1042l");
        }
        if tm.contains(TermMode::BRACKETED_PASTE) {
            out.extend_from_slice(b"\x1b[?2004h");
        }

        // 11. Keyboard protocol flags (`CSI = flags ; 1 u` + `modifyOtherKeys`).
        let kb = self.keyboard_state();
        if !kb.kitty_flags.is_empty() {
            let _ = write!(IoFmt(&mut out), "\x1b[={};1u", kb.kitty_flags.bits());
        }
        if kb.modify_other_keys != 0 {
            let _ = write!(IoFmt(&mut out), "\x1b[>4;{}m", kb.modify_other_keys);
        }

        // 12. Cursor position (`CUP`, before enabling `?6` DECOM since `DECOM`
        //     homes the cursor). If `DECOM` IS active, enable `?6h` first and
        //     then position relative to `sr_top` when inside the scroll region.
        let cursor_line = (grid.cursor.point.line.0.max(0) as usize).min(screen_lines - 1);
        let cursor_col = grid.cursor.point.column.0.min(cols - 1);
        if tm.contains(TermMode::ORIGIN) {
            out.extend_from_slice(b"\x1b[?6h");
            let rel_row = cursor_line.saturating_sub(sr_top);
            let _ = write!(IoFmt(&mut out), "\x1b[{};{}H", rel_row + 1, cursor_col + 1);
        } else {
            let _ = write!(IoFmt(&mut out), "\x1b[{};{}H", cursor_line + 1, cursor_col + 1);
        }

        // 13. Restore active cursor template SGR & hyperlink for subsequent live bytes.
        let cursor_tpl_hl =
            grid.cursor.template.hyperlink().map(|h| (h.id().to_owned(), h.uri().to_owned()));
        emit_hyperlink(&mut out, &mut cur_hyperlink, cursor_tpl_hl.as_ref());
        let cursor_tpl_style = ReplayStyle::from_cell(&grid.cursor.template);
        emit_style(&mut out, &mut cur_style, &cursor_tpl_style);

        Ok(out)
    }
}

pub(crate) fn is_unwritten_blank(cell: &TermCell) -> bool {
    cell.c == ' '
        && cell.extra.is_none()
        && !cell
            .flags
            .intersects(Flags::WIDE_CHAR | Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
}

struct IoFmt<'a>(&'a mut Vec<u8>);

impl std::fmt::Write for IoFmt<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ReplayStyle {
    fg: Color,
    bg: Color,
    underline_color: Option<Color>,
    flags: Flags,
}

impl Default for ReplayStyle {
    fn default() -> Self {
        Self {
            fg: Color::Named(NamedColor::Foreground),
            bg: Color::Named(NamedColor::Background),
            underline_color: None,
            flags: Flags::empty(),
        }
    }
}

impl ReplayStyle {
    fn from_cell(cell: &TermCell) -> Self {
        let keep_mask = Flags::BOLD
            | Flags::DIM
            | Flags::ITALIC
            | Flags::ALL_UNDERLINES
            | Flags::INVERSE
            | Flags::HIDDEN
            | Flags::STRIKEOUT
            | FLAG_BLINK;
        Self {
            fg: cell.fg,
            bg: cell.bg,
            underline_color: cell.underline_color(),
            flags: cell.flags & keep_mask,
        }
    }
}

fn emit_hyperlink(
    out: &mut Vec<u8>,
    cur: &mut Option<(String, String)>,
    target: Option<&(String, String)>,
) {
    if cur.as_ref() == target {
        return;
    }
    match target {
        Some((id, uri)) => {
            let clean_id: String =
                id.chars().filter(|&c| c != ';' && c != ':' && !c.is_control()).collect();
            let clean_uri: String = uri.chars().filter(|&c| !c.is_control()).collect();
            let _ = write!(IoFmt(out), "\x1b]8;id={clean_id};{clean_uri}\x1b\\");
            *cur = Some((id.clone(), uri.clone()));
        }
        None => {
            out.extend_from_slice(b"\x1b]8;;\x1b\\");
            *cur = None;
        }
    }
}

fn emit_style(out: &mut Vec<u8>, cur: &mut ReplayStyle, target: &ReplayStyle) {
    if cur == target {
        return;
    }
    if *target == ReplayStyle::default() {
        out.extend_from_slice(b"\x1b[0m");
        *cur = *target;
        return;
    }

    // Reset and emit active attributes cleanly in a single SGR sequence.
    out.extend_from_slice(b"\x1b[0");
    if target.flags.contains(Flags::BOLD) {
        out.extend_from_slice(b";1");
    }
    if target.flags.contains(Flags::DIM) {
        out.extend_from_slice(b";2");
    }
    if target.flags.contains(Flags::ITALIC) {
        out.extend_from_slice(b";3");
    }
    if target.flags.contains(Flags::UNDERLINE) {
        out.extend_from_slice(b";4");
    } else if target.flags.contains(Flags::DOUBLE_UNDERLINE) {
        out.extend_from_slice(b";4:2");
    } else if target.flags.contains(Flags::UNDERCURL) {
        out.extend_from_slice(b";4:3");
    } else if target.flags.contains(Flags::DOTTED_UNDERLINE) {
        out.extend_from_slice(b";4:4");
    } else if target.flags.contains(Flags::DASHED_UNDERLINE) {
        out.extend_from_slice(b";4:5");
    }
    if target.flags.contains(FLAG_BLINK) {
        out.extend_from_slice(b";5");
    }
    if target.flags.contains(Flags::INVERSE) {
        out.extend_from_slice(b";7");
    }
    if target.flags.contains(Flags::HIDDEN) {
        out.extend_from_slice(b";8");
    }
    if target.flags.contains(Flags::STRIKEOUT) {
        out.extend_from_slice(b";9");
    }

    emit_sgr_color(out, target.fg, true);
    emit_sgr_color(out, target.bg, false);
    if let Some(ul) = target.underline_color {
        emit_sgr_underline_color(out, ul);
    }
    out.push(b'm');
    *cur = *target;
}

fn color_to_palette_or_rgb(color: Color) -> Option<std::result::Result<u8, VteRgb>> {
    match color {
        Color::Named(NamedColor::Foreground | NamedColor::Background | NamedColor::Cursor) => None,
        Color::Named(named) => {
            let n = named as usize;
            if n < 16 {
                Some(Ok(n as u8))
            } else if (259..267).contains(&n) {
                // DimBlack..=DimWhite map to ANSI 0..8
                Some(Ok((n - 259) as u8))
            } else {
                None
            }
        }
        Color::Indexed(idx) => Some(Ok(idx)),
        Color::Spec(rgb) => Some(Err(rgb)),
    }
}

fn emit_sgr_color(out: &mut Vec<u8>, color: Color, is_fg: bool) {
    let Some(spec) = color_to_palette_or_rgb(color) else {
        return;
    };
    match spec {
        Ok(idx) if idx < 8 => {
            let code = if is_fg { 30 + idx } else { 40 + idx };
            let _ = write!(IoFmt(out), ";{code}");
        }
        Ok(idx) if idx < 16 => {
            let code = if is_fg { 90 + (idx - 8) } else { 100 + (idx - 8) };
            let _ = write!(IoFmt(out), ";{code}");
        }
        Ok(idx) => {
            let prefix = if is_fg { 38 } else { 48 };
            let _ = write!(IoFmt(out), ";{prefix};5;{idx}");
        }
        Err(rgb) => {
            let prefix = if is_fg { 38 } else { 48 };
            let _ = write!(IoFmt(out), ";{prefix};2;{};{};{}", rgb.r, rgb.g, rgb.b);
        }
    }
}

fn emit_sgr_underline_color(out: &mut Vec<u8>, color: Color) {
    match color_to_palette_or_rgb(color) {
        Some(Ok(idx)) => {
            let _ = write!(IoFmt(out), ";58;5;{idx}");
        }
        Some(Err(rgb)) => {
            let _ = write!(IoFmt(out), ";58;2;{};{};{}", rgb.r, rgb.g, rgb.b);
        }
        None => {}
    }
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<Terminal>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scrollbar_scrolled_back() {
        let sb_scrolled = Scrollbar { total: 100, offset: 50, len: 24 };
        assert!(sb_scrolled.scrolled_back());

        let sb_at_bottom = Scrollbar { total: 100, offset: 76, len: 24 };
        assert!(!sb_at_bottom.scrolled_back());

        let sb_past = Scrollbar { total: 100, offset: 80, len: 24 };
        assert!(!sb_past.scrolled_back());

        let sb_zero = Scrollbar { total: 0, offset: 0, len: 0 };
        assert!(!sb_zero.scrolled_back());

        let sb_large = Scrollbar { total: 10_000, offset: 9_000, len: 1_000 };
        assert!(!sb_large.scrolled_back());

        let sb_large_scrolled = Scrollbar { total: 10_000, offset: 8_999, len: 1_000 };
        assert!(sb_large_scrolled.scrolled_back());
    }

    #[test]
    fn osc7_decodes_file_uris_and_percent_encoding() {
        assert_eq!(
            decode_osc7_pwd("file://cachyos/mnt/GAMES_SSD/matt/Code/mattyx").as_deref(),
            Some("/mnt/GAMES_SSD/matt/Code/mattyx")
        );
        assert_eq!(
            decode_osc7_pwd("file:///tmp/my%20dir/caf%C3%A9").as_deref(),
            Some("/tmp/my dir/café")
        );
        assert_eq!(
            decode_osc7_pwd("file:///C:/Users/matt/my%20repo").as_deref(),
            Some("C:/Users/matt/my repo")
        );
        assert_eq!(
            decode_osc7_pwd("kitty-shell-cwd://host/home/matt").as_deref(),
            Some("/home/matt")
        );
        assert_eq!(decode_osc7_pwd("/var/tmp").as_deref(), Some("/var/tmp"));
    }
}
