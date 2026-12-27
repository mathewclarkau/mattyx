//! mtyx: a tmux-like terminal multiplexer TUI.
//!
//! Runs the mux core (workspaces → split panes → tabs on real PTYs,
//! terminal state from mux-vt) with a Ratatui frontend, and always
//! exposes the JSON control socket so external frontends can attach.
//! A normal `mtyx` start spawns a detached headless daemon (or reuses a
//! live one) and attaches the TUI as a client, so prefix `d` detaches
//! without killing the session (issue #107). `mtyx attach` is the same
//! client path against an already-running socket. `--headless` is the
//! foreground server used by scripts and the daemon child itself.

mod agents;
mod aider_hook;
mod answer;
mod antigravity_hook;
mod app;
mod browser_input;
mod claude_hook;
mod cli;
mod clipboard;
mod codex_hook;
mod completions;
mod config;
mod desktop_notify;
mod finder;
mod git_info;
mod grok_hook;
mod help;
mod hook_merge;
mod host_colors;
mod inbox;
mod keys;
mod machine;
mod mcp;
mod opencode_hook;
mod pi_hook;
mod plugin;
mod plugin_host;
mod self_update;
mod session;
mod session_manager;
mod session_picker;
mod skill_content;
mod socket_watchdog;
mod ssh_bootstrap;
mod theme;
mod ui;
mod update_check;
#[cfg(windows)]
mod win_console;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Context;
use mux_core::{Mux, SurfaceOptions};
use session::{RemoteSession, Session};

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_signal(_: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::Release);
}

/// Transition shim (rename compat): map every cmux-era `CMUX_*` env var
/// onto its canonical `MTYX_*` spelling, but only where the `MTYX_*`
/// counterpart is not already set, so an explicit new-name value always
/// wins. Runs before anything else in `main` so every downstream
/// `MTYX_*` read (socket discovery, config, plugin paths, hook
/// installers, the env inherited by PTY children) sees the merged view.
/// Build-time-only variables such as `MTYX_VERSION` are handled by the
/// build scripts' own fallbacks, not here.
fn honor_legacy_env() {
    for (name, value) in legacy_env_pairs(std::env::vars()) {
        if std::env::var_os(&name).is_none() {
            std::env::set_var(&name, &value);
        }
    }
}

/// Pure core of [`honor_legacy_env`]: from an env var stream, the
/// `(MTYX_*, value)` pairs implied by each `CMUX_*` entry. Split out so
/// the mapping is unit-testable without mutating process env.
fn legacy_env_pairs(vars: impl Iterator<Item = (String, String)>) -> Vec<(String, String)> {
    vars.filter_map(|(key, value)| {
        let suffix = key.strip_prefix("CMUX_")?;
        Some((format!("MTYX_{suffix}"), value))
    })
    .collect()
}

pub(crate) fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::Acquire)
}

/// Issue #98: restore the default SIGPIPE disposition for
/// control-socket CLI invocations. Rust starts with SIGPIPE ignored, so
/// a write to a pipe whose reader exited (`mtyx read-screen --surface X
/// | head -1`) surfaces as an EPIPE error — and through `println!`
/// (list-sessions, subscribe, the JSON envelopes) as a panic, exit
/// 101. With the default disposition the kernel ends the process
/// quietly with SIGPIPE instead (the shell's 141, matching `head`'s own
/// convention). Installed only on the CLI paths (cli::run and the
/// --session-list --json dump): the TUI/server keep SIG_IGN so a dead
/// client socket stays a handled EPIPE error, never a signal death,
/// and PTY children spawned in server mode inherit an unchanged
/// disposition. A no-op on Windows, where a closed pipe is a regular
/// write error.
#[cfg(unix)]
pub(crate) fn reset_sigpipe_default() {
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(windows)]
pub(crate) fn reset_sigpipe_default() {}

/// Install the terminate-shutdown hook: SIGTERM/SIGINT/SIGHUP on unix;
/// CTRL_C/CTRL_BREAK/CTRL_CLOSE via `SetConsoleCtrlHandler` on Windows
/// (routed to the same `SHUTDOWN_REQUESTED` flag, so the shutdown path
/// below is shared verbatim). The handler only flips the flag — the
/// main loops poll it, so everything stays async-signal-safe.
#[cfg(unix)]
fn install_signal_handlers() {
    unsafe {
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        // A detached session daemon (issue #107) must survive the
        // terminal closing. setsid keeps it out of the client's
        // session; ignoring SIGHUP covers a hangup that still arrives
        // (the pre-exec ignore is replaced by this call after exec).
        // Foreground `--headless` still shuts down on SIGHUP.
        let detached = std::env::var_os("MTYX_DETACHED").is_some()
            && std::env::args().any(|arg| arg == "--headless");
        if detached {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
        } else {
            libc::signal(libc::SIGHUP, handle_signal as *const () as libc::sighandler_t);
        }
    }
}

#[cfg(windows)]
fn install_signal_handlers() {
    use windows_sys::Win32::System::Console::{
        SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT,
    };

    unsafe extern "system" fn handler(ctrl_type: u32) -> i32 {
        if matches!(ctrl_type, CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT) {
            SHUTDOWN_REQUESTED.store(true, Ordering::Release);
            // Handled: ask the OS not to also terminate us before the
            // main loop finishes its graceful pass.
            1
        } else {
            0
        }
    }

    unsafe {
        // Failure is non-fatal (same posture as the unix path, where a
        // failed signal(2) is silently ignored): worst case Ctrl-C gets
        // the OS default handling.
        SetConsoleCtrlHandler(Some(handler), 1);
    }
}

const USAGE_PRE: &str = "\
mtyx - pure-Rust agent-aware terminal multiplexer

USAGE:
  mtyx [OPTIONS]           Start a session daemon and attach the TUI (or attach if live)
  mtyx attach [OPTIONS]    Attach to an existing session's socket
  mtyx <verb> [OPTIONS]    Run one control-socket command
  mtyx workspace-color <name> <color>  Set a named workspace colour
  mtyx claude <subcommand> Claude Code hook integration (see below)
  mtyx antigravity <install-hooks|install-skill>  Antigravity CLI hook integration (see below)
  mtyx codex <install-hooks|install-skill>        Codex CLI hook integration (see below)
  mtyx pi <install-hooks|install-skill>           Pi agent extension integration (see below)
  mtyx aider install-hooks        Aider wrapper integration (see below)
  mtyx grok <install-hooks|install-skill>         Grok CLI hook integration (see below)
  mtyx opencode <install-hooks|install-skill>     opencode plugin integration (see below)
  mtyx agents <list|install>     Manage all agent hook integrations (see below)
  mtyx plugin <subcommand> Manage mtyx-plugin.toml manifests (see below)
  mtyx ssh <host> [OPTS]   Open a remote workspace over SSH (see below)
  mtyx machine <subcommand>  Manage saved SSH machines (see below)
  mtyx mcp [OPTIONS]       Run the native MCP stdio server against a session
  mtyx update [--check]    Update mtyx to the latest release (or check only)

OPTIONS:
  --session <name>   Session name (default: main). Determines the socket path.
  --socket <path>    Explicit control socket path.
  --machine <label>  Route the verb to a saved SSH machine (see MACHINES
                     below) instead of the local socket. No TUI.
  --headless         Run only the control socket, no TUI.
  --term <value>     TERM for child shells (default: xterm-256color).
  --apply-local-config
                    Attach only: overlay the local mux.local.toml/mux.json
                    (theme, tabs, sidebar, keys) on top of the server config.
  --config <path>    Attach only: explicit local overlay file (overrides
                    $MTYX_LOCAL_CONFIG and the XDG defaults).
  --show-local-config-resolution
                    Attach only: print which local config would apply and
                    how many keys it overrides, then exit without attaching.
  --print-resolved-config
                    Attach only: fetch the server's resolved presentation
                    chrome, layer the local overlay on top (requires
                    --apply-local-config), print the merged chrome as JSON,
                    and exit without starting the TUI. For inspecting
                    overlay layering without a live terminal.
  --session-list     Attach only: discover sessions and either print them
                    (--json) or open the interactive picker instead of
                    attaching directly.
  --json             With --session-list: print the discovered sessions as
                    JSON (one object per session, including socket_path)
                    and exit without attaching.
  -V, --version      Print the mtyx version and exit.
  -h, --help         Show this help.

