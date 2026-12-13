//! Pure-Rust virtual terminal emulator facade for `mattyx`.
//!
//! Backed by `alacritty_terminal` (`Term` + `vte::ansi::Processor`) with zero
//! C/Zig FFI or `unsafe` code, providing terminal state emulation, viewport
//! rendering snapshots, plain-text/selection extractors, lossless ECMA-48
//! `vt_replay` serialization, Kitty/legacy keyboard encoding, and standalone
//! OSC desktop-notification parsing.

#![forbid(unsafe_code)]

mod key;
mod osc;
mod render;
mod terminal;

pub use key::{Key, KeyAction, KeyEncoder, KeyInput, Mods};
pub use osc::{OscCommand, OscParser};
pub use render::{Cell, ColorSpec, CursorInfo, CursorShape, Dirty, RenderState};
pub use terminal::{Callbacks, NotifyFn, PtyWriteFn, Rgb, Screen, Scrollbar, Terminal};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    OutOfMemory,
    InvalidValue,
    OutOfSpace,
    NoValue,
    Unknown(i32),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::OutOfMemory => write!(f, "mux-vt: out of memory"),
            Error::InvalidValue => write!(f, "mux-vt: invalid value"),
            Error::OutOfSpace => write!(f, "mux-vt: buffer too small"),
            Error::NoValue => write!(f, "mux-vt: no value"),
            Error::Unknown(code) => write!(f, "mux-vt: unknown error {code}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
