//! Pure-Rust terminal keyboard event encoder (legacy xterm, `DECCKM`, `DECBKM`,
//! `modifyOtherKeys`, and the 5-flag Kitty Keyboard Protocol `CSI u`).

use std::fmt::Write as _;

use alacritty_terminal::vte::ansi::KeyboardModes;

use crate::terminal::Terminal;
use crate::Result;

/// Physical / logical key identifier (layout-independent key vocabulary).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Key {
    #[default]
    Unidentified,
    A,
    B,
    C,
    D,
    E,
    FKeyChar,
    G,
    H,
    I,
    J,
    K,
    L,
    M,
    N,
    O,
    P,
    Q,
    R,
    S,
    T,
    U,
    V,
    W,
    X,
    Y,
    Z,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Space,
    Backquote,
    Backslash,
    BracketLeft,
    BracketRight,
    Comma,
    Equal,
    Minus,
    Period,
    Quote,
    Semicolon,
    Slash,
    Enter,
    Tab,
    Backspace,
    Escape,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    /// Function keys `F1`..=`F20`.
    F(u8),
}

/// Key press/release/repeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    Press,
    Release,
    Repeat,
}

/// Modifier bitmask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mods(pub u16);

impl Mods {
    pub const SHIFT: Mods = Mods(1 << 0);
    pub const CTRL: Mods = Mods(1 << 1);
    pub const ALT: Mods = Mods(1 << 2);
    pub const SUPER: Mods = Mods(1 << 3);

    pub fn contains(self, other: Mods) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Standard xterm / Kitty modifier parameter (`1 + bitmask`), where
    /// Shift=1, Alt=2, Ctrl=4, Super=8.
    fn xterm_param(self) -> u8 {
        let mut bits = 0u8;
        if self.contains(Self::SHIFT) {
            bits |= 1;
        }
        if self.contains(Self::ALT) {
            bits |= 2;
        }
        if self.contains(Self::CTRL) {
            bits |= 4;
        }
        if self.contains(Self::SUPER) {
            bits |= 8;
        }
        1 + bits
    }
}

impl std::ops::BitOr for Mods {
    type Output = Mods;
    fn bitor(self, rhs: Mods) -> Mods {
        Mods(self.0 | rhs.0)
    }
}

/// A single key event to encode.
#[derive(Debug, Clone, Default)]
pub struct KeyInput {
    pub key: Key,
    pub mods: Mods,
    /// Modifiers already consumed to produce `utf8` (e.g. `SHIFT` for `'A'`).
    pub consumed_mods: Mods,
    /// Text the key produces on the current layout, before Ctrl/Meta
    /// transformations. Must not contain C0 controls.
    pub utf8: String,
    /// Codepoint of the key without shift applied, when known.
    pub unshifted_codepoint: u32,
    pub action: Option<KeyAction>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct KeyboardState {
    pub app_cursor: bool,
    pub backarrow_is_bs: bool,
    pub alt_sends_esc: bool,
    pub linefeed_newline: bool,
    pub modify_other_keys: u8,
    pub kitty_flags: KeyboardModes,
}

impl Default for KeyboardState {
    fn default() -> Self {
        Self {
            app_cursor: false,
            backarrow_is_bs: false,
            alt_sends_esc: true,
            linefeed_newline: false,
            modify_other_keys: 0,
            kitty_flags: KeyboardModes::NO_MODE,
        }
    }
}

/// Encodes key events into the byte sequences an application expects,
/// honoring the terminal's current keyboard modes (`DECCKM`, `DECBKM`,
/// `modifyOtherKeys`, Kitty keyboard protocol).
pub struct KeyEncoder {
    state: KeyboardState,
}

impl KeyEncoder {
    pub fn new() -> Result<Self> {
        Ok(Self { state: KeyboardState::default() })
    }

    /// Sync encoder options (`DECCKM`, Kitty keyboard flags, ...) from a terminal.
    pub fn sync_from_terminal(&mut self, terminal: &Terminal) {
        self.state = terminal.keyboard_state();
    }

    /// Encode `input` and append the resulting bytes to `out`.
    pub fn encode(&mut self, input: &KeyInput, out: &mut Vec<u8>) -> Result<()> {
        let action = input.action.unwrap_or(KeyAction::Press);
        let kitty = self.state.kitty_flags;

        if !kitty.is_empty() {
            self.encode_kitty(input, action, kitty, out);
            return Ok(());
        }

        if action == KeyAction::Release {
            return Ok(());
        }

        self.encode_legacy(input, out);
        Ok(())
    }

