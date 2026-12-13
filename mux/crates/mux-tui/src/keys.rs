//! crossterm key events → `mux-vt` key encoder inputs.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use mux_vt::{Key, KeyAction, KeyInput, Mods};

pub fn mods_from(m: KeyModifiers) -> Mods {
    let mut mods = Mods::default();
    if m.contains(KeyModifiers::SHIFT) {
        mods = mods | Mods::SHIFT;
    }
    if m.contains(KeyModifiers::CONTROL) {
        mods = mods | Mods::CTRL;
    }
    if m.contains(KeyModifiers::ALT) {
        mods = mods | Mods::ALT;
    }
    if m.contains(KeyModifiers::SUPER) {
        mods = mods | Mods::SUPER;
    }
    mods
}

fn physical_key_for_char(c: char) -> Key {
    match c.to_ascii_lowercase() {
        'a' => Key::A,
        'b' => Key::B,
        'c' => Key::C,
        'd' => Key::D,
        'e' => Key::E,
        'f' => Key::FKeyChar,
        'g' => Key::G,
        'h' => Key::H,
        'i' => Key::I,
        'j' => Key::J,
        'k' => Key::K,
        'l' => Key::L,
        'm' => Key::M,
        'n' => Key::N,
        'o' => Key::O,
        'p' => Key::P,
        'q' => Key::Q,
        'r' => Key::R,
        's' => Key::S,
        't' => Key::T,
        'u' => Key::U,
        'v' => Key::V,
        'w' => Key::W,
        'x' => Key::X,
        'y' => Key::Y,
        'z' => Key::Z,
        '0' => Key::Digit0,
        '1' => Key::Digit1,
        '2' => Key::Digit2,
        '3' => Key::Digit3,
        '4' => Key::Digit4,
        '5' => Key::Digit5,
        '6' => Key::Digit6,
        '7' => Key::Digit7,
        '8' => Key::Digit8,
        '9' => Key::Digit9,
        ' ' => Key::Space,
        '`' => Key::Backquote,
        '\\' => Key::Backslash,
        '[' => Key::BracketLeft,
        ']' => Key::BracketRight,
        ',' => Key::Comma,
        '=' => Key::Equal,
        '-' => Key::Minus,
        '.' => Key::Period,
        '\'' => Key::Quote,
        ';' => Key::Semicolon,
        '/' => Key::Slash,
        _ => Key::Unidentified,
    }
}

