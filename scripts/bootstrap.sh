#!/usr/bin/env bash
# Builds `mux-tui` (`mtyx`) in release mode using the pinned Rust 1.97
# toolchain when `rustup` is available (falling back to `cargo` on PATH).
#
# Post-#238..#241 (zig-independence): `ghostty-vt-sys/build.rs` downloads and
# SHA-256-verifies the prebuilt `libghostty-vt` static archive for the target
# platform (or reads a local copy from `$MTYX_VT_LIB_DIR`), and `bindings.rs`
# is committed in-tree — neither a Zig toolchain, `clang`/`libclang`, nor a
# `ghostty/` submodule checkout is required to build from source.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

case "$(uname -s)" in
  Linux)  HOST_OS="linux" ;;
  Darwin) HOST_OS="macos" ;;
  MINGW*|MSYS*|CYGWIN*|Windows_NT) HOST_OS="windows" ;;
  *) echo "error: unsupported OS $(uname -s)" >&2; exit 1 ;;
esac

echo "==> building mux-tui (release)"
cd "$ROOT/mux"
CARGO_TARGET_ARGS=()
if [ -n "${MTYX_CARGO_TARGET:-}" ]; then
  CARGO_TARGET_ARGS=(--target "$MTYX_CARGO_TARGET")
fi

# Pin cargo to the Rust 1.97 toolchain via rustup's "+toolchain" syntax
# when rustup is available. The dtolnay/rust-toolchain action installs Rust
# 1.97 under ~/.cargo but the CI image's PATH may still surface an older
# system cargo first. Older cargo < 1.78 cannot read Cargo.lock v4. The
# "+1.97" prefix routes through rustup regardless of PATH ordering. See
# AGENTS.md "Pinned toolchain" for the rust pin.
if command -v cargo >/dev/null 2>&1; then
  CARGO_BIN="$(command -v cargo)"
else
  echo "error: cargo not found on PATH (dtolnay/rust-toolchain should install it)" >&2
  exit 1
fi
CARGO_VERSION="$("$CARGO_BIN" --version)"
echo "    using: $CARGO_VERSION"
CARGO_MINOR="${CARGO_VERSION#*.}"
CARGO_MINOR="${CARGO_MINOR%%.*}"
case "$CARGO_MINOR" in
  ''|*[!0-9]*) ;;
  *)
    if [ "$CARGO_MINOR" -lt 78 ]; then
      echo "warning: $CARGO_VERSION is older than 1.78; Cargo.lock may not parse" >&2
    fi
    ;;
esac

if rustup --version >/dev/null 2>&1; then
  if [ -n "${MTYX_CARGO_TARGET:-}" ]; then
    rustup target add --toolchain 1.97 "$MTYX_CARGO_TARGET"
  fi
  "$CARGO_BIN" "+1.97" build --release -p mux-tui "${CARGO_TARGET_ARGS[@]+"${CARGO_TARGET_ARGS[@]}"}"
else
  echo "    rustup not found; building with $CARGO_BIN directly (no +1.97 pin)"
  "$CARGO_BIN" build --release -p mux-tui "${CARGO_TARGET_ARGS[@]+"${CARGO_TARGET_ARGS[@]}"}"
fi

if [ -n "${MTYX_CARGO_TARGET:-}" ]; then
  BUILT_BIN="$ROOT/mux/target/$MTYX_CARGO_TARGET/release/mtyx"
  [ "$HOST_OS" = "windows" ] && BUILT_BIN="${BUILT_BIN}.exe"
  mkdir -p "$ROOT/mux/target/release"
  cp "$BUILT_BIN" "$ROOT/mux/target/release/"
fi

if [ "$HOST_OS" = "windows" ]; then
  echo "==> built: $ROOT/mux/target/release/mtyx.exe"
else
  echo "==> built: $ROOT/mux/target/release/mtyx"
fi
