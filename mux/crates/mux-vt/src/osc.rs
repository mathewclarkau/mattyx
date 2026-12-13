//! Pure-Rust standalone OSC desktop-notification parser.
//!
//! Parses payload bytes framed between `ESC ]` and `BEL` (`0x07`) or `ST`
//! (`ESC \`) into desktop notifications across all three terminal notification
//! protocols:
//! - **OSC 9** (`9;<body>`, excluding ConEmu `9;4` progress and `9;9` cwd)
//! - **OSC 777** (`777;notify;<title>;<body>`)
//! - **OSC 99** (Kitty desktop notifications: `99;<k=v:...>;<payload>`,
//!   supporting base64 `e=1` and multi-chunk `d=0` / `d=1` framing)

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;

use crate::Result;

/// Cap buffered OSC payload bytes so an unterminated sequence cannot grow
/// without bound.
const MAX_OSC_PAYLOAD_BYTES: usize = 65_536;

#[derive(Default)]
struct KittyPending {
    id: String,
    title: String,
    body: String,
}

/// A streaming OSC sequence parser.
pub struct OscParser {
    buf: Vec<u8>,
    overflowed: bool,
    kitty_pending: Option<KittyPending>,
    last_notification: Option<(String, String)>,
}

impl OscParser {
    pub fn new() -> Result<Self> {
        Ok(Self {
            buf: Vec::with_capacity(256),
            overflowed: false,
            kitty_pending: None,
            last_notification: None,
        })
    }

    /// Feeds one payload byte (not the `ESC ]` opener or the terminator).
    pub fn next(&mut self, byte: u8) {
        if !self.overflowed {
            if self.buf.len() < MAX_OSC_PAYLOAD_BYTES {
                self.buf.push(byte);
            } else {
                self.buf.clear();
                self.overflowed = true;
            }
        }
    }

    /// Finalizes the current OSC sequence (`terminator` is `0x07` or `0x5c`).
    pub fn end(&mut self, _terminator: u8) -> OscCommand<'_> {
        self.last_notification = if self.overflowed {
            None
        } else {
            let payload = std::mem::take(&mut self.buf);
            self.parse_payload(&payload)
        };
        self.buf.clear();
        self.overflowed = false;
        OscCommand { notification: self.last_notification.as_ref(), _parser: std::marker::PhantomData }
    }

    /// Resets parser state, discarding any partially buffered sequence.
    pub fn reset(&mut self) {
        self.buf.clear();
        self.overflowed = false;
        self.last_notification = None;
    }

    fn parse_payload(&mut self, raw: &[u8]) -> Option<(String, String)> {
        let semi = raw.iter().position(|&b| b == b';')?;
        let code = &raw[..semi];
        let rest = &raw[semi + 1..];

        match code {
            b"9" => Self::parse_osc9(rest),
            b"777" => Self::parse_osc777(rest),
            b"99" => self.parse_osc99(rest),
            _ => None,
        }
    }

    fn parse_osc9(rest: &[u8]) -> Option<(String, String)> {
        let text = String::from_utf8_lossy(rest);
        // ConEmu progress (`9;4;...`) and ConEmu cwd (`9;9;...`) are not
        // desktop notifications.
        if text == "4" || text.starts_with("4;") || text == "9" || text.starts_with("9;") {
            return None;
        }
        Some((String::new(), text.into_owned()))
    }

    fn parse_osc777(rest: &[u8]) -> Option<(String, String)> {
        let text = String::from_utf8_lossy(rest);
        let after_notify = text.strip_prefix("notify;")?;
        let (title, body) = match after_notify.split_once(';') {
            Some((t, b)) => (t.to_string(), b.to_string()),
            None => (String::new(), after_notify.to_string()),
        };
        Some((title, body))
    }

    fn parse_osc99(&mut self, rest: &[u8]) -> Option<(String, String)> {
        let (meta_bytes, payload_bytes) = match rest.iter().position(|&b| b == b';') {
            Some(idx) => (&rest[..idx], &rest[idx + 1..]),
            None => (rest, &[][..]),
        };
        let meta_str = std::str::from_utf8(meta_bytes).ok()?;

        let mut id = String::new();
        let mut done = true;
        let mut part = "title";
        let mut base64_encoded = false;

        if !meta_str.is_empty() {
            for kv in meta_str.split(':') {
                if let Some((k, v)) = kv.split_once('=') {
                    match k {
                        "i" => id = v.to_string(),
                        "d" => done = v != "0",
                        "p" => part = v,
                        "e" => base64_encoded = v == "1",
                        _ => {}
                    }
                }
            }
        }

        let decoded = if base64_encoded {
            let bytes = BASE64.decode(payload_bytes).ok()?;
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            String::from_utf8_lossy(payload_bytes).into_owned()
        };

        // Ignore non-text payload types (e.g. close/alive/icon queries) unless
        // finalizing a pending notification.
        let mut pending = match self.kitty_pending.take() {
            Some(p) if p.id == id => p,
            _ => KittyPending { id, ..Default::default() },
        };

        match part {
            "title" => pending.title.push_str(&decoded),
            "body" => pending.body.push_str(&decoded),
            _ => {
                if pending.title.is_empty() && pending.body.is_empty() {
                    return None;
                }
            }
        }

        if done {
            if pending.body.is_empty() && !pending.title.is_empty() {
                // Single-frame `OSC 99;;Hello` (default `p=title, d=1`): Kitty
                // treats a body-less notification's title/summary as the
                // notification message; expose `(title, body)` consistently.
                Some((String::new(), pending.title))
            } else {
                Some((pending.title, pending.body))
            }
        } else {
            self.kitty_pending = Some(pending);
            None
        }
    }
}

