# mtyx

`mtyx` is the Rust TUI multiplexer in this repository. It keeps a tmux-style tree of workspaces, screens, split panes, and tabs, uses Ghostty's VT engine for PTY state, and exposes the same state over a JSON-lines control socket for attach clients and other frontends.

## Documentation

- [Docs index](docs/README.md)
- [Getting started](docs/getting-started.md)
- [Concepts](docs/concepts.md)
- [Keyboard](docs/keyboard.md)
- [Mouse](docs/mouse.md)
- [Configuration](docs/configuration.md)
- [Control socket protocol](docs/protocol.md)
- [Browser panes](docs/browser-panes.md)

## Build

Builds need only a Rust toolchain (1.97+) and `curl` (or `MTYX_VT_LIB_DIR` pointing at a local prebuilt archive for offline builds). `ghostty-vt-sys/build.rs` fetches and SHA-256-verifies the prebuilt `libghostty-vt` static archive automatically and compiles the committed FFI bindings — no Zig, `clang`/`libclang`, or `ghostty` submodule checkout is required.

```bash
cd mux
cargo build -p mux-tui
```

## Run

```bash
cd mux
cargo run -p mux-tui
cargo run -p mux-tui -- --session agents
cargo run -p mux-tui -- --headless --session agents
cargo run -p mux-tui -- attach --session agents
```

The default session is `main`. Default sockets live at `$TMPDIR/mtyx-<uid>/<session>.sock`; use `--socket <path>` for an explicit path. Detach from an attached TUI with prefix `d`, which is `Ctrl-b d` by default.

Use `--term <value>` to set `TERM` for child PTYs. Without it, children get `xterm-256color`; `MTYX_MUX_TERM` can override the process default in the surface layer.

## Development

```bash
cd mux
cargo test
```

The smoke scripts expect a built `mtyx` binary unless `MTYX_MUX_BIN` is set.

```bash
cd mux
cargo build -p mux-tui
python3 scripts/smoke-tui.py
python3 scripts/smoke-attach.py
```