    fn encode_kitty(
        &self,
        input: &KeyInput,
        action: KeyAction,
        kitty: KeyboardModes,
        out: &mut Vec<u8>,
    ) {
        let report_events = kitty.contains(KeyboardModes::REPORT_EVENT_TYPES);
        if action == KeyAction::Release && !report_events {
            return;
        }
        let report_all = kitty.contains(KeyboardModes::REPORT_ALL_KEYS_AS_ESC);
        let report_alt = kitty.contains(KeyboardModes::REPORT_ALTERNATE_KEYS);
        let report_text = kitty.contains(KeyboardModes::REPORT_ASSOCIATED_TEXT);

        let mod_param = input.mods.xterm_param();
        let event_code: Option<u8> = if report_events {
            match action {
                KeyAction::Press => None,
                KeyAction::Repeat => Some(2),
                KeyAction::Release => Some(3),
            }
        } else {
            None
        };

        // Helper for CSI 1;mod[:ev] <final> or CSI <num>;mod[:ev] ~
        let push_csi_functional =
            |out: &mut Vec<u8>, prefix_num: u32, suffix: char, always_num: bool| {
                let mut s = String::with_capacity(24);
                s.push_str("\x1b[");
                if mod_param > 1 || event_code.is_some() {
                    let _ = write!(s, "{prefix_num};{mod_param}");
                    if let Some(ev) = event_code {
                        let _ = write!(s, ":{ev}");
                    }
                } else if always_num {
                    let _ = write!(s, "{prefix_num}");
                }
                s.push(suffix);
                out.extend_from_slice(s.as_bytes());
            };

        match input.key {
            Key::Escape => push_csi_functional(out, 27, 'u', true),
            Key::Enter => {
                if !report_all && mod_param == 1 && event_code.is_none() {
                    if self.state.linefeed_newline {
                        out.extend_from_slice(b"\r\n");
                    } else {
                        out.push(b'\r');
                    }
                } else {
                    push_csi_functional(out, 13, 'u', true);
                }
            }
            Key::Tab => {
                if !report_all && mod_param == 1 && event_code.is_none() {
                    out.push(b'\t');
                } else if !report_all
                    && input.mods == Mods::SHIFT
                    && event_code.is_none()
                    && !kitty.contains(KeyboardModes::DISAMBIGUATE_ESC_CODES)
                {
                    out.extend_from_slice(b"\x1b[Z");
                } else {
                    push_csi_functional(out, 9, 'u', true);
                }
            }
            Key::Backspace => {
                if !report_all && mod_param == 1 && event_code.is_none() {
                    out.push(if self.state.backarrow_is_bs { 0x08 } else { 0x7f });
                } else {
                    push_csi_functional(out, 127, 'u', true);
                }
            }
            Key::ArrowUp => push_csi_functional(out, 1, 'A', false),
            Key::ArrowDown => push_csi_functional(out, 1, 'B', false),
            Key::ArrowRight => push_csi_functional(out, 1, 'C', false),
            Key::ArrowLeft => push_csi_functional(out, 1, 'D', false),
            Key::Home => push_csi_functional(out, 1, 'H', false),
            Key::End => push_csi_functional(out, 1, 'F', false),
            Key::Insert => push_csi_functional(out, 2, '~', true),
            Key::Delete => push_csi_functional(out, 3, '~', true),
            Key::PageUp => push_csi_functional(out, 5, '~', true),
            Key::PageDown => push_csi_functional(out, 6, '~', true),
            Key::F(1) => push_csi_functional(out, 1, 'P', false),
            Key::F(2) => push_csi_functional(out, 1, 'Q', false),
            Key::F(3) => push_csi_functional(out, 13, '~', true),
            Key::F(4) => push_csi_functional(out, 1, 'S', false),
            Key::F(n @ 5..=12) => {
                let code = f5_to_f12_tilde_code(n);
                push_csi_functional(out, code, '~', true);
            }
            Key::F(n @ 13..=20) => {
                let cp = 57376 + u32::from(n - 13);
                push_csi_functional(out, cp, 'u', true);
            }
            Key::F(_) => {}
            _ => {
                let non_shift_mods =
                    input.mods.contains(Mods::CTRL)
                    || input.mods.contains(Mods::ALT)
                    || input.mods.contains(Mods::SUPER);

                if !report_all && !non_shift_mods && event_code.is_none() {
                    if !input.utf8.is_empty() {
                        out.extend_from_slice(input.utf8.as_bytes());
                    } else if let Some(ch) = char::from_u32(input.unshifted_codepoint) {
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                    return;
                }

                let base_cp = if input.unshifted_codepoint != 0 {
                    input.unshifted_codepoint
                } else {
                    input
                        .utf8
                        .chars()
                        .next()
                        .map(|c| c.to_lowercase().next().unwrap_or(c) as u32)
                        .or_else(|| key_ascii_codepoint(input.key))
                        .unwrap_or(0)
                };
                if base_cp == 0 {
                    return;
                }

                let shifted_cp = if report_alt && input.mods.contains(Mods::SHIFT) {
                    input.utf8.chars().next().map(|c| c as u32).filter(|&cp| cp != base_cp)
                } else {
                    None
                };

                let text_cps: Vec<u32> = if report_text
                    && action != KeyAction::Release
                    && !non_shift_mods
                    && !input.utf8.is_empty()
                {
                    input.utf8.chars().map(|c| c as u32).collect()
                } else {
                    Vec::new()
                };

                let mut s = String::with_capacity(32);
                let _ = write!(s, "\x1b[{base_cp}");
                if let Some(scp) = shifted_cp {
                    let _ = write!(s, ":{scp}");
                }
                if mod_param > 1 || event_code.is_some() || !text_cps.is_empty() {
                    let _ = write!(s, ";{mod_param}");
                    if let Some(ev) = event_code {
                        let _ = write!(s, ":{ev}");
                    }
                }
                if !text_cps.is_empty() {
                    s.push(';');
                    for (idx, cp) in text_cps.iter().enumerate() {
                        if idx > 0 {
                            s.push(':');
                        }
                        let _ = write!(s, "{cp}");
                    }
                }
                s.push('u');
                out.extend_from_slice(s.as_bytes());
            }
        }
    }

    fn encode_legacy(&self, input: &KeyInput, out: &mut Vec<u8>) {
        let mods = input.mods;
        let mod_param = mods.xterm_param();
        let mok = self.state.modify_other_keys;

        match input.key {
            Key::Enter => {
                if mok >= 1 && mod_param > 1 {
                    let _ = write_vec(out, format_args!("\x1b[27;{mod_param};13~"));
                    return;
                }
                if mods.contains(Mods::ALT) && self.state.alt_sends_esc {
                    out.push(0x1b);
                }
                if self.state.linefeed_newline {
                    out.extend_from_slice(b"\r\n");
                } else {
                    out.push(b'\r');
                }
            }
            Key::Tab => {
                if mok == 2 && mod_param > 1 {
                    let _ = write_vec(out, format_args!("\x1b[27;{mod_param};9~"));
                    return;
                }
                if mods.contains(Mods::SHIFT) {
                    out.extend_from_slice(b"\x1b[Z");
                    return;
                }
                if mok == 1 && mod_param > 1 {
                    let _ = write_vec(out, format_args!("\x1b[27;{mod_param};9~"));
                    return;
                }
                if mods.contains(Mods::ALT) && self.state.alt_sends_esc {
                    out.push(0x1b);
                }
                out.push(b'\t');
            }
            Key::Backspace => {
                if mok == 2 && mod_param > 1 {
                    let _ = write_vec(out, format_args!("\x1b[27;{mod_param};127~"));
                    return;
                }
                let default_bs = if self.state.backarrow_is_bs { 0x08 } else { 0x7f };
                let byte = if mods.contains(Mods::CTRL) {
                    if self.state.backarrow_is_bs { 0x7f } else { 0x08 }
                } else {
                    default_bs
                };
                if mods.contains(Mods::ALT) && self.state.alt_sends_esc {
                    out.push(0x1b);
                }
                out.push(byte);
            }
            Key::Escape => {
                if mok == 2 && mod_param > 1 {
                    let _ = write_vec(out, format_args!("\x1b[27;{mod_param};27~"));
                    return;
                }
                if mods.contains(Mods::ALT) && self.state.alt_sends_esc {
                    out.push(0x1b);
                }
                out.push(0x1b);
            }
            Key::ArrowUp => self.push_legacy_cursor(out, mod_param, 'A'),
            Key::ArrowDown => self.push_legacy_cursor(out, mod_param, 'B'),
            Key::ArrowRight => self.push_legacy_cursor(out, mod_param, 'C'),
            Key::ArrowLeft => self.push_legacy_cursor(out, mod_param, 'D'),
            Key::Home => self.push_legacy_cursor(out, mod_param, 'H'),
            Key::End => self.push_legacy_cursor(out, mod_param, 'F'),
            Key::Insert => push_legacy_tilde(out, 2, mod_param),
            Key::Delete => push_legacy_tilde(out, 3, mod_param),
            Key::PageUp => push_legacy_tilde(out, 5, mod_param),
            Key::PageDown => push_legacy_tilde(out, 6, mod_param),
            Key::F(n @ 1..=4) => {
                let suffix = [b'P', b'Q', b'R', b'S'][(n - 1) as usize] as char;
                if mod_param > 1 {
                    let _ = write_vec(out, format_args!("\x1b[1;{mod_param}{suffix}"));
                } else {
                    let _ = write_vec(out, format_args!("\x1bO{suffix}"));
                }
            }
            Key::F(n @ 5..=12) => {
                push_legacy_tilde(out, f5_to_f12_tilde_code(n), mod_param);
            }
            Key::F(n @ 13..=20) => {
                let codes = [25u32, 26, 28, 29, 31, 32, 33, 34];
                push_legacy_tilde(out, codes[(n - 13) as usize], mod_param);
            }
            Key::F(_) => {}
            _ => {
                let base_char = input
                    .utf8
                    .chars()
                    .next()
                    .or_else(|| {
                        (input.unshifted_codepoint != 0)
                            .then(|| char::from_u32(input.unshifted_codepoint))
                            .flatten()
                    })
                    .or_else(|| key_ascii_codepoint(input.key).and_then(char::from_u32));

                if mok == 2
                    && (mods.contains(Mods::CTRL)
                        || mods.contains(Mods::ALT)
                        || mods.contains(Mods::SUPER))
                {
                    if let Some(ch) = base_char {
                        let cp = ch as u32;
                        let _ = write_vec(out, format_args!("\x1b[27;{mod_param};{cp}~"));
                        return;
                    }
                }

                if mods.contains(Mods::CTRL) {
                    let ctrl_char = (input.unshifted_codepoint != 0)
                        .then(|| char::from_u32(input.unshifted_codepoint))
                        .flatten()
                        .or(base_char);
                    if let Some(c0) = ctrl_char.and_then(ctrl_byte_for_char) {
                        if mods.contains(Mods::ALT) && self.state.alt_sends_esc {
                            out.push(0x1b);
                        }
                        out.push(c0);
                        return;
                    }
                }

                if !input.utf8.is_empty() {
                    if mods.contains(Mods::ALT) && self.state.alt_sends_esc {
                        out.push(0x1b);
                    }
                    out.extend_from_slice(input.utf8.as_bytes());
                } else if let Some(ch) = base_char {
                    if mods.contains(Mods::ALT) && self.state.alt_sends_esc {
                        out.push(0x1b);
                    }
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
            }
        }
    }

    fn push_legacy_cursor(&self, out: &mut Vec<u8>, mod_param: u8, suffix: char) {
        if mod_param > 1 {
            let _ = write_vec(out, format_args!("\x1b[1;{mod_param}{suffix}"));
        } else if self.state.app_cursor {
            let _ = write_vec(out, format_args!("\x1bO{suffix}"));
        } else {
            let _ = write_vec(out, format_args!("\x1b[{suffix}"));
        }
    }
}

fn push_legacy_tilde(out: &mut Vec<u8>, code: u32, mod_param: u8) {
    if mod_param > 1 {
        let _ = write_vec(out, format_args!("\x1b[{code};{mod_param}~"));
    } else {
        let _ = write_vec(out, format_args!("\x1b[{code}~"));
    }
}

fn write_vec(out: &mut Vec<u8>, args: std::fmt::Arguments<'_>) -> std::io::Result<()> {
    use std::io::Write as _;
    out.write_fmt(args)
}

fn f5_to_f12_tilde_code(n: u8) -> u32 {
    match n {
        5 => 15,
        6 => 17,
        7 => 18,
        8 => 19,
        9 => 20,
        10 => 21,
        11 => 23,
        12 => 24,
        _ => 15,
    }
}

fn key_ascii_codepoint(key: Key) -> Option<u32> {
    let ch = match key {
        Key::A => 'a',
        Key::B => 'b',
        Key::C => 'c',
        Key::D => 'd',
        Key::E => 'e',
        Key::FKeyChar => 'f',
        Key::G => 'g',
        Key::H => 'h',
        Key::I => 'i',
        Key::J => 'j',
        Key::K => 'k',
        Key::L => 'l',
        Key::M => 'm',
        Key::N => 'n',
        Key::O => 'o',
        Key::P => 'p',
        Key::Q => 'q',
        Key::R => 'r',
        Key::S => 's',
        Key::T => 't',
        Key::U => 'u',
        Key::V => 'v',
        Key::W => 'w',
        Key::X => 'x',
        Key::Y => 'y',
        Key::Z => 'z',
        Key::Digit0 => '0',
        Key::Digit1 => '1',
        Key::Digit2 => '2',
        Key::Digit3 => '3',
        Key::Digit4 => '4',
        Key::Digit5 => '5',
        Key::Digit6 => '6',
        Key::Digit7 => '7',
        Key::Digit8 => '8',
        Key::Digit9 => '9',
        Key::Space => ' ',
        Key::Backquote => '`',
        Key::Backslash => '\\',
        Key::BracketLeft => '[',
        Key::BracketRight => ']',
        Key::Comma => ',',
        Key::Equal => '=',
        Key::Minus => '-',
        Key::Period => '.',
        Key::Quote => '\'',
        Key::Semicolon => ';',
        Key::Slash => '/',
        _ => return None,
    };
    Some(ch as u32)
}

fn ctrl_byte_for_char(ch: char) -> Option<u8> {
    let lower = ch.to_ascii_lowercase();
    match lower {
        'a'..='z' => Some((lower as u8) - b'a' + 1),
        ' ' | '@' | '2' | '`' => Some(0x00),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' | '~' => Some(0x1e),
        '_' | '/' | '7' => Some(0x1f),
        '?' | '8' => Some(0x7f),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Callbacks;

    #[test]
    fn encodes_ctrl_c() {
        let mut enc = KeyEncoder::new().unwrap();
        let mut out = Vec::new();
        enc.encode(
            &KeyInput {
                key: Key::C,
                mods: Mods::CTRL,
                unshifted_codepoint: 'c' as u32,
                ..Default::default()
            },
            &mut out,
        )
        .unwrap();
        assert_eq!(out, vec![0x03]);
    }

    #[test]
    fn encodes_arrow_application_mode() {
        let mut term = Terminal::new(80, 24, 0, Callbacks::default()).unwrap();
        let mut enc = KeyEncoder::new().unwrap();
        let up = KeyInput { key: Key::ArrowUp, ..Default::default() };

        let mut out = Vec::new();
        enc.sync_from_terminal(&term);
        enc.encode(&up, &mut out).unwrap();
        assert_eq!(out, b"\x1b[A");

        term.vt_write(b"\x1b[?1h");
        enc.sync_from_terminal(&term);
        out.clear();
        enc.encode(&up, &mut out).unwrap();
        assert_eq!(out, b"\x1bOA");
    }

    #[test]
    fn encodes_kitty_disambiguate_and_shift_enter() {
        let mut term = Terminal::new(80, 24, 0, Callbacks::default()).unwrap();
        let mut enc = KeyEncoder::new().unwrap();

        // Push Kitty DISAMBIGUATE_ESC_CODES (flag 1): CSI > 1 u
        term.vt_write(b"\x1b[>1u");
        enc.sync_from_terminal(&term);

        // Plain Enter stays \r under disambiguate-only, while Shift+Enter
        // disambiguates to CSI 13;2u (critical for multi-line agent prompts).
        let mut out = Vec::new();
        enc.encode(&KeyInput { key: Key::Enter, ..Default::default() }, &mut out).unwrap();
        assert_eq!(out, b"\r");

        out.clear();
        enc.encode(
            &KeyInput { key: Key::Enter, mods: Mods::SHIFT, ..Default::default() },
            &mut out,
        )
        .unwrap();
        assert_eq!(out, b"\x1b[13;2u");

        // Escape disambiguates to CSI 27u; Ctrl+C disambiguates to CSI 99;5u.
        out.clear();
        enc.encode(&KeyInput { key: Key::Escape, ..Default::default() }, &mut out).unwrap();
        assert_eq!(out, b"\x1b[27u");

        out.clear();
        enc.encode(
            &KeyInput {
                key: Key::C,
                mods: Mods::CTRL,
                unshifted_codepoint: 'c' as u32,
                ..Default::default()
            },
            &mut out,
        )
        .unwrap();
        assert_eq!(out, b"\x1b[99;5u");

        // Pop Kitty stack: CSI < u restores legacy mode.
        term.vt_write(b"\x1b[<u");
        enc.sync_from_terminal(&term);
        out.clear();
        enc.encode(&KeyInput { key: Key::Escape, ..Default::default() }, &mut out).unwrap();
        assert_eq!(out, b"\x1b");
    }
}
