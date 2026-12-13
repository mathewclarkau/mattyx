//! Raw FFI bindings to `libghostty-vt`.
//!
//! `build.rs` downloads and SHA-256-verifies the prebuilt `libghostty-vt`
//! static library for the target platform (or reads it from `MTYX_VT_LIB_DIR`),
//! and `src/bindings.rs` holds the checked-in `bindgen` output generated from
//! `ghostty/include/ghostty/vt.h` via `./scripts/regen-vt-bindings.sh`.

#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(unsafe_op_in_unsafe_fn)]
#![allow(clippy::all)]

include!("bindings.rs");

/// Pure-Rust `const fn` equivalent of `static inline GhosttyMode
/// ghostty_mode_new(uint16_t value, bool ansi)` from `ghostty/vt/modes.h`.
///
/// Kept by design (#240 audit):
/// 1. `bindgen` omits C `static inline` functions unless configured to emit
///    and compile an extra C wrapper object via `cc` (which would reintroduce
///    a C compiler dependency at build time).
/// 2. The `#define GHOSTTY_MODE_* (ghostty_mode_new(N, ...))` macros in
///    `modes.h` expand to calls to that inline function rather than integer
///    literals, so `bindgen` cannot emit them as `pub const` items either;
///    exposing `ghostty_mode_new` as a `const fn` lets Rust callers construct
///    packed 16-bit `GhosttyMode` identifiers at compile time or run time with
///    zero FFI overhead.
#[inline]
pub const fn ghostty_mode_new(value: u16, ansi: bool) -> GhosttyMode {
    (value & 0x7FFF) | ((ansi as u16) << 15)
}
