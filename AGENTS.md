# mattyx — agent + contributor notes

This file is for AI coding agents (Claude Code, Codex, Pi, Aider, Antigravity) **and** for human contributors. It pins the toolchain and calls out the gotchas you'll hit on a fresh build.

## Pinned toolchain (non-negotiable)

| Tool | Version | Why |
|------|---------|-----|
| **rust** | **1.97.0** | The CI-tested version in `pr-build.yml` and `release.yml`. Bumping the pin requires a dedicated toolchain-bump PR; do not bump without a corresponding toolchain bump PR. Use `dtolnay/rust-toolchain@1.97.0` (or `rustup toolchain install 1.97.0 && cargo +1.97.0 …`). |

*(Prebuilt VT engine & committed bindings, issues #238–#241)*: `ghostty-vt-sys/build.rs` downloads and SHA-256-verifies the prebuilt `libghostty-vt` static library published by `.github/workflows/vt-libs.yml` (the sole remaining consumer of pinned Zig 0.15.2), and compiles the checked-in `mux/crates/ghostty-vt-sys/src/bindings.rs`. Neither Zig, `bindgen`, `clang`/`libclang`, nor a `ghostty/` submodule checkout is required to build or test `mtyx`.

## First build

```bash
# Option A: convenience release build (routes through `cargo +1.97` when rustup is present)
./scripts/bootstrap.sh

# Option B: standard cargo workflow directly in mux/
cd mux && cargo build
```

## Build / `ghostty-vt-sys/build.rs` notes

- **Air-gapped / vendored builds:** Set `MTYX_VT_LIB_DIR=/path/to/dir` containing the target's prebuilt archive (`libghostty-vt-<target>.a` on Linux/macOS or `ghostty-vt-static-<target>.lib` on Windows — or the raw `libghostty-vt.a` / `ghostty-vt-static.lib` filename) to skip the HTTPS download. `build.rs` still verifies the archive's SHA-256 against `<file>.sha256` (if present) or the pinned digest table.
- **Regenerating FFI bindings (out-of-band only):** When bumping the `ghostty/` gitlink or changing a C-header patch under `patches/`, run `./scripts/regen-vt-bindings.sh` (and verify with `./scripts/regen-vt-bindings.sh --check`), plus tag a new `ghostty-vt-*` release so `.github/workflows/vt-libs.yml` publishes matching static archives.

## Cargo / repo conventions

- Workspace is under `mux/` (`mux/Cargo.toml`). Run `cargo` from there, not from the repo root.
- No CI exists for PRs. There is no GitHub Actions workflow that catches Rust 1.75 breakage on push; the only check is `./scripts/bootstrap.sh && cargo build` (and the release.yml workflow on tag pushes, which only builds — it does not lint).
- The repo is a Linux port vendoring from `manaflow-ai/cmux`. Preserve the upstream of `mux/crates/ghostty-vt-sys/include/ghostty` unchanged across rebases.
- `Cargo.lock` version is **3** (current cargo 1.97+ still emits v3 by default; v4 is opt-in via `package.resolver = "3"` or `[cargo-new] version = "4"`). Don't bump it.

### Versioning (issue #71) — do NOT bump a version by hand

**The pushed `v*` tag is the only source of truth for a release version.** There is no manual bump step; adding one back is a regression. `mtyx --version` reported `0.1.0` for seventeen tagged releases precisely because it read `CARGO_PKG_VERSION` and relied on a human remembering.

`mux/crates/mux-core/build.rs` resolves the version at build time and bakes it in as `mux_core::VERSION` (a `rustc-env` constant, so it travels with the binary and needs no git or manifest at run time), in this order:

1. **`$MTYX_VERSION`** — `release.yml` sets it from `GITHUB_REF_NAME` minus the leading `v`. Authoritative for a release.
2. **`git describe --tags`** — `0.17.2` on an exact tag, `0.17.2-14-gabc1234` off one, `-dirty` appended for local modifications. This is what dev builds get.
3. **`CARGO_PKG_VERSION` + `-g<sha>`** — a repo with no tag reachable from `HEAD`. This is the *normal* case in CI, not an edge case: `actions/checkout` grafts a depth-1 clone, so no tag is an ancestor of `HEAD` even when tag refs were fetched.
4. **`CARGO_PKG_VERSION`** — no-git fallback (source tarball). `version` in `[workspace.package]` is a floor for tiers 3 and 4 only; `release.yml` rewrites it to match the tag before building, so it never needs a manual edit.

Consequences worth knowing before you touch any of this:

- **Read `mux_core::VERSION`, never `env!("CARGO_PKG_VERSION")`,** anywhere a version is shown to a user or sent to a peer (`-V`, the socket `identify` reply, the `-ldflags` stamp on the cross-compiled `mtyxd-remote`).
- **Dirtiness ignores submodules.** `bootstrap.sh` patches `ghostty/` on every checkout, so a plain `git describe --dirty` would mark *every* build dirty, CI included. `build.rs` uses `git status --ignore-submodules=all` instead.
- **`build.rs` lists its `rerun-if-changed` inputs explicitly** (`build.rs`, `.git/HEAD`, `.git/packed-refs`, `.git/refs/tags`) because emitting any one of them opts out of cargo's default whole-package watch. Drop the git refs and an incremental rebuild after tagging silently reuses the stale version. Only paths that exist are emitted — cargo treats an unstattable path as permanently dirty and would rerun the script on every build.
- **Every tier keeps a leading semver triple**, which is the invariant `version_is_not_the_stale_placeholder` pins; only the suffix marking a build as *not* a release varies. Never resolve with `describe --always`: its bare-SHA fallback (`79e84a4`) drops the triple entirely, which is what broke PR CI on the first cut of this.
- **release.yml fails the release** if the built binary's `--version` disagrees with the tag, so this cannot break silently again.

## LLM harness hooks (under `mux/crates/mux-tui/src/`)

The binary subcommands `antigravity`, `codex`, `grok`, `pi`, `aider` (and the existing `claude` on main) all install hooks by reading a config file (or writing a wrapper/extension), merging in our entries, and writing it back. They share parsing/writing helpers and a `--uninstall`/`--global` flag pair.

**Editing one of these files?** Consider a refactor PR first — there's substantial duplication across them (load-or-default JSON, write-pretty, `--uninstall`/`--global` parse, the `MTYX-START`/`MTYX-END` block rewriter). A `hook_merge` module with `load_or_default<T>`, `save_pretty<T>`, `parse_flags(&[String]) -> (bool, bool)`, and `replace_marked_block(path, start, end, content)` would collapse ~200 lines of duplication.

**Security gotchas these files all share (review checklist):**

- **Agents dispatching into mtyx panes should pass `--shell fish` (or `auto`) to `mtyx send`** so shell-aware sanitisation resets the pane's input buffer before metacharacter-leading text (issue #35); default stays `raw`/verbatim.

- **JSON parse errors must propagate, not silently `unwrap_or_default()`.** A schema-drift user config should not be silently overwritten with `Default::default() + our hooks`.
- **Symlink check before write.** `fs::write` on a symlink path overwrites the *target*, not the symlink. Use `fs::symlink_metadata` to detect, or `OpenOptions::new().custom_flags(libc::O_NOFOLLOW)` to fail open.
- **Toml edits use line-by-line checks, not `String::contains()`.** A key like `docs.codex_hooks = true` would false-positive-match `contains("codex_hooks = true")`.
- **Shell-exec escapes arg arrays.** When emitting shell scripts or Node `exec()` calls, use `execFile(cmd, [args], cb)` with an arg array — never string-interpolate an env-var value into a shell command.

## Output style for this repo

- Keep `git diff` clean and minimal — no whitespace-only churn.
- Use `cargo check`, not `cargo build`, for fast iteration.
- Never commit `.tools/`, `mux/target/`, `.venv/`, or anything in `.gitignore`.
- Commit messages: `type(scope): short description` — types: `feat`, `fix`, `refactor`, `docs`, `chore`, `test`.

## Known issues / follow-ups

- The hook-file duplication noted above is the highest-priority refactor.
- The `claude_hook.rs` `map_or(true, ...)` rewrite (PR #1) will trip `clippy::unnecessary_map_or` and `clippy::manual_is_multiple_of` under Rust 1.96+ — the `// allow(clippy::unnecessary_map_or)` workaround is fine for now, but a cleaner alternative is `.is_some_and(|list| !list.is_empty())` which works on Rust 1.75.
- PRs are now auto-gated by `.github/workflows/pr-build.yml` (pinned to Rust 1.97.0; runs `cargo check -p mux-tui`, `cargo test -p mux-tui`, and `cargo test -p mux-core` across Linux x86_64/aarch64, macOS aarch64, and Windows x86_64). Tag-push releases remain owned by `.github/workflows/release.yml`, and prebuilt `libghostty-vt` archives are owned by `.github/workflows/vt-libs.yml`.
