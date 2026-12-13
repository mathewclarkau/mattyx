#!/usr/bin/env bash
# Initializes the pinned `ghostty/` git submodule (if needed) and applies
# `patches/*.patch` idempotently with CRLF line-ending hardening.
#
# Not invoked during normal `cargo build` / `bootstrap.sh` builds (which link
# prebuilt `libghostty-vt` archives and use committed FFI bindings). Used only
# by `.github/workflows/vt-libs.yml` (#238) and `scripts/regen-vt-bindings.sh`
# (#240) when rebuilding the VT static libraries or regenerating `bindings.rs`.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

if [ ! -d "$ROOT/ghostty/include/ghostty" ]; then
  echo "==> initializing ghostty submodule"
  git -C "$ROOT" submodule update --init ghostty
fi

# Line-ending hardening (PR #101): Windows runners set core.autocrlf=true
# system-wide, converting patches/*.patch to CRLF in the parent worktree while
# ghostty's .gitattributes pins source files to LF. Keep the submodule LF-clean
# and fall back to a CR-stripped patch copy so `git apply` stays byte-exact.
git -C "$ROOT/ghostty" config core.autocrlf false
git -C "$ROOT/ghostty" checkout-index --force --all

for patch in "$ROOT"/patches/*.patch; do
  [ -e "$patch" ] || continue
  if git -C "$ROOT/ghostty" apply --check --reverse "$patch" 2>/dev/null \
     || git -C "$ROOT/ghostty" apply --check --reverse --ignore-whitespace "$patch" 2>/dev/null; then
    continue # already applied
  fi
  echo "==> applying $(basename "$patch") to ghostty/"
  patch_lf="$(mktemp)"
  tr -d '\r' < "$patch" > "$patch_lf"
  if git -C "$ROOT/ghostty" apply --check "$patch" 2>/dev/null; then
    git -C "$ROOT/ghostty" apply "$patch"
  elif ! cmp -s "$patch_lf" "$patch" \
     && git -C "$ROOT/ghostty" apply --check "$patch_lf" 2>/dev/null; then
    git -C "$ROOT/ghostty" apply "$patch_lf"
  elif git -C "$ROOT/ghostty" apply --check --ignore-whitespace "$patch" 2>/dev/null; then
    git -C "$ROOT/ghostty" apply --ignore-whitespace "$patch"
  else
    echo "error: $(basename "$patch") does not apply to ghostty/" >&2
    rm -f "$patch_lf"
    exit 1
  fi
  rm -f "$patch_lf"
done
