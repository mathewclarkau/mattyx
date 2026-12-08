# Provenance

This repository repurposes pieces of [manaflow-ai/cmux](https://github.com/manaflow-ai/cmux)
for Linux. The upstream `cmux` app itself is macOS-only (Swift/AppKit) and is not
included here. What's included:

- `mux/` — vendored from
  `manaflow-ai/cmux@adc48877acd03a000da1660006713ac9f81ed611`, subdirectory `mux/`.
  This is the project's own cross-platform Rust + Zig terminal-multiplexer backend
  (`cmux` / `mux-tui`), already OS-agnostic upstream. It is not a git submodule
  here because we intend to actively modify it (session persistence, notifications,
  agent hooks, remote transport) rather than track upstream.
- `ghostty/` — git submodule tracking `manaflow-ai/ghostty` (Manaflow's Ghostty fork),
  pinned to the same commit (`a78fe53efaaea56b80d47569d85e0d7b76512aa7`) that upstream
  cmux pins. Only its VT engine (`libghostty-vt`) is built; the macOS GUI app parts of
  that tree are unused. The submodule pointer itself stays pinned to that exact
  upstream commit (so a fresh clone can always fetch it from the real
  `manaflow-ai/ghostty` remote); local modifications live as patch files in
  `patches/`, applied by `scripts/bootstrap.sh` after `submodule update`. See
  `patches/*.patch` for what each one does and why.
- `daemon/remote/` — vendored from the same
  `manaflow-ai/cmux@adc48877acd03a000da1660006713ac9f81ed611`, subdirectory
  `daemon/remote/`, plus selective re-sync cherry-picks documented below and in
  [`UPSTREAM.md`](./UPSTREAM.md). This is `cmuxd-remote`, upstream's own Go daemon
  for durable remote PTYs over SSH — already cross-compiles cleanly for
  `linux/{amd64,arm64}`. `mux-core/src/remote_pty.rs` and
  `mux-tui/src/ssh_bootstrap.rs` are new Rust code that builds it, uploads it,
  and speaks its NDJSON RPC protocol.

## Licensing

- The upstream `cmux` repository (including the `mux/` and `daemon/remote/`
  subtrees) is licensed GPL-3.0-or-later, with a commercial-license alternative
  available from Manaflow, Inc. (see `LICENSE`, copied verbatim from upstream).
  `mux/Cargo.toml` declares `license = "MIT"` at the package level, but there is no
  separate `LICENSE` file inside `mux/` or `daemon/remote/` overriding the
  repository-wide grant, so the GPL-3.0-or-later terms govern these vendored
  copies unless/until Manaflow states otherwise.
- `ghostty` (the submodule) is MIT-licensed; see `ghostty/LICENSE`.

## Anchor history

Append-only. Do not rewrite prior rows when re-syncing.

| Date | Event | Upstream SHA | Integrated | Skipped | Deferred | Notes |
|------|-------|--------------|------------|---------|----------|-------|
| 2026-07 (initial) | Vendor `mux/` + `daemon/remote/` | `adc48877acd03a000da1660006713ac9f81ed611` | — | — | — | Original Linux-port anchor |
| 2026-07-23 | Classification + batch 1 PATH fix (#29) | Classified against `7652d3b1cf24b86188d8d04efe60dd6d317b39d1`; integrated `d19f59aa2` | 1 | 14 | 13 | Full table in `UPSTREAM.md`. `mux/` still at anchor + port commits; `daemon/remote/` = anchor + PATH cherry-pick |
| 2026-12-07 | Batch 2 control verbs (#213) | Ported `f452ddbd5` | 2 | 14 | 12 | Adapted to mattyx naming; additive, PROTOCOL_VERSION stays 8 |
| 2026-12-08 | Batch 3 ssh PTY input loss (#216) | Ported `c914b23a2` | 3 | 14 | 11 | Go daemon cherry-pick-adapt + Rust client port; CLI reconnect-filter hunks skipped |

**Current code anchors**

| Tree | Base vendor SHA | Plus |
|------|-----------------|------|
| `mux/` | `adc48877a` | Linux-port commits only (hooks, sessions CLI, etc.) + ports of upstream `f452ddbd5` (#213) and `c914b23a2` (`remote_pty.rs` client half, #216) |
| `daemon/remote/` | `adc48877a` | Cherry-pick `d19f59aa2` (remote PTY PATH) + port of `c914b23a2` (#216) |
| `ghostty/` submodule | `a78fe53ef` | `patches/*.patch` via bootstrap |

## Re-sync cadence

Monthly (or sooner if a known-fixed upstream bug bites us): follow the procedure
in [`UPSTREAM.md`](./UPSTREAM.md). Goal: keep the classification table honest so
contributors can see at a glance whether a release is "up to date with upstream
@ X" or deliberately behind.

## What was NOT touched

Nothing in `/home/matc/Projects/cmux` (the original checkout) was modified. All
Linux-port work happens in this repository only.