SESSION PICKER  (mtyx attach --session-list, without --json)
  Lists every discovered mtyx session (newest first) and lets you pick one
  to attach in-process. Stale (unconnectable) sessions are shown grey and
  labelled [unreachable]. Exit codes: 0 clean quit, 1 after a destructive
  kill + quit, 2 Ctrl-C, 0 on attach (then the normal attach/detach flow).
    ↑/↓ or j/k  move focus        Enter  attach to focused (live only)
    x  kill focused session (y/N)    s  kill every stale session (y/N)
    n  new session (inline name)     r  rename focused session (inline)
    q / Esc  quit                    Ctrl-C  abort (exit 2)

KEYS (prefix: Ctrl-b)
  c  new tab in pane   B    new browser tab    n/p  next/prev tab
  1-9  select tab
  %  split right       \"  split down          x    close tab
  ,  rename pane       $    rename workspace
  Tab  next screen     S    session manager
  h/j/k/l or arrows    move focus              d    detach (session keeps running)
  w  next workspace    W    new workspace       s    toggle sidebar
  <  browser back      >    browser forward     r/u  browser reload/edit URL
  ?  show key binding help
  Ctrl-b  send a literal Ctrl-b

MOUSE
  Right-click a pane for rename/new tab/split/close; right-click a
  sidebar workspace or a status-bar screen for rename/close. Click
  tab-bar entries to switch tabs (+ for a new tab), and status-bar
  screen entries to switch screens (+ for a new screen).

CLI VERBS
";

// The verb list between USAGE_PRE and USAGE_POST is generated by
// usage() from cli::VERBS so a newly added verb can never drift out of
// --help (the pre-D4 hand-written list silently omitted four verbs).

const USAGE_POST: &str = "\n\
FLAG SYNTAX (issue #98)
  Every verb flag accepts `--flag value` and `--flag=value`
  interchangeably, in any position relative to positionals (so
  `screenshot <file> --surface 1` and `--surface 1 <file>` are the
  same command). A bare `--` ends flag parsing: everything after it
  is a positional, never a flag. With `--json`, errors return a
  machine-readable `{\"ok\":false,\"error\":{...}}` envelope on stdout
  (exit codes unchanged).