/// A parsed OSC command, borrowed from the [`OscParser`] that produced it.
pub struct OscCommand<'a> {
    notification: Option<&'a (String, String)>,
    _parser: std::marker::PhantomData<&'a mut OscParser>,
}

impl OscCommand<'_> {
    /// Returns `(title, body)` when the command is a desktop notification.
    pub fn desktop_notification(&self) -> Option<(String, String)> {
        self.notification.cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(parser: &mut OscParser, payload: &str) {
        for byte in payload.bytes() {
            parser.next(byte);
        }
    }

    #[test]
    fn parses_osc9_desktop_notification() {
        let mut parser = OscParser::new().unwrap();
        feed(&mut parser, "9;Build failed");
        let command = parser.end(0x07);
        let (title, body) = command.desktop_notification().unwrap();
        assert_eq!(title, "");
        assert_eq!(body, "Build failed");
    }

    #[test]
    fn ignores_osc9_conemu_progress_and_cwd() {
        let mut parser = OscParser::new().unwrap();
        feed(&mut parser, "9;4;1;50");
        assert!(parser.end(0x07).desktop_notification().is_none());

        feed(&mut parser, "9;9;/tmp");
        assert!(parser.end(0x07).desktop_notification().is_none());
    }

    #[test]
    fn parses_osc777_rxvt_notification_with_title() {
        let mut parser = OscParser::new().unwrap();
        feed(&mut parser, "777;notify;Tests;3 failed");
        let command = parser.end(0x07);
        let (title, body) = command.desktop_notification().unwrap();
        assert_eq!(title, "Tests");
        assert_eq!(body, "3 failed");
    }

    #[test]
    fn parses_kitty_osc99_single_and_chunked_base64() {
        let mut parser = OscParser::new().unwrap();
        feed(&mut parser, "99;;Single message");
        assert_eq!(
            parser.end(0x07).desktop_notification(),
            Some(("".to_string(), "Single message".to_string()))
        );

        feed(&mut parser, "99;i=42:d=0:p=title;CI Alert");
        assert!(parser.end(0x07).desktop_notification().is_none());
        // "All green" in base64 = "QWxsIGdyZWVu"
        feed(&mut parser, "99;i=42:d=1:p=body:e=1;QWxsIGdyZWVu");
        assert_eq!(
            parser.end(0x07).desktop_notification(),
            Some(("CI Alert".to_string(), "All green".to_string()))
        );
    }

    #[test]
    fn non_notification_command_returns_none() {
        let mut parser = OscParser::new().unwrap();
        feed(&mut parser, "0;window title");
        let command = parser.end(0x07);
        assert!(command.desktop_notification().is_none());
    }

    #[test]
    fn reset_discards_partial_sequence() {
        let mut parser = OscParser::new().unwrap();
        feed(&mut parser, "9;partial");
        parser.reset();
        feed(&mut parser, "9;fresh");
        let command = parser.end(0x07);
        let (_, body) = command.desktop_notification().unwrap();
        assert_eq!(body, "fresh");
    }
}