/// Convert a crossterm key event into an encoder input. Returns `None`
/// for events that produce no terminal bytes (releases, media keys, ...).
pub fn key_input_from(event: &KeyEvent) -> Option<KeyInput> {
    let action = match event.kind {
        KeyEventKind::Press => KeyAction::Press,
        KeyEventKind::Repeat => KeyAction::Repeat,
        // Terminals only forward releases under kitty's report-events
        // flag; passing them through would need release encoding support
        // end to end. Skip for now.
        KeyEventKind::Release => return None,
    };
    let mods = mods_from(event.modifiers);

    let mut input = KeyInput { mods, action: Some(action), ..Default::default() };

    match event.code {
        KeyCode::Char(c) => {
            input.key = physical_key_for_char(c);
            input.unshifted_codepoint = c.to_ascii_lowercase() as u32;
            // The encoder derives Ctrl-modified bytes from key+mods; text
            // is only the layout-produced character.
            if !mods.contains(Mods::CTRL) {
                input.utf8 = c.to_string();
                if mods.contains(Mods::SHIFT) {
                    input.consumed_mods = Mods::SHIFT;
                }
            }
        }
        KeyCode::Enter => input.key = Key::Enter,
        KeyCode::Tab => input.key = Key::Tab,
        KeyCode::BackTab => {
            input.key = Key::Tab;
            input.mods = input.mods | Mods::SHIFT;
        }
        KeyCode::Backspace => input.key = Key::Backspace,
        KeyCode::Esc => input.key = Key::Escape,
        KeyCode::Left => input.key = Key::ArrowLeft,
        KeyCode::Right => input.key = Key::ArrowRight,
        KeyCode::Up => input.key = Key::ArrowUp,
        KeyCode::Down => input.key = Key::ArrowDown,
        KeyCode::Home => input.key = Key::Home,
        KeyCode::End => input.key = Key::End,
        KeyCode::PageUp => input.key = Key::PageUp,
        KeyCode::PageDown => input.key = Key::PageDown,
        KeyCode::Insert => input.key = Key::Insert,
        KeyCode::Delete => input.key = Key::Delete,
        KeyCode::F(n @ 1..=20) => {
            input.key = Key::F(n);
        }
        _ => return None,
    }
    Some(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

    #[test]
    fn test_mods_from_empty() {
        let mods = mods_from(KeyModifiers::NONE);
        assert_eq!(mods, Mods::default());
        assert!(!mods.contains(Mods::SHIFT));
        assert!(!mods.contains(Mods::CTRL));
        assert!(!mods.contains(Mods::ALT));
        assert!(!mods.contains(Mods::SUPER));
    }

    #[test]
    fn test_mods_from_individual_modifiers() {
        assert_eq!(mods_from(KeyModifiers::SHIFT), Mods::SHIFT);
        assert_eq!(mods_from(KeyModifiers::CONTROL), Mods::CTRL);
        assert_eq!(mods_from(KeyModifiers::ALT), Mods::ALT);
        assert_eq!(mods_from(KeyModifiers::SUPER), Mods::SUPER);
    }

    #[test]
    fn test_mods_from_combined_modifiers() {
        let shift_ctrl = mods_from(KeyModifiers::SHIFT | KeyModifiers::CONTROL);
        assert_eq!(shift_ctrl, Mods::SHIFT | Mods::CTRL);
        assert!(shift_ctrl.contains(Mods::SHIFT));
        assert!(shift_ctrl.contains(Mods::CTRL));
        assert!(!shift_ctrl.contains(Mods::ALT));

        let ctrl_alt = mods_from(KeyModifiers::CONTROL | KeyModifiers::ALT);
        assert_eq!(ctrl_alt, Mods::CTRL | Mods::ALT);

        let all_mods = mods_from(
            KeyModifiers::SHIFT | KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
        );
        assert_eq!(all_mods, Mods::SHIFT | Mods::CTRL | Mods::ALT | Mods::SUPER);
    }

    #[test]
    fn test_mods_from_unmapped_modifiers() {
        // Hyper or Meta should not map to Shift, Ctrl, Alt, or Super in Mods
        let hyper_mods = mods_from(KeyModifiers::HYPER);
        assert_eq!(hyper_mods, Mods::default());

        let meta_mods = mods_from(KeyModifiers::META);
        assert_eq!(meta_mods, Mods::default());
    }

    #[test]
    fn test_key_input_from_release_returns_none() {
        let event = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        let mut release_event = event;
        release_event.kind = KeyEventKind::Release;
        assert!(key_input_from(&release_event).is_none());
    }

    #[test]
    fn test_key_input_from_char_press_and_repeat() {
        let event = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        let input = key_input_from(&event).unwrap();
        assert_eq!(input.key, Key::A);
        assert_eq!(input.utf8, "a");
        assert_eq!(input.unshifted_codepoint, 'a' as u32);
        assert_eq!(input.action, Some(KeyAction::Press));

        let mut repeat_event = event;
        repeat_event.kind = KeyEventKind::Repeat;
        let repeat_input = key_input_from(&repeat_event).unwrap();
        assert_eq!(repeat_input.action, Some(KeyAction::Repeat));
    }

    #[test]
    fn test_key_input_from_char_with_shift() {
        let event = KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT);
        let input = key_input_from(&event).unwrap();
        assert_eq!(input.key, Key::A);
        assert_eq!(input.utf8, "A");
        assert_eq!(input.unshifted_codepoint, 'a' as u32);
        assert_eq!(input.mods, Mods::SHIFT);
        assert_eq!(input.consumed_mods, Mods::SHIFT);
    }

    #[test]
    fn test_key_input_from_char_with_ctrl() {
        let event = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let input = key_input_from(&event).unwrap();
        assert_eq!(input.key, Key::C);
        // Under Ctrl, utf8 is kept empty because the key encoder derives Ctrl byte sequence
        assert_eq!(input.utf8, "");
        assert_eq!(input.mods, Mods::CTRL);
    }

    #[test]
    fn test_key_input_from_special_keys() {
        let enter = key_input_from(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).unwrap();
        assert_eq!(enter.key, Key::Enter);

        let tab = key_input_from(&KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)).unwrap();
        assert_eq!(tab.key, Key::Tab);

        let backtab = key_input_from(&KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)).unwrap();
        assert_eq!(backtab.key, Key::Tab);
        assert_eq!(backtab.mods, Mods::SHIFT);

        let bs = key_input_from(&KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)).unwrap();
        assert_eq!(bs.key, Key::Backspace);

        let esc = key_input_from(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        assert_eq!(esc.key, Key::Escape);
    }

    #[test]
    fn test_key_input_from_function_keys() {
        let f1 = key_input_from(&KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE)).unwrap();
        assert_eq!(f1.key, Key::F(1));

        let f12 = key_input_from(&KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE)).unwrap();
        assert_eq!(f12.key, Key::F(12));
    }

    #[test]
    fn test_key_input_from_unsupported_key_returns_none() {
        let event =
            KeyEvent::new(KeyCode::Media(crossterm::event::MediaKeyCode::Play), KeyModifiers::NONE);
        assert!(key_input_from(&event).is_none());
    }
}