SHORTHAND ALIASES (issue #91)
  ls -> list-workspaces    new -> new-workspace    at -> attach
  read -> read-screen      shot -> screenshot
      Rewritten to the canonical spelling before dispatch (exact
      whole-word match on the verb only, so `list-sessions`, `new-tab`,
      `attach-surface` etc. are never shadowed). Output — including
      `--json` — is byte-identical to the long form.

SEND
  mtyx send --surface <id> --text <text> [--shell auto|fish|bash|zsh|sh|nu|raw]
            [--no-confirm] [--timeout-ms N]
      Writes input to a PTY surface (stdin is used when neither --text nor
      --bytes is given). --shell enables shell-aware sanitisation (issue
      #35): with fish/bash/zsh/nu, a leading newline is prefixed when the
      text starts with a shell metacharacter ($, !, quote, bracket, ~, #)
      or contains an unclosed quote, so '$ pwd\n' is typed literally
      instead of being interpreted by the shell's line editor. auto
      resolves the pane's shell from /proc on Linux. Default: raw
      (verbatim passthrough, unchanged from before).
      Confirmed input (issue #88) is the DEFAULT: the command exits 0 only
      after the daemon observes the input consumed (the surface echoed or
      advanced, or the child exited) within --timeout-ms (default 5000).
      --no-confirm restores fire-and-forget. Against a daemon without the
      input-ACK capability (protocol < 7) a confirmed send fails with
      legacy_host_receipt_rejected instead of silently downgrading;
      oversized confirmed input (over 1 MiB) fails with oversized_input.

WAIT-FOR (issue #212)
  mtyx wait-for --surface <id> --pattern <regex> --timeout-ms N [--new-only]
      Blocks until the regex matches the pane's plain text (exit 0), or the
      timeout elapses (exit 1). By default the WHOLE screen is searched —
      scrollback included, so a pattern from an earlier turn can match
      immediately. --new-only ignores everything on screen when the command
      starts and matches only output produced after it (the search starts at
      the first row that differs from that snapshot). With --json the reply
      carries that new text in `text` plus `new_only: true`. An older
      daemon ignores the flag and runs the full-screen scan.

LAYOUT EXPORT/APPLY (issue #76)
  mtyx layout-export --workspace <name-or-id> --output <file>.json
      Save one workspace's tab/pane/agent-argv topology as versioned JSON
      (schema 1, see spec/layout-schema.md). Client-side atomic write
      (tmp + rename); symlinked outputs are refused.
  mtyx layout-export-all --output-dir <dir>
      Save every workspace in the session as <dir>/<name>.json (mkdir -p).
  mtyx layout-apply --input <file>.json --workspace <name>
      Replay a saved layout: the workspace is created if missing; applying
      onto an existing name is refused (close it first or pick a new
      name). Panes spawn with the recorded argv/env/cwd; a failure aborts
      loudly naming the pane (index + pane-id).
  mtyx new-tab [--pane N] [--cwd P] [--env K=V,...] --exec -- <argv...>
  mtyx split --pane N --dir <right|down> [--env K=V,...] --exec -- <argv...>
      Spawn with an explicit command (agent start): everything after the
      literal `--` that follows --exec is the verbatim argv, so --exec
      must be the LAST flag. --env is a comma-separated K=V list.
      Layout-export records these argv/env pairs; for remote sessions
      compose `layout-apply` against the remote socket with a follow-up
      `mtyx attach --apply-local-config`.

SCREENSHOT (issue #84)
  mtyx screenshot --surface <id> <file>
  mtyx screenshot --surface <id> --output <file>
      Write a surface's visible text to <file> — the exact bytes
      `mtyx read-screen --surface <id>` prints to stdout (the same
      read-screen request; there is no separate server command).
      Client-side atomic write (tmp + rename); symlinked outputs are
      refused. Exit codes: 0 ok · 1 server/file error · 2 bad flags ·
      3 connect failure.

AGENT DETECTION
  mtyx detect-agent --surface <id>
      Ambiently detect which AI agent is running in a pane (issue #78):
      walks the pane PTY's process tree (/proc comm/cmdline) and scrapes
      the visible screen against the pattern registry. Prints
      `<surface> <agent> <confidence> <evidence>` (agent is one of 16
      bundled names — claude, codex, pi, opencode, cursor, aider, grok,
      devin, droid, amp, copilot, kilo, qoder, kiro, gemini, cline (see
      `mtyx agent-pattern list`) — unknown, or any user-added name;
      confidence is high/medium/low or none). The
      result is cached and surfaces in `list-workspaces` as agent_name.
  mtyx detect-agents
      Detection on every pane in one call: `<surface> <agent>` rows
      (the issue's `agent detect-batch`; --json prints
      {\"agents\":{\"<surface>\":\"<agent>\"}} — keys are surface ids).
      Issue #140: --json also carries an additive {\"detections\":{...}}
      map (state/source/confidence/evidence per surface), and the human
      rows grow to `<surface> <agent> <state> <source>` when it is
      present.
  mtyx agent-pattern <add|list|remove>
      Manage the live detection registry. add: `mtyx agent-pattern add
      <name> --pattern <marker> [--kind process|screen] [--confidence
      high|medium|low] [--case-insensitive]`. Patterns are
      substring/glob ('*' wildcard), NOT regex; process patterns match
      whole argv tokens (a bare `pi` pattern never matches `spider`).
      kind defaults to screen; confidence defaults to medium. Bundled
      patterns for the top-6 agents ship in agents.json and cannot be
      removed. Custom patterns live for the daemon's session (v1).
  Config: [[agent_detection]] in mux.toml (or \"agent_detection\" in
      mux.json) — `enabled = true|false` (default true) and
      `min_confidence = \"high\"|\"medium\"|\"low\"` (default \"low\"). With
      detection disabled, the detect verbs error with
      `agent detection disabled by configuration`.

AGENT STATE (issue #75)
  mtyx report-agent [--surface <id>] --state <idle|working|blocked|done|unknown>
                    [--source <detected|socket|hook>] [--agent-session <id>]
                    [--agent <name>] [--message <text>]
      Agent self-report. --surface defaults to $MTYX_MUX_SURFACE (set in
      every pane, so an agent can report from inside its pane) and
      --source defaults to socket (hook reports keep authority).
  mtyx list-agents [--surface <id>] [--state <state>]
      Every pane with a report: surface, state, source, session, agent
      name, last message. JSON via --json (includes updated_at_ms).
  mtyx agent-read --target <name-or-surface-id>
                   [--source visible|recent|recent-unwrapped] [--lines <n>]
      Read an agent's pane by name; tails the last N lines (default 40).
  mtyx agent-send --target <name-or-surface-id> --text <text> [--shell <mode>]
      Type text into an agent's pane WITHOUT Enter; submit separately
      (e.g. mtyx send --surface <id> --text \"\" --send-cr 1).
  mtyx wait-agent-status --target <name-or-surface-id>
                         --status <state> --timeout <ms>
      Block until the agent reaches --status; prints the pane text,
      exit 1 on timeout. --timeout 0 = single immediate check.

RENAME-SESSION
  mtyx rename-session --old <name> --new <name> [--json]
      Renames a live mtyx session in place: moves its .sock/.pid to the new
      name, updates the session name, reparents the snapshot file, and keeps
      the SAME daemon serving at the new path (the listener is never rebound
      — rename(2) reparents the socket dirent while the kernel keeps it
      bound). A live target is refused; a stale target is cleared first.
      Exit codes: 0 success · 1 source not found / server error · 2 bad/missing
      flags, invalid name, or target already live · 3 connect failure.
      Lifetime guarantee (AC4): EXISTING panes keep the MTYX_MUX_SOCKET they
      inherited at spawn (the old path) for their lifetime — this is
      intentional, not a bug. Panes spawned AFTER the rename inherit the new
      path. See the server.rs docstring for the mechanism and the watchdog
      caveat (a SIGKILL after rename is cleaned by the next serve()/kill-stale).

KILL-STALE
  mtyx kill-stale [--dry-run] [--json]      (alias: mtyx gc)
      Removes stale session `.sock`/`.pid` pairs — sessions whose daemon is
      gone (the socket no longer accepts a connection). Live sessions are
      never touched, and snapshots are never deleted.
      --dry-run lists what WOULD be removed and removes nothing (with
      --json: {\"ok\":true,\"dry_run\":true,\"cleaned\":0,\"stale\":[{session,
      socket, pid}]}). Without --dry-run the JSON is {\"ok\":true,
      \"cleaned\":<n>}. Exit 0 in both modes.
      Stale pairs are also swept automatically at daemon startup and lazily
      on human-readable `mtyx list-sessions` (pass `--no-gc` — or the
      equivalent `--gc 0` — to keep stale rows without reaping, or
      `mtyx --json list-sessions --gc` to reap and include `\"swept\": <n>`
      in the JSON output). The lazy reap only touches pairs inside the
      canonical/legacy runtime dirs: with an explicit `--socket` pointing
      elsewhere those rows are reported but never unlinked.

CLAUDE CODE HOOK INTEGRATION
  mtyx claude install-hooks [--uninstall]
      Wires ~/.claude/settings.json's hooks to call `mtyx claude hook`
      on every lifecycle event, merged alongside any hooks already there.
  mtyx claude install-skill [--uninstall] [--global]
      Installs the orchestration skill to .claude/skills/mtyx-orchestration/SKILL.md
      (or ~/.claude/skills/mtyx-orchestration/SKILL.md if --global).
  mtyx claude sessions
      Lists recorded Claude Code sessions (session id, cwd, last event).
  mtyx claude resume <session-id>
      Opens a new pane in the recorded cwd and runs `claude --resume`.
      `claude` comes from $MTYX_CLAUDE_BIN, else your login shell's PATH
      ($SHELL -lc, then -ilc); an unresolvable or immediately-exiting
      `claude` is reported as an error, not a vanished pane.
  mtyx claude hook
      Not for interactive use — this is what install-hooks points Claude
      Code's own hook config at.

ANTIGRAVITY CLI INTEGRATION
  mtyx antigravity install-hooks [--uninstall] [--global]
      Installs hooks into .agents/hooks.json (or ~/.gemini/config/hooks.json if --global)
      to automatically report state changes to mtyx.
  mtyx antigravity install-skill [--uninstall] [--global]
      Installs the orchestration skill to .agents/skills/mtyx-orchestration/SKILL.md
      (or ~/.gemini/antigravity-cli/skills/mtyx-orchestration/SKILL.md if --global).

CODEX CLI INTEGRATION
  mtyx codex install-hooks [--uninstall] [--global]
      Installs hooks into .codex/hooks.json (or ~/.codex/hooks.json if --global) and
      enables hooks feature in config.toml to report state to mtyx.
  mtyx codex install-skill [--uninstall] [--global]
      Installs the orchestration skill to .agents/skills/mtyx-orchestration/SKILL.md
      (or ~/.codex/skills/mtyx-orchestration/SKILL.md if --global).

PI AGENT INTEGRATION
  mtyx pi install-hooks [--uninstall] [--global]
      Installs TypeScript extensions into .pi/extensions/ (or ~/.pi/agent/extensions/
      if --global) to report state changes.
  mtyx pi install-skill [--uninstall] [--global]
      Appends the orchestration skill to .pi/APPEND_SYSTEM.md
      (or ~/.pi/agent/APPEND_SYSTEM.md if --global).

AIDER INTEGRATION
  mtyx aider install-hooks [--uninstall] [--global]
      Creates a wrapper script at .bin/aider (or ~/.local/bin/aider if --global)
      that wraps the real aider binary to report working/done state.

GROK CLI INTEGRATION
  mtyx grok install-hooks [--uninstall] [--global]
      Installs hooks into .grok/hooks/mtyx-agent-state.json (or
      ~/.grok/hooks/mtyx-agent-state.json if --global) in the schema Grok
      Build actually loads, so panes report working/idle/blocked/done.
  mtyx grok install-skill [--uninstall] [--global]
      Installs the orchestration skill to .agents/skills/mtyx-orchestration/SKILL.md
      (or ~/.grok/skills/mtyx-orchestration/SKILL.md if --global).

OPENCODE INTEGRATION
  mtyx opencode install-hooks [--uninstall] [--global]
      Installs a TypeScript plugin into .opencode/plugin/mtyx.ts (or
      ~/.config/opencode/plugin/mtyx.ts if --global) to report state changes.
  mtyx opencode install-skill [--uninstall] [--global]
      Installs the orchestration skill to .opencode/skills/mtyx-orchestration/SKILL.md
      (or ~/.config/opencode/skills/mtyx-orchestration/SKILL.md if --global).

AGENT HOOK INTEGRATION
  mtyx agents list [--global]
      Lists installed status, version, timestamp, and path for all seven agents.
  mtyx agents install --all [--uninstall] [--global]
      Installs or removes every registered agent hook, continuing after failures.
  mtyx agents install --only <agent> [--uninstall] [--global]
      Installs or removes one registered agent hook.

PLUGIN LOADER (manifest + registry only; no execution yet)
  mtyx plugin list                       List installed plugins (read-only)
  mtyx plugin install <manifest-path>    Install a plugin from a mtyx-plugin.toml
  mtyx plugin uninstall <name>           Remove an installed plugin
  mtyx plugin enable <name>              Mark a plugin enabled
  mtyx plugin disable <name>             Mark a plugin disabled

      These verbs only manage on-disk manifest state and a small JSON
      registry under ~/.local/share/mattyx/plugins.json. Plugin *execution*
      (proxying `mtyx <plugin-name> <verb>` to a running plugin process,
      WASM/WASI sandboxing) is NOT implemented by this verb group and is
      deferred to a follow-up PR.

REMOTE (SSH) WORKSPACES
  mtyx ssh <host> [--name <workspace-name>] [--session <mux-session>]
      Opens a workspace whose tab is a shell on <host> instead of local.
      Builds and caches a mtyxd-remote binary for the remote's OS/arch
      the first time (needs Go on PATH), uploads it, and starts it in
      persistent mode: closing the tab detaches without killing the
      remote shell, and this session's own daemon restarting reattaches
      to it automatically (see mux/docs/getting-started.md).

MACHINES (issue #94, multi-machine SSH fleet)
  mtyx machine add <label> <user@host>
      Save an SSH destination under a short label. Persisted in the
      mattyx config dir (machines.json, 0600). Re-adding a label
      repoints it. SSH aliases from the config dir work; the target is
      passed to ssh verbatim.
  mtyx machine list [--json]
      List saved machines (one `<label>\t<target>` per line, or a JSON
      object {\"machines\":[{\"label\":...,\"target\":...}]}).
  mtyx machine remove <label>
      Forget a machine. Unknown label is an error.
  mtyx --machine <label> <verb> [args]
      Run a control verb against that machine's mux server over SSH
      (ssh -o BatchMode=yes <target> mtyx <verb> ...), with no TUI. The
      read/write trio - list-workspaces, send, read-screen - and every
      other verb work this way. A dropped transport is retried up to
      3 times (250ms, then 1s) before giving up.
      Failure is explicit: an unknown label prints `unknown machine
      '<label>'` and exits nonzero WITHOUT contacting any local socket,
      and a failed remote command exits with the remote's status - the
      verb is never silently re-run locally.
      Windows SSH hosts are out of scope.

UPDATE (issues #132, #133)
  mtyx update [--check]
      Download the latest GitHub release binary for this OS/arch, verify its
      SHA-256 against the release `<asset>.sha256` sidecar, verify
      `<staged> --version`, and atomically replace the running executable.
      With `--check`, only check and print the running and latest release
      versions without downloading or modifying anything.
      Refuses to overwrite symlinks (e.g. `ln -sf .../target/release/mtyx`)
      or read-only package-manager paths (e.g. `/usr/bin/mtyx`).
      SSH/remote `mtyxd-remote` binaries on remote hosts are out of scope for
      `mtyx update` — they re-upload automatically on the next
      `mtyx ssh <host>` after the local binary upgrades.

MCP SERVER
  mtyx mcp [--session <name> | --socket <path>] [--read-only]
      Run a native Model Context Protocol (MCP) JSON-RPC 2.0 server over
      stdin/stdout connected to a live mtyx session. Exposes agent-factory
      tools (list_workspaces, read_screen, read_agent, wait_agent_status,
      wait_for, list_notifications, spawn_agent, prompt_agent, send_input),
      session/surface resources (mtyx://session/<session>/tree and
      mtyx://surface/<id>/screen), and filtered resource subscriptions.
      With --read-only, write tools (spawn_agent, prompt_agent, send_input)
      are omitted from tools/list and rejected if called. Diagnostics go
      only to stderr; stdout carries exclusively JSON-RPC 2.0 frames.
";

/// Full help text. The CLI VERBS name list is generated from
/// `cli::VERBS` (the single source of truth) so a newly added verb can
/// never silently drift out of `--help`; the surrounding prose sections
/// stay hand-written because `VerbSpec` carries names + flags but no
/// usage text. Non-verb special-cases (`theme list`, `completions`)
/// trail the generated list as literals.
fn usage() -> String {
    let mut names: Vec<&str> = cli::VERBS.iter().map(|v| v.name).collect();
    names.sort_unstable();
    let mut out = String::from(USAGE_PRE);
    let mut col = 0usize;
    for (i, name) in names.iter().enumerate() {
        let mut token = name.to_string();
        if i + 1 < names.len() {
            token.push(',');
        }
        if col == 0 {
            out.push_str("  ");
            col = 2;
        } else if col + 1 + token.len() > 76 {
            out.push_str("\n  ");
            col = 2;
        } else {
            out.push(' ');
            col += 1;
        }
        out.push_str(&token);
        col += token.len();
    }
    out.push_str(
        "\n  theme list, completions\
         \n      (`mtyx pane worktree <create|list|remove>` also spells the pane-worktree-* verbs; issue #77)\n",
    );
    out.push_str(USAGE_POST);
    out
}

#[cfg(test)]
mod usage_tests {
    #[test]
    fn help_lists_every_verb() {
        let text = super::usage();
        let tokens: std::collections::HashSet<&str> = text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .filter(|t| !t.is_empty())
            .collect();
        for verb in super::cli::VERBS {
            assert!(tokens.contains(verb.name), "help text is missing verb {:?}", verb.name);
        }
    }
}

/// D1: rewrite the `mtyx agent` noun form onto the flat wire verbs.
///
/// - `agent start <name> [flags] -- <argv>` → `agent-start --name <name> [flags] --exec -- <argv>`
/// - `agent prompt <name> [text...] [--force]` → `agent-prompt --target <name> --text <joined> [--force]`
/// - `agent wait <name> [--status S] [--timeout N] [--require-transition]` →
///   `wait-agent-status --target <name> --status <S|blocked> --timeout <N|default> ...`
/// - `agent read <name> [--source S] [--lines N] [--force]` → `agent-read --target <name> ...`
/// - `agent list [--json]` → `agent-list [--json]`
///
/// `agent wait` defaults `--status blocked` (the factory alert case)
/// and `--timeout` to [`cli::DEFAULT_AGENT_WAIT_MS`] — the flat verb
/// requires `--timeout`, and supplying it here is what keeps the CLI's
/// read-timeout override tracking the real budget (a bespoke wait verb
/// would silently get the 10 s default and die on long waits).
/// Global flags before the noun (`--json`, `--socket`, ...) pass
/// through untouched via `args[..command_index]`.
fn rewrite_agent_verb(args: &[String], command_index: usize) -> Result<Vec<String>, String> {
    let mut out = args[..command_index].to_vec();
    let rest = &args[command_index + 1..];
    let take_name = |rest: &[String]| -> Result<String, String> {
        rest.first().filter(|name| !name.is_empty() && !name.starts_with('-')).cloned().ok_or_else(
            || {
                "agent <start|prompt|wait|read> needs the agent name as the first argument"
                    .to_string()
            },
        )
    };
    match rest.first().map(String::as_str) {
        Some("start") => {
            let name = take_name(&rest[1..])?;
            let tail = &rest[2..];
            let Some(sep) = tail.iter().position(|arg| arg == "--") else {
                return Err(
                    "agent start requires `-- <agent-cli...>` (the argv after -- is what runs)"
                        .to_string(),
                );
            };
            // Accept the `--exec --` spelling too: a `--exec` token
            // immediately before the separator is folded back in below,
            // so both noun spellings produce the same flat argv.
            let flags_end = if sep > 0 && tail[sep - 1] == "--exec" { sep - 1 } else { sep };
            let argv = &tail[sep + 1..];
            if argv.is_empty() {
                return Err("`--` must be followed by the agent command".to_string());
            }
            out.push("agent-start".to_string());
            out.push("--name".to_string());
            out.push(name);
            out.extend(tail[..flags_end].to_vec());
            out.push("--exec".to_string());
            out.push("--".to_string());
            out.extend(argv.to_vec());
        }
        Some("prompt") => {
            let name = take_name(&rest[1..])?;
            let mut text: Vec<String> = Vec::new();
            let mut flags: Vec<String> = Vec::new();
            for arg in &rest[2..] {
                if arg == "--force" || arg.starts_with("--force=") {
                    flags.push((*arg).clone());
                } else if arg.starts_with("--") {
                    return Err(format!(
                        "unknown flag {arg:?} for agent prompt (accepted: --force)"
                    ));
                } else {
                    text.push((*arg).clone());
                }
            }
            if text.is_empty() {
                return Err("agent prompt needs prompt text after the name".to_string());
            }
            out.push("agent-prompt".to_string());
            out.push("--target".to_string());
            out.push(name);
            out.push("--text".to_string());
            out.push(text.join(" "));
            out.extend(flags);
        }
        Some("wait") => {
            let name = take_name(&rest[1..])?;
            let tail = &rest[2..];
            out.push("wait-agent-status".to_string());
            out.push("--target".to_string());
            out.push(name);
            out.extend(tail.to_vec());
            // Defaults AFTER the passthrough so an explicit flag always
            // wins (the verb's parser rejects duplicates, so only add
            // what the caller did not pass).
            let has =
                |flag: &str| tail.iter().any(|a| a == flag || a.starts_with(&format!("{flag}=")));
            if !has("--status") {
                out.push("--status".to_string());
                out.push("blocked".to_string());
            }
            if !has("--timeout") {
                out.push("--timeout".to_string());
                out.push(cli::DEFAULT_AGENT_WAIT_MS.to_string());
            }
        }
        Some("read") => {
            let name = take_name(&rest[1..])?;
            out.push("agent-read".to_string());
            out.push("--target".to_string());
            out.push(name);
            out.extend(rest[2..].to_vec());
        }
        Some("list") => {
            out.push("agent-list".to_string());
            out.extend(rest[1..].to_vec());
        }
        _ => {
            return Err(
                "missing or unknown subcommand (want start, prompt, wait, read, or list); \
                 note: `mtyx agents` manages hook integrations — different command"
                    .to_string(),
            );
        }
    }
    Ok(out)
}

#[cfg(test)]
mod agent_verb_tests {
    use super::rewrite_agent_verb;

    fn rewrite(args: &[&str]) -> Result<Vec<String>, String> {
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        rewrite_agent_verb(&owned, 0)
    }

    fn ok(args: &[&str]) -> Vec<String> {
        rewrite(args).unwrap()
    }

    #[test]
    fn start_rewrites_to_agent_start_exec() {
        assert_eq!(
            ok(&["agent", "start", "demo", "--cwd", "/tmp", "--", "bash", "-c", "sleep 1"]),
            vec![
                "agent-start",
                "--name",
                "demo",
                "--cwd",
                "/tmp",
                "--exec",
                "--",
                "bash",
                "-c",
                "sleep 1",
            ]
        );
    }

    #[test]
    fn start_accepts_the_exec_separator_spelling() {
        assert_eq!(
            ok(&["agent", "start", "demo", "--env", "A=B", "--exec", "--", "pi"]),
            vec!["agent-start", "--name", "demo", "--env", "A=B", "--exec", "--", "pi"]
        );
    }

    #[test]
    fn start_requires_a_separator_and_argv() {
        assert!(rewrite(&["agent", "start", "demo", "bash"]).is_err());
        assert!(rewrite(&["agent", "start", "demo", "--"]).is_err());
        assert!(rewrite(&["agent", "start", "--cwd"]).is_err());
    }

    #[test]
    fn prompt_joins_variadic_text_and_passes_force() {
        assert_eq!(
            ok(&["agent", "prompt", "demo", "run", "the tests", "--force"]),
            vec!["agent-prompt", "--target", "demo", "--text", "run the tests", "--force"]
        );
        assert!(rewrite(&["agent", "prompt", "demo"]).is_err());
        assert!(rewrite(&["agent", "prompt", "demo", "hi", "--shell"]).is_err());
    }

    #[test]
    fn wait_defaults_status_blocked_and_timeout() {
        assert_eq!(
            ok(&["agent", "wait", "demo"]),
            vec![
                "wait-agent-status",
                "--target",
                "demo",
                "--status",
                "blocked",
                "--timeout",
                "60000",
            ]
        );
    }

    #[test]
    fn wait_preserves_explicit_status_and_timeout() {
        assert_eq!(
            ok(&[
                "agent",
                "wait",
                "demo",
                "--status",
                "done",
                "--timeout",
                "250",
                "--require-transition",
            ]),
            vec![
                "wait-agent-status",
                "--target",
                "demo",
                "--status",
                "done",
                "--timeout",
                "250",
                "--require-transition",
            ]
        );
    }

    #[test]
    fn read_and_list_rewrite_flat() {
        assert_eq!(
            ok(&["agent", "read", "demo", "--source", "recent-unwrapped", "--force"]),
            vec!["agent-read", "--target", "demo", "--source", "recent-unwrapped", "--force"]
        );
        assert_eq!(ok(&["agent", "list"]), vec!["agent-list"]);
        assert_eq!(ok(&["agent", "list", "--json"]), vec!["agent-list", "--json"]);
    }

    #[test]
    fn bare_or_unknown_subcommand_names_the_agents_hint() {
        for args in [&["agent"][..], &["agent", "nope"][..]] {
            let err = rewrite(args).unwrap_err();
            assert!(err.contains("start, prompt, wait, read, or list"), "got: {err}");
            assert!(err.contains("mtyx agents"), "hint at the hook manager: {err}");
        }
    }
}

#[derive(Clone)]
struct Args {
    attach: bool,
    session: String,
    socket: Option<PathBuf>,
    headless: bool,
    term: Option<String>,
    apply_local_config: bool,
    show_local_config_resolution: bool,
    print_resolved_config: bool,
    config: Option<PathBuf>,
    // Issue #63 L1: `mtyx attach --session-list [--json]` — discover
    // sessions and either dump them as JSON or open the interactive picker
    // before attaching. Parsed on the `attach` subcommand in parse_args.
    session_list: bool,
    json: bool,
}

/// mtyx version, resolved at build time from the release tag and baked
/// into the binary by `mux-core`'s build script. Surfaced by
/// `mtyx --version` / `mtyx -V` (issue #59), by the control socket's
/// `identify` reply, and stamped into the `mtyxd-remote` daemon we
/// cross-compile for `mtyx ssh`. Reading `CARGO_PKG_VERSION` here is
/// what made `-V` report a stale `0.1.0` (issue #71).
const VERSION: &str = mux_core::VERSION;

fn parse_args(args: impl IntoIterator<Item = String>) -> Args {
    let mut out = Args {
        attach: false,
        session: "main".to_string(),
        socket: None,
        headless: false,
        term: None,
        apply_local_config: false,
        show_local_config_resolution: false,
        print_resolved_config: false,
        config: None,
        session_list: false,
        json: false,
    };
    let mut args = args.into_iter().peekable();
    if args.peek().map(|s| s.as_str()) == Some("attach") {
        out.attach = true;
        args.next();
    }
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--session" => {
                out.session = args.next().unwrap_or_else(|| usage_exit("--session needs a value"))
            }
            "--socket" => {
                out.socket =
                    Some(args.next().unwrap_or_else(|| usage_exit("--socket needs a value")).into())
            }
            "--headless" => out.headless = true,
            // Issue #63 L1: attach-only session discovery flags.
            "--session-list" => out.session_list = true,
            "--json" => out.json = true,
            "--term" => {
                out.term = Some(args.next().unwrap_or_else(|| usage_exit("--term needs a value")))
            }
            "--apply-local-config" => out.apply_local_config = true,
            "--show-local-config-resolution" => out.show_local_config_resolution = true,
            "--print-resolved-config" => out.print_resolved_config = true,
            "--config" => {
                out.config =
                    Some(args.next().unwrap_or_else(|| usage_exit("--config needs a value")).into())
            }
            "-h" | "--help" => {
                print!("{}", usage());
                std::process::exit(0);
            }
            // Issue #59: print version and exit. Sits next to `-h`/`--help`
            // so it works in any position (e.g. `mtyx --headless -V`).
            "-V" | "--version" => {
                println!("mtyx {VERSION}");
                std::process::exit(0);
            }
            other => usage_exit(&format!("unknown argument {other:?}")),
        }
    }
    out
}

fn main() {
    honor_legacy_env();
    install_signal_handlers();
    // Consumed by install_signal_handlers. Don't leak it into PTY
    // children: a nested `mtyx --headless` should still die on SIGHUP.
    std::env::remove_var("MTYX_DETACHED");
    let mut raw_args = std::env::args().skip(1).collect::<Vec<_>>();
    if raw_args.first().map(|arg| arg.as_str()) == Some("help") {
        print!("{}", usage());
        std::process::exit(0);
    }
    if raw_args.first().map(|arg| arg.as_str()) == Some("claude") {
        std::process::exit(claude_hook::run(&raw_args[1..]));
    }
    if raw_args.first().map(|arg| arg.as_str()) == Some("antigravity") {
        std::process::exit(antigravity_hook::run(&raw_args[1..]));
    }
    if raw_args.first().map(|arg| arg.as_str()) == Some("codex") {
        std::process::exit(codex_hook::run(&raw_args[1..]));
    }
    if raw_args.first().map(|arg| arg.as_str()) == Some("pi") {
        std::process::exit(pi_hook::run(&raw_args[1..]));
    }
    if raw_args.first().map(|arg| arg.as_str()) == Some("aider") {
        std::process::exit(aider_hook::run(&raw_args[1..]));
    }
    if raw_args.first().map(|arg| arg.as_str()) == Some("grok") {
        std::process::exit(grok_hook::run(&raw_args[1..]));
    }
    if raw_args.first().map(|arg| arg.as_str()) == Some("opencode") {
        std::process::exit(opencode_hook::run(&raw_args[1..]));
    }
    if raw_args.first().map(|arg| arg.as_str()) == Some("completions") {
        match raw_args.get(1).map(String::as_str) {
            Some(shell @ ("bash" | "zsh" | "fish")) => {
                print!("{}", completions::generate(shell));
                std::process::exit(0);
            }
            _ => {
                eprintln!("mtyx: usage: mtyx completions <bash|zsh|fish>");
                std::process::exit(2);
            }
        }
    }
    if raw_args.first().map(|arg| arg.as_str()) == Some("theme") {
        match raw_args.get(1).map(String::as_str) {
            Some("list") => std::process::exit(theme::run_list()),
            _ => {
                eprintln!("mtyx: usage: mtyx theme list");
                std::process::exit(2);
            }
        }
    }
    if raw_args.first().map(|arg| arg.as_str()) == Some("agents") {
        std::process::exit(agents::run(&raw_args[1..]));
    }
    if raw_args.first().map(|arg| arg.as_str()) == Some("plugin") {
        std::process::exit(plugin::run(&raw_args[1..]));
    }
    // `mtyx <plugin-name> <verb> [args]` — if the first positional arg
    // names an installed, enabled plugin, route the rest of the argv
    // through plugin_host::invoke. Falls through to the standard
    // verb dispatch if the name doesn't match a plugin.
    if let Some(first) = raw_args.first().map(String::as_str) {
        if !first.starts_with('-')
            && first != "workspace-color"
            && first != "agents"
            && first != "agent-pattern"
            && first != "agent"
            && first != "ssh"
            && first != "machine"
            && first != "mcp"
            && first != "socket-watchdog"
            && first != "update"
        {
            if plugin::lookup_plugin(first).is_ok() {
                // Resolve the session's control-socket path the same
                // way cli::list does. The plugin's mtyx_call host
                // imports write back to this socket.
                let raw_socket: Option<PathBuf> =
                    std::env::var_os("MTYX_MUX_SOCKET").map(PathBuf::from).or_else(|| {
                        let mut idx = 0;
                        while idx + 1 < raw_args.len() {
                            if raw_args[idx] == "--socket" {
                                return Some(PathBuf::from(&raw_args[idx + 1]));
                            }
                            idx += 1;
                        }
                        None
                    });
                let socket_path = raw_socket.unwrap_or_else(|| {
                    // Default: ~/.local/share/mattyx/mtyx-<pid>.sock
                    // (matches mux_core::platform::default_socket_path
                    // when --session is "main"). Plugins running in
                    // an attached mtyx usually want to talk back to
                    // the parent mtyx's control socket, so honour
                    // MTYX_MUX_SOCKET first.
                    if let Some(home) = std::env::var_os("HOME") {
                        if !home.is_empty() {
                            return PathBuf::from(home)
                                .join(".local")
                                .join("share")
                                .join("mattyx")
                                .join("mtyx-main.sock");
                        }
                    }
                    PathBuf::from("/tmp/mtyx-main.sock")
                });
                std::process::exit(plugin::cmd_call(first, &raw_args[1..], &socket_path));
            }
        }
    }
    if raw_args.first().map(|arg| arg.as_str()) == Some("ssh") {
        std::process::exit(ssh_bootstrap::run(&raw_args[1..]));
    }
    // Issue #94: `mtyx machine add|list|remove` — the SSH fleet registry.
    if raw_args.first().map(|arg| arg.as_str()) == Some("machine") {
        std::process::exit(machine::run(&raw_args[1..]));
    }
    if raw_args.first().map(|arg| arg.as_str()) == Some("socket-watchdog") {
        std::process::exit(socket_watchdog::run(&raw_args[1..]));
    }
    let mut command_index = 0;
    while command_index < raw_args.len() {
        match raw_args[command_index].as_str() {
            "--session" | "--socket" => command_index += 2,
            // Issue #98: `--flag=value` spellings of the global flags.
            arg if arg.starts_with("--socket=") || arg.starts_with("--session=") => {
                command_index += 1
            }
            "--json" => command_index += 1,
            _ => break,
        }
    }
    if raw_args.get(command_index).map(String::as_str) == Some("mcp") {
        std::process::exit(mcp::run(&raw_args, command_index));
    }
    if raw_args.get(command_index).map(String::as_str) == Some("workspace-color") {
        if raw_args.len() != command_index + 3 {
            eprintln!("mtyx: usage: mtyx workspace-color <name> <color>");
            std::process::exit(2);
        }
        let mut args = raw_args[..command_index].to_vec();
        args.extend([
            "workspace-color".to_string(),
            "--name".to_string(),
            raw_args[command_index + 1].clone(),
            "--color".to_string(),
            raw_args[command_index + 2].clone(),
        ]);
        std::process::exit(cli::run(&args, &usage()));
    }
    // `mtyx agent-pattern <add|list|remove> ...` (issue #78 AC4): the
    // issue's noun form, translated into the flat wire verbs the way
    // `workspace-color` is. The daemon owns the live registry, so adds
    // survive across CLI invocations within a session.
    if raw_args.get(command_index).map(String::as_str) == Some("agent-pattern") {
        let rest = &raw_args[command_index + 1..];
        let mut args = raw_args[..command_index].to_vec();
        match rest.first().map(String::as_str) {
            Some("add") => {
                let Some(name) = rest.get(1).filter(|n| !n.starts_with('-')) else {
                    eprintln!("mtyx: usage: mtyx agent-pattern add <name> --pattern <pattern>");
                    std::process::exit(2);
                };
                args.extend(["agent-pattern-add".to_string(), "--name".to_string(), name.clone()]);
                args.extend(rest[2..].to_vec());
            }
            Some("list") => args.push("agent-pattern-list".to_string()),
            Some("remove") => {
                let Some(name) = rest.get(1).filter(|n| !n.starts_with('-')) else {
                    eprintln!("mtyx: usage: mtyx agent-pattern remove <name>");
                    std::process::exit(2);
                };
                args.extend([
                    "agent-pattern-remove".to_string(),
                    "--name".to_string(),
                    name.clone(),
                ]);
            }
            _ => {
                eprintln!("mtyx: usage: mtyx agent-pattern <add|list|remove> ...");
                std::process::exit(2);
            }
        }
        std::process::exit(cli::run(&args, &usage()));
    }
    // D1: `mtyx agent <start|prompt|wait|read|list>` — the named agent
    // lifecycle noun, rewritten onto the flat verbs exactly like
    // `agent-pattern` above (and for the same reason: the rewrite must
    // run before `is_cli_invocation`, which would not recognise the
    // noun as a verb). `agent` is deliberately NOT a VerbSpec; the
    // collision tests in cli.rs pin that.
    if raw_args.get(command_index).map(String::as_str) == Some("agent") {
        let rewritten = match rewrite_agent_verb(&raw_args, command_index) {
            Ok(args) => args,
            Err(err) => {
                eprintln!("mtyx: usage: mtyx agent <start|prompt|wait|read|list> ...");
                eprintln!("mtyx: {err}");
                std::process::exit(2);
            }
        };
        std::process::exit(cli::run(&rewritten, &usage()));
    }
    // Issue #91: tmux-style shorthands (`ls`, `new`, `at`, ...) rewrite
    // to the canonical spelling before dispatch — and before
    // `is_cli_invocation`, which would not recognise a bare alias as a
    // verb (nor would `at` reach the `attach` subcommand below).
    cli::resolve_verb_alias(&mut raw_args);
    // Issue #77: accept the documented three-word form `mtyx pane
    // worktree create ...` by rewriting it to the flat verb before CLI
    // dispatch (must run before `is_cli_invocation`, which would not
    // recognise the triple as a verb position).
    cli::rewrite_pane_worktree_alias(&mut raw_args);
    if cli::is_cli_invocation(&raw_args) {
        std::process::exit(cli::run(&raw_args, &usage()));
    }
    let mut args = parse_args(raw_args);
    if args.show_local_config_resolution {
        return show_local_config_resolution(args);
    }
    if args.session_list {
        let global = cli::GlobalArgs {
            session: Some(args.session.clone()),
            socket: args.socket.clone(),
            json: args.json,
            // Issue #94: session-list discovery is local-only; --machine
            // is not a flag of the TUI/attach parser.
            machine: None,
        };
        if args.json {
            // Issue #98: this dump is stdout payload too — pipe-close
            // must end quietly, like every other CLI path (cli::run
            // resets it for the verb dispatch; this branch bypasses it).
            reset_sigpipe_default();
            std::process::exit(cli::run_attach_session_list_json(&global));
        }
        // Interactive picker (Claims 2-7). It restores the terminal on every
        // exit path before returning, so the subsequent app::run (Attach)
        // starts from a clean screen.
        match session_picker::run(&global) {
            Ok(session_picker::PickerOutcome::Attach { socket_path, name }) => {
                // Use the EXACT discovered socket_path (not a recomputed
                // default_socket_path(name)) so --socket-scoped discovery
                // reconnects even if runtime_dir() would resolve elsewhere.
                args.socket = Some(socket_path);
                args.session = name;
            }
            Ok(session_picker::PickerOutcome::Quit { destructive }) => {
                std::process::exit(if destructive { 1 } else { 0 });
            }
            Ok(session_picker::PickerOutcome::CtrlC) => std::process::exit(2),
            Err(e) => {
                eprintln!("mtyx: {e}");
                std::process::exit(1);
            }
        }
    }
    let result = if args.attach { run_attach(args, None) } else { run_server(args) };
    if let Err(e) = result {
        eprintln!("mtyx: {e}");
        std::process::exit(1);
    }
}

fn run_attach(mut args: Args, fallback: Option<PathBuf>) -> anyhow::Result<()> {
    // `--print-resolved-config` only fires on the first attach; a session-
    // manager reattach (RunOutcome::Reattach) re-enters this loop without it.
    let mut first = true;
    // last_good: the most recent socket we successfully connected to, so a
    // dead swap target can recover back to it in-process (issue #69) instead
    // of exiting to the shell. Seeded by run_server with the still-listening
    // origin socket; `main()` passes None (a genuine first attach has no
    // origin to recover to, so a dead target still exits 1).
    let mut last_good: Option<PathBuf> = fallback;
    // pending_status: a status-message string carried to the NEXT run_tui
    // call (the recovery iteration), so the user sees why a handoff failed.
    let mut pending_status: Option<String> = None;
    loop {
        let overlay = if args.apply_local_config {
            resolve_local_overlay(args.config.as_deref())
        } else {
            None
        };
        // Rename compat: client_socket_path falls back to a LIVE
        // cmux-era socket when the canonical mtyx one is not up.
        let socket_path = args
            .socket
            .clone()
            .unwrap_or_else(|| mux_core::server::client_socket_path(&args.session));
        // Issue #69: retry once on a transiently-unconnectable socket, then
        // recover in-process to last_good when this is a swap (last_good is
        // Some) instead of propagating the error to exit 1. A genuine first
        // attach (last_good is None) still propagates -- exit 1, unchanged.
        let remote = match session::connect_with_retry(
            &socket_path,
            1,
            std::time::Duration::from_millis(250),
        ) {
            Ok(r) => r,
            Err(e) => {
                let failed_name = socket_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                match session::plan_swap_recovery(last_good.as_deref(), &socket_path, failed_name) {
                    session::SwapRecovery::Propagate => {
                        return Err(e).with_context(|| {
                            format!("attaching to mtyx session socket at {}", socket_path.display())
                        });
                    }
                    session::SwapRecovery::Recover { socket, status } => {
                        pending_status = Some(status);
                        let session = socket
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .map(str::to_string)
                            .unwrap_or_else(|| args.session.clone());
                        args.socket = Some(socket);
                        args.session = session;
                        // Recovery is not a first attach: never fire
                        // --print-resolved-config on the recovery iteration.
                        first = false;
                        continue;
                    }
                }
            }
        };
        // Remember the socket we just successfully used so the next swap
        // failure can recover back to it.
        last_good = Some(socket_path.clone());
        // `--print-resolved-config` is an inspection escape for thin-client
        // attaches (issue #40 blocker 1): fetch the server's resolved chrome,
        // layer the local overlay on top, print the merged chrome as JSON,
        // and exit without starting the TUI.
        if first && args.print_resolved_config {
            return print_resolved_config(remote, overlay);
        }
        first = false;
        let initial_status = pending_status.take();
        match run_tui(Session::Remote(remote), args.session.clone(), overlay, initial_status)? {
            app::RunOutcome::Done => return Ok(()),
            app::RunOutcome::Reattach(socket) => {
                // Switch the running TUI to another session: derive the
                // session name from the new socket's stem and loop back into
                // the attach path. Terminal restore/re-init already bracket
                // each run_tui call, so the handoff is a clean re-init.
                let session = socket
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| args.session.clone());
                args.socket = Some(socket);
                args.session = session;
                continue;
            }
        }
    }
}

/// Print the merged resolved chrome (server base + local overlay) as a
/// JSON object to stdout and exit 0 without attaching the TUI. The shape
/// matches `Config::resolved_chrome_value` so a caller can assert the
/// server's theme survived alongside the local overlay's key bindings.
fn print_resolved_config(
    remote: Arc<RemoteSession>,
    overlay: Option<config::Overlay>,
) -> anyhow::Result<()> {
    let data = remote.request(serde_json::json!({ "cmd": "get-resolved-config" }))?;
    let mut config = config::Config::from_server_chrome(&data);
    if let Some(o) = &overlay {
        o.apply(&mut config);
    }
    let json = serde_json::to_string_pretty(&config.resolved_chrome_value())?;
    println!("{json}");
    Ok(())
}

/// Resolve the local overlay for an attach: log which file applies (or that
/// none was found) and return the parsed `Overlay`. Returns `None` when no
/// path resolves or the file fails to parse, so the attach degrades to the
/// server-side config instead of failing.
fn resolve_local_overlay(explicit: Option<&std::path::Path>) -> Option<config::Overlay> {
    match config::local_config_path(explicit) {
        Some(path) => match config::load_overlay_file(&path) {
            Some(overlay) => {
                eprintln!(
                    "mtyx: applying local config from {} (overrides {} keys)",
                    path.display(),
                    overlay.override_count()
                );
                Some(overlay)
            }
            None => {
                eprintln!("mtyx: no local config found at {}", path.display());
                None
            }
        },
        None => {
            eprintln!("mtyx: no local config found");
            None
        }
    }
}

/// Dry-run for `--show-local-config-resolution`: print which local file
/// would apply and how many keys it overrides, then exit without
/// attaching. Exits 0 whether or not a file resolved.
fn show_local_config_resolution(args: Args) {
    if let Some(path) = config::local_config_path(args.config.as_deref()) {
        if let Some(overlay) = config::load_overlay_file(&path) {
            println!(
                "mtyx: local config resolves to {} (overrides {} keys)",
                path.display(),
                overlay.override_count()
            );
        } else {
            eprintln!("mtyx: no local config found at {}", path.display());
        }
    } else {
        eprintln!("mtyx: no local config found");
    }
    std::process::exit(0);
}

fn run_server(args: Args) -> anyhow::Result<()> {
    // Issue #107: an interactive (non-headless) start is a client. Spawn
    // or reuse a detached daemon, then attach, so prefix `d` leaves the
    // session running. `--headless` keeps the in-process server path.
    if !args.headless {
        return run_local_client(args);
    }

    // Issue #28: inherit orphaned pane grandchildren so mux.shutdown()
    // can reap them instead of leaving them under PID 1.
    let _ = mux_core::process::set_child_subreaper();

    let mut surface_options = SurfaceOptions::default();
    let config = config::load();
    config::apply_browser_to_surface_options(&config, &mut surface_options);
    if let Some(term) = args.term {
        surface_options.term = term;
    }
    // Issue #99: headless VT geometry from mux.json (`headless.vt_size`,
    // e.g. "100x30") — the size surfaces spawn at when no client is
    // attached. Only applied when `MTYX_MUX_VT_SIZE` (read in
    // `SurfaceOptions::default`) is unset, so a per-process env override
    // still wins over the config file.
    if std::env::var_os("MTYX_MUX_VT_SIZE").is_none() {
        if let Some((cols, rows)) = config.headless.vt_size {
            surface_options.cols = cols;
            surface_options.rows = rows;
        }
    }
    // Compute the socket path up front so surface children inherit it.
    let socket_path =
        args.socket.clone().unwrap_or_else(|| mux_core::server::default_socket_path(&args.session));
    surface_options.extra_env.push(("MTYX_MUX_SOCKET".into(), socket_path.display().to_string()));

    let mux = Mux::new(args.session.clone(), surface_options);
    // Issue #40 blocker 1: publish this server's resolved presentation
    // chrome (theme/tabs/sidebar/keys) so a thin-client `mtyx attach
    // --apply-local-config` can fetch it via the `get-resolved-config`
    // verb and layer its local overlay on top instead of replacing the
    // server config with the laptop's own. Browser and scrollbar stay
    // server-side truth and are not published here.
    mux.set_resolved_chrome(config.resolved_chrome_value());
    // Issue #78 AC7: push the resolved [[agent_detection]] settings into
    // the daemon so the detect verbs honour them.
    mux.set_agent_detection(mux_core::agent_detect::DetectionSettings {
        enabled: config.agent_detection.enabled,
        min_confidence: config.agent_detection.min_confidence,
    });
    // Issue #140: user signatures from `[[agent_detection]]` extend the
    // live detection registry. Each is validated (warn + skip on error,
    // matching the config file's degradation style) and pushed with
    // `agent-pattern-add` semantics (duplicates rejected).
    for signature in &config.agent_detection.signatures {
        let kind = match signature.kind.as_str() {
            "process" => mux_core::agent_detect::PatternKind::Process,
            "screen" => mux_core::agent_detect::PatternKind::Screen,
            other => {
                eprintln!(
                    "mtyx: ignoring agent_detection signature {:?}; bad kind {other:?} (expected \"process\" or \"screen\")",
                    signature.name
                );
                continue;
            }
        };
        let confidence = match mux_core::agent_detect::Confidence::parse(&signature.confidence) {
            Some(confidence) => confidence,
            None => {
                eprintln!(
                    "mtyx: ignoring agent_detection signature {:?}; bad confidence {:?} (expected \"high\", \"medium\", or \"low\")",
                    signature.name, signature.confidence
                );
                continue;
            }
        };
        let pattern = mux_core::agent_detect::AgentPattern {
            name: signature.name.clone(),
            kind,
            pattern: signature.pattern.clone(),
            confidence,
            case_insensitive: signature.case_insensitive,
        };
        match mux.agent_pattern_add(pattern) {
            Ok(()) => {}
            Err(err) => eprintln!(
                "mtyx: ignoring agent_detection signature {:?}: {err}",
                signature.name
            ),
        }
    }
    // Issue #140 AC1: the zero-config heuristic poller. Default interval
    // is 1000ms (worst-case freshness ~2s, inside the 5s budget);
    // `poll_interval_ms = 0` keeps it off.
    if config.agent_detection.poll_interval_ms > 0 {
        mux.enable_heuristic_polling(std::time::Duration::from_millis(
            config.agent_detection.poll_interval_ms,
        ));
    }
    // Issue #77 AC6: the operator's [[worktree_pattern]] override, or
    // None for the default `<repo>/../<repo>.<branch>/`.
    mux.set_worktree_pattern(config.worktree_pattern.clone());
    mux.restore_session();
    for workspace in &config.workspaces {
        let id = mux.with_state(|state| {
            state.workspaces.iter().find(|ws| ws.name == workspace.name).map(|ws| ws.id)
        });
        let id = match id {
            Some(id) => id,
            None => {
                mux.new_workspace(Some(workspace.name.clone()), None)
                    .with_context(|| format!("creating workspace {}", workspace.name))?;
                mux.with_state(|state| state.workspaces.last().unwrap().id)
            }
        };
        if let Some(color) = &workspace.color {
            mux.set_workspace_color(id, Some(mux_core::server::parse_workspace_color(color)?));
        }
        if let Some(icon) = &workspace.icon {
            mux.set_workspace_icon(id, Some(mux_core::server::parse_workspace_icon(icon)?));
        }
    }
    mux.enable_persistence();
    // Issue #136 AC1: reap the stale `.sock`/`.pid` pairs left by dead
    // sessions before binding, so a daemon restart inherits a clean
    // runtime root. Guarded (R4): an explicit `--socket` whose parent is
    // neither runtime root opts out — those pairs are not ours to reap.
    let sweepable = match args.socket.as_deref() {
        None => true,
        Some(explicit) => {
            let parent = explicit.parent();
            parent == Some(mux_core::platform::runtime_dir().as_path())
                || parent == Some(mux_core::platform::legacy_runtime_dir().as_path())
        }
    };
    if sweepable {
        let swept = cli::sweep_stale_sessions(&socket_path);
        if swept > 0 {
            eprintln!("mtyx: swept {swept} stale session(s)");
        }
    }
    mux_core::server::serve(mux.clone(), Some(socket_path.clone()))
        .with_context(|| format!("binding control socket at {}", socket_path.display()))?;
    // Issue #27: detached companion that unlinks .sock/.pid if we die via
    // SIGKILL (handlers/atexit never run). Harmless no-op on graceful exit.
    socket_watchdog::spawn(std::process::id(), &socket_path);

    let result = run_headless(&mux, &socket_path);
    mux.shutdown();
    // Issue #28: after known surfaces are killed, sweep anything that
    // reparented to us via PR_SET_CHILD_SUBREAPER (grandchildren whose
    // intermediate parent already exited before surface.kill ran).
    #[cfg(target_os = "linux")]
    {
        mux_core::process::kill_remaining_children();
    }
    mux_core::server::cleanup(&mux.socket_path().unwrap_or_else(|| socket_path.clone()));
    result
}

/// Issue #107: interactive `mtyx` is always a client. If a session is
/// already live, attach to it; otherwise spawn a detached headless
/// daemon and attach. Prefix `d` then only exits this TUI.
fn run_local_client(mut args: Args) -> anyhow::Result<()> {
    let bind_path =
        args.socket.clone().unwrap_or_else(|| mux_core::server::default_socket_path(&args.session));
    // Prefer a live legacy-era socket when the canonical path is down
    // (same probe `run_attach` uses), so a pre-rename daemon is reused
    // rather than starting a second session beside it.
    let attach_path =
        args.socket.clone().unwrap_or_else(|| mux_core::server::client_socket_path(&args.session));
    if mux_core::server::is_session_socket_live(&attach_path) {
        args.socket = Some(attach_path);
    } else {
        let exe = std::env::current_exe()
            .context("resolving mtyx executable for session daemon")?;
        session::ensure_session_daemon(&exe, &args.session, &bind_path, args.term.as_deref())
            .with_context(|| format!("starting session daemon at {}", bind_path.display()))?;
        args.socket = Some(bind_path);
    }
    args.attach = true;
    run_attach(args, None)
}

fn run_tui(
    session: Session,
    session_label: String,
    overlay: Option<config::Overlay>,
    initial_status: Option<String>,
) -> anyhow::Result<app::RunOutcome> {
    crossterm::terminal::enable_raw_mode()?;
    let colors = host_colors::probe_default_colors();
    let color_result = session.set_default_colors(colors);
    let raw_result = crossterm::terminal::disable_raw_mode();
    if let Err(err) = color_result {
        eprintln!("mtyx: failed to set default colors: {err}");
    }
    raw_result?;
    app::run(session, session_label, overlay, initial_status)
}

fn run_headless(mux: &Arc<Mux>, socket_path: &std::path::Path) -> anyhow::Result<()> {
    eprintln!("mtyx: headless, control socket at {}", socket_path.display());
    // Keep the process alive; the control socket drives everything and
    // the mux reaps exited surfaces itself.
    let events = mux.subscribe();
    loop {
        if shutdown_requested() {
            break;
        }
        match events.recv_timeout(std::time::Duration::from_millis(250)) {
            Ok(_) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                std::thread::park_timeout(std::time::Duration::from_millis(250))
            }
        }
    }
    Ok(())
}

fn usage_exit(msg: &str) -> ! {
    eprintln!("mtyx: {msg}\n\n{}", usage());
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_env_pairs_maps_every_cmux_var() {
        // Rename compat: every CMUX_* var, whatever its suffix (the full
        // inventory is 60+ names and grows), implies an MTYX_* pair.
        let vars = vec![
            ("CMUX_MUX_SOCKET".to_string(), "/tmp/s.sock".to_string()),
            ("CMUX_REMOTE_DAEMON_PORT".to_string(), "9001".to_string()),
            ("CMUX_CLAUDE_TEAMS_CMUX_BIN".to_string(), "/bin/cmux".to_string()),
        ];
        assert_eq!(
            legacy_env_pairs(vars.into_iter()),
            vec![
                ("MTYX_MUX_SOCKET".to_string(), "/tmp/s.sock".to_string()),
                ("MTYX_REMOTE_DAEMON_PORT".to_string(), "9001".to_string()),
                ("MTYX_CLAUDE_TEAMS_CMUX_BIN".to_string(), "/bin/cmux".to_string()),
            ]
        );
    }

    #[test]
    fn legacy_env_pairs_ignores_non_prefixed_and_bare_names() {
        // Only the exact CMUX_ prefix maps: unrelated vars pass through
        // untouched, and a bare CMUX (no underscore) is left alone.
        let vars = vec![
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("CMUX".to_string(), "bare".to_string()),
            ("MTYX_MUX_SOCKET".to_string(), "/already/canonical.sock".to_string()),
            ("MY_CMUX_THING".to_string(), "not-a-prefix".to_string()),
        ];
        assert!(legacy_env_pairs(vars.into_iter()).is_empty());
    }

    #[test]
    fn honor_legacy_env_does_not_override_existing_mtyx_values() {
        // An explicit MTYX_* value always wins over the shimmed CMUX_*
        // one; the shim only fills gaps.
        std::env::set_var("CMUX_SHIM_TEST", "legacy");
        std::env::set_var("MTYX_SHIM_TEST", "canonical");
        std::env::remove_var("CMUX_SHIM_TEST_GAP");
        std::env::remove_var("MTYX_SHIM_TEST_GAP");
        std::env::set_var("CMUX_SHIM_TEST_GAP", "fills-gap");
        honor_legacy_env();
        assert_eq!(std::env::var("MTYX_SHIM_TEST").unwrap(), "canonical");
        assert_eq!(std::env::var("MTYX_SHIM_TEST_GAP").unwrap(), "fills-gap");
        std::env::remove_var("CMUX_SHIM_TEST");
        std::env::remove_var("MTYX_SHIM_TEST");
        std::env::remove_var("CMUX_SHIM_TEST_GAP");
        std::env::remove_var("MTYX_SHIM_TEST_GAP");
    }
}
