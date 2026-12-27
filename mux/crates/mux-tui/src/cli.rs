use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use base64::Engine;
use mux_core::platform::transport;
use serde_json::{json, Value};

use crate::machine;

const REQUEST_ID: u64 = 1;

type BuildFn = fn(&FlagMap) -> Result<Value, UsageError>;
type PrintFn = fn(&Value, &mut dyn Write) -> io::Result<()>;

#[derive(Debug)]
pub struct UsageError(String);

struct CliArgs {
    global: GlobalArgs,
    verb: &'static VerbSpec,
    flags: FlagMap,
}

#[derive(Default)]
pub(crate) struct GlobalArgs {
    pub(crate) session: Option<String>,
    pub(crate) socket: Option<PathBuf>,
    pub(crate) json: bool,
    /// Issue #94: route the verb to a saved SSH machine's mux server
    /// (`mtyx machine add <label> <user@host>`) instead of the local
    /// socket. Resolution to an SSH target happens before any socket
    /// work, so an unknown label can never fall back to a local call.
    pub(crate) machine: Option<String>,
}

/// Verb flags that are boolean and accept the bare form (`--group`) —
/// a missing or flag-looking following token means `true` instead of an
/// error or swallowing the next flag as a value (issue #100). Valued
/// forms (`--group 1`, `--group 0`) still work. `confirm`/`no-confirm`
/// (issue #88) join the same convention.
const BARE_BOOL_FLAGS: &[&str] = &[
    "group",
    "confirm",
    "no-confirm",
    "force",
    "wait",
    "require-transition",
    "all",
    "new-workspace",
    "check",
    "dry-run",
    "gc",
    "no-gc",
    // Issue #212: `wait-for --new-only`.
    "new-only",
];

/// Verbs that accept one bare positional argument alongside their flags
/// (issue #84: `mtyx screenshot --surface <id> <file>`), mapped onto the
/// named flag of the same meaning (`<file>` == `--output <file>`). Passing
/// both forms is a usage error.
const POSITIONAL_FLAG_VERBS: &[(&str, &str)] = &[("screenshot", "output"), ("answer", "key")];

#[derive(Default)]
struct FlagMap {
    values: BTreeMap<String, String>,
    /// The verbatim argv captured by `--exec -- <argv...>` (issue #76).
    /// Kept out of `values`: it is a list, not a `--flag value` pair, and
    /// it consumes the rest of the command line.
    exec: Option<Vec<String>>,
}

pub(crate) struct VerbSpec {
    pub(crate) name: &'static str,
    pub(crate) allowed: &'static [&'static str],
    build: BuildFn,
    print: PrintFn,
    stream: bool,
}

pub(crate) const VERBS: &[VerbSpec] = &[
    VerbSpec {
        name: "identify",
        allowed: &[],
        build: build_no_args,
        print: print_identify,
        stream: false,
    },
    // Issue #213: additive control verbs.
    VerbSpec { name: "ping", allowed: &[], build: build_no_args, print: print_ping, stream: false },
    VerbSpec {
        name: "reload-config",
        allowed: &[],
        build: build_no_args,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "set-window-title",
        allowed: &["title"],
        build: build_set_window_title,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "clear-window-title",
        allowed: &[],
        build: build_no_args,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "list-workspaces",
        allowed: &[],
        build: build_no_args,
        print: print_tree,
        stream: false,
    },
    VerbSpec {
        // Issue #40: returns the server's resolved presentation chrome
        // (theme/tabs/sidebar/keys) for a thin-client attach to layer its
        // local `Overlay` on top of. Read-only; `mtyx attach
        // --apply-local-config` invokes the same verb internally, and
        // `mtyx attach --print-resolved-config` shows the merged
        // (server + local overlay) chrome for inspection.
        name: "get-resolved-config",
        allowed: &[],
        build: build_no_args,
        print: print_get_resolved_config,
        stream: false,
    },
    VerbSpec {
        name: "send",
        // Issue #88: --confirm (the default) / --no-confirm and
        // --timeout-ms for receipted input. Issue #93: --force bypasses
        // the blocked-send gate; --wait/--wait-timeout-ms require an
        // observed transition into working/blocked.
        allowed: &[
            "surface",
            "text",
            "bytes",
            "send-cr",
            "shell",
            "confirm",
            "no-confirm",
            "timeout-ms",
            "force",
            "wait",
            "wait-timeout-ms",
        ],
        build: build_send,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "answer",
        allowed: &["surface", "key"],
        build: build_answer,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "write-bytes",
        allowed: &["surface", "bytes"],
        build: build_write_bytes,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "read-screen",
        allowed: &["surface"],
        build: build_surface,
        print: print_read_screen,
        stream: false,
    },
    VerbSpec {
        name: "wait-for",
        // Issue #212: --new-only restricts the match to output produced
        // after the call started.
        allowed: &["surface", "pattern", "timeout-ms", "new-only"],
        build: build_wait_for,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "run",
        allowed: &[
            "command",
            "pane",
            "new-workspace",
            "cwd",
            "name",
            "cols",
            "rows",
            // Issue #211: per-spawn env injection.
            "env",
            "env-file",
        ],
        build: build_run,
        print: print_surface,
        stream: false,
    },
    VerbSpec {
        name: "vt-state",
        allowed: &["surface"],
        build: build_surface,
        print: print_vt_state,
        stream: false,
    },
    VerbSpec {
        // "exec"/"env" (issue #76) carry an explicit child argv/env —
        // `mtyx new-tab --exec -- <argv...>` is the agent-start primitive
        // that `layout export` records and `layout apply` replays.
        name: "new-tab",
        allowed: &["pane", "cwd", "cols", "rows", "branch", "label", "prompt-file", "exec", "env"],
        build: build_new_tab,
        print: print_surface,
        stream: false,
    },
    VerbSpec {
        name: "new-browser-tab",
        allowed: &["url", "pane", "cols", "rows"],
        build: build_new_browser_tab,
        print: print_surface,
        stream: false,
    },
    VerbSpec {
        name: "new-workspace",
        allowed: &["name", "cols", "rows"],
        build: build_new_workspace,
        print: print_surface,
        stream: false,
    },
    VerbSpec {
        name: "new-screen",
        allowed: &["workspace", "cols", "rows"],
        build: build_new_screen,
        print: print_surface,
        stream: false,
    },
    VerbSpec {
        name: "split",
        allowed: &["pane", "dir", "cols", "rows", "branch", "label", "exec", "env"],
        build: build_split,
        print: print_surface,
        stream: false,
    },
    VerbSpec {
        name: "set-ratio",
        allowed: &["pane", "dir", "ratio"],
        build: build_set_ratio,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "set-default-colors",
        allowed: &["fg", "bg"],
        build: build_set_default_colors,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "close-surface",
        allowed: &["surface"],
        build: build_surface,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "close-pane",
        allowed: &["pane"],
        build: build_pane,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "respawn",
        allowed: &["pane", "force"],
        build: build_respawn,
        print: print_surface,
        stream: false,
    },
    VerbSpec {
        name: "zoom-pane",
        allowed: &["pane"],
        build: build_zoom_pane,
        print: print_zoom_pane,
        stream: false,
    },
    VerbSpec {
        name: "close-screen",
        allowed: &["screen"],
        build: build_screen,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "close-workspace",
        allowed: &["workspace", "group"],
        build: build_close_workspace,
        print: print_close_workspace,
        stream: false,
    },
    VerbSpec {
        name: "rename-pane",
        allowed: &["pane", "name"],
        build: build_rename_pane,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "rename-surface",
        allowed: &["surface", "name"],
        build: build_rename_surface,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "rename-screen",
        allowed: &["screen", "name"],
        build: build_rename_screen,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "rename-workspace",
        allowed: &["workspace", "name"],
        build: build_rename_workspace,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "set-workspace-color",
        allowed: &["workspace", "color", "colour"],
        build: build_set_workspace_color,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "set-status",
        allowed: &["icon", "workspace"],
        build: build_set_status,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "workspace-color",
        allowed: &["name", "color"],
        build: build_workspace_color,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "trigger-flash",
        allowed: &["workspace", "surface"],
        build: build_trigger_flash,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "resize-surface",
        allowed: &["surface", "cols", "rows"],
        build: build_resize_surface,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "focus-pane",
        allowed: &["pane"],
        build: build_pane,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "select-tab",
        allowed: &["pane", "index", "delta"],
        build: build_select_tab,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "select-screen",
        allowed: &["index", "delta"],
        build: build_select_screen,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "select-workspace",
        allowed: &["index", "delta"],
        build: build_select_workspace,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "move-tab",
        allowed: &["surface", "pane", "index"],
        build: build_move_tab,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "move-workspace",
        allowed: &["workspace", "index"],
        build: build_move_workspace,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "scroll-surface",
        allowed: &["surface", "delta"],
        build: build_scroll_surface,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "subscribe",
        // Issue #92: --client opts into durable-notification replay.
        allowed: &["client"],
        build: build_subscribe,
        print: print_empty,
        stream: true,
    },
    VerbSpec {
        // Issue #92: mark durable notifications read for this client.
        // `--surface <id>` scopes to one pane; omitted acks every pane
        // with stored notifications. `--all` (default) acks up to the
        // pane's latest id; `--id <n>` advances the read high-water mark
        // to that notification id instead. `--client <id>` identifies the
        // reader and must match the id used on `subscribe` for the ack to
        // suppress replay there; omitted uses the same empty-string key
        // an unidentified subscriber gets.
        name: "notify-ack",
        allowed: &["surface", "all", "id", "client"],
        build: build_notify_ack,
        print: print_notify_ack,
        stream: false,
    },
    VerbSpec {
        name: "attach-surface",
        allowed: &["surface"],
        build: build_surface,
        print: print_empty,
        stream: true,
    },
    VerbSpec {
        name: "report-agent",
        // "session" collides with the global --session (mux session name)
        // flag, so the agent's own session id is --agent-session on the
        // CLI even though the wire protocol field is plain "session".
        // Issue #75: --agent names the pane for the name-addressed verbs,
        // --message carries free-text context, --surface may be omitted
        // inside a pane ($MTYX_MUX_SURFACE) and --source defaults to
        // socket (hooks stay the authority).
        allowed: &["surface", "state", "source", "agent-session", "agent", "message"],
        build: build_report_agent,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "list-agents",
        allowed: &["surface", "state"],
        build: build_list_agents,
        print: print_agents,
        stream: false,
    },
    // Per-pane git worktrees (issue #77). The issue documents these as
    // the three-word form `pane worktree create`; the CLI accepts that
    // verbatim via `rewrite_pane_worktree_alias` (main.rs rewrites the
    // argv triple to the flat form before verb dispatch).
    VerbSpec {
        name: "pane-worktree-create",
        allowed: &["pane", "branch", "label"],
        build: build_pane_worktree_create,
        print: print_worktree_created,
        stream: false,
    },
    VerbSpec {
        name: "pane-worktree-list",
        allowed: &["pane"],
        build: build_pane_worktree_list,
        print: print_worktrees,
        stream: false,
    },
    VerbSpec {
        name: "pane-worktree-remove",
        allowed: &["pane", "branch"],
        build: build_pane_worktree_remove,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        // Issue #78 AC1: ambient detection on one surface (the repo's
        // flat-verb spelling of the issue's `pane detect-agent --pane`;
        // a pane's content lives on its active tab surface, which is
        // what every sibling verb — read-screen, report-agent — targets).
        name: "detect-agent",
        allowed: &["surface"],
        build: build_surface,
        print: print_detect_agent,
        stream: false,
    },
    VerbSpec {
        // Issue #78 AC2: the issue's `agent detect-batch`, spelled to
        // mirror the plural `list-agents` convention.
        name: "detect-agents",
        allowed: &[],
        build: build_no_args,
        print: print_detect_agents,
        stream: false,
    },
    VerbSpec {
        name: "agent-pattern-add",
        allowed: &["name", "pattern", "kind", "confidence", "case-insensitive"],
        build: build_agent_pattern_add,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "agent-pattern-list",
        allowed: &[],
        build: build_no_args,
        print: print_agent_patterns,
        stream: false,
    },
    VerbSpec {
        name: "agent-pattern-remove",
        allowed: &["name"],
        build: build_agent_pattern_remove,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        // Issue #75 AC3: read an agent's pane by name (or surface id).
        name: "agent-read",
        allowed: &["target", "source", "lines", "force"],
        build: build_agent_read,
        print: print_read_screen,
        stream: false,
    },
    VerbSpec {
        // Issue #75 AC4: type literal text into an agent's pane by name
        // (or surface id) WITHOUT Enter — submit separately.
        name: "agent-send",
        allowed: &["target", "text", "shell"],
        build: build_agent_send,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        // Issue #75 AC5: block until the named agent reaches --status.
        // The response can take up to --timeout ms, so run_command
        // overrides this verb's socket read timeout.
        name: "wait-agent-status",
        // Issue #93: --require-transition demands an observed state change
        // at/after the call, not merely a cached state that already
        // matches.
        allowed: &["target", "status", "timeout", "require-transition"],
        build: build_wait_agent_status,
        print: print_read_screen,
        stream: false,
    },
    VerbSpec {
        // Issue #85: block until the surface is ready (prompt up + a
        // running process-tree child) or --timeout ms elapses. The
        // response is structured JSON; `ready:false` exits nonzero, so
        // this is the headless-orchestrator post-spawn gate.
        name: "wait-ready",
        allowed: &["surface", "timeout"],
        build: build_wait_ready,
        print: print_wait_ready,
        stream: false,
    },
    VerbSpec {
        // D1 (`mtyx agent start <name> ... -- <argv>`): spawn the agent
        // pane (new-tab --exec) and register the unique name on it
        // (agent-register) in one CLI flow. Special-cased in
        // `run_command` (two RPCs); `build` documents the carried
        // flags.
        name: "agent-start",
        // Issue #211: `env-file` joins `env` (new-tab/split deliberately
        // do not grow it — plan D5).
        allowed: &["name", "cwd", "env", "env-file", "exec", "pane", "cols", "rows"],
        build: build_agent_start,
        print: print_surface,
        stream: false,
    },
    VerbSpec {
        // D1 (`mtyx agent prompt <name> <text...>`): gated text+CR into
        // a named agent's pane (the `send` blocked gate applies
        // server-side).
        name: "agent-prompt",
        allowed: &["target", "text", "force"],
        build: build_agent_prompt,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        // D1 (`mtyx agent list`): list-agents (name/state) joined with
        // list-workspaces pane_json (kind/cwd) — list-agents alone
        // carries no cwd/kind. Special-cased in `run_command` (two
        // RPCs).
        name: "agent-list",
        allowed: &[],
        build: build_no_args,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "browser-reload",
        allowed: &["surface"],
        build: build_surface,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "list-sessions",
        allowed: &["gc", "no-gc"],
        build: build_no_args,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "kill-session",
        allowed: &["session"],
        build: build_kill_session,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "kill-stale",
        allowed: &["dry-run"],
        build: build_kill_stale,
        print: print_empty,
        stream: false,
    },
    // `rename-session` is special-cased in `run_command` (it does its own
    // socket discovery + connect + exit-code map, like list/kill-session).
    // The VerbSpec exists so `verb_by_name` recognises it during arg
    // parsing; `build_rename_session` only carries the flags.
    VerbSpec {
        name: "rename-session",
        allowed: &["old", "new"],
        build: build_rename_session,
        print: print_empty,
        stream: false,
    },
    // Issue #76: the layout export/apply verbs are special-cased in
    // `run_command` (they do local file I/O around the socket round-trip,
    // like list/kill/rename-session). The VerbSpecs exist so `parse`
    // recognises the verbs and their flags.
    VerbSpec {
        name: "layout-export",
        allowed: &["workspace", "output"],
        build: build_layout_export,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "layout-apply",
        allowed: &["input", "workspace"],
        build: build_layout_apply,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        name: "layout-export-all",
        allowed: &["output-dir"],
        build: build_layout_export_all,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        // Issue #84: capture a surface's visible text to a file with the
        // exact bytes `read-screen` prints to stdout. Like the layout
        // verbs it is special-cased in `run_command` (client-side file
        // I/O around the socket round-trip); it rides the plain
        // `read-screen` request — no new server command.
        name: "screenshot",
        allowed: &["surface", "output"],
        build: build_screenshot,
        print: print_empty,
        stream: false,
    },
    VerbSpec {
        // Issue #133: self-update verb (`mtyx update [--check]`).
        // Special-cased in `run_command` (downloads, verifies SHA-256,
        // and atomically swaps the local binary without a control socket).
        name: "update",
        allowed: &["check"],
        build: build_update,
        print: print_empty,
        stream: false,
    },
];

pub fn is_cli_invocation(args: &[String]) -> bool {
    matches!(first_command_arg(args), FirstCommand::Help | FirstCommand::Verb)
}

pub fn run(args: &[String], usage: &str) -> i32 {
    // Issue #98: CLI invocations write their payload to stdout, so a
    // downstream pipe closing early (`... | head -1`) must end the
    // process quietly via SIGPIPE (the shell's 141), never a Rust
    // panic (exit 101) from `println!` hitting EPIPE. Only the CLI
    // paths install this: the TUI/server keep Rust's SIG_IGN so a dead
    // client socket stays a handled EPIPE error, never a signal death.
    crate::reset_sigpipe_default();
    match parse(args) {
        Ok(Parsed::Help) => {
            print!("{usage}");
            0
        }
        Ok(Parsed::Command(args)) => run_command(args),
        Err(err) => {
            // Issue #98: the parse aborted before `--json` could be
            // recorded in GlobalArgs, so scan the raw argv for the flag
            // to decide envelope vs human string — `agent-read --file
            // /nope --json` still gets the machine-readable form.
            let json = args.iter().any(|a| a == "--json");
            cli_error(json, 2, &format!("mtyx: {}", err.0))
        }
    }
}

enum FirstCommand {
    None,
    Help,
    Verb,
}

enum Parsed {
    Help,
    Command(CliArgs),
}

fn first_command_arg(args: &[String]) -> FirstCommand {
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" | "--session" | "--machine" => i += 2,
            // Issue #98: `--flag=value` spellings of the global flags.
            arg if arg.starts_with("--socket=")
                || arg.starts_with("--session=")
                || arg.starts_with("--machine=") =>
            {
                i += 1
            }
            "--json" => i += 1,
            "-h" | "--help" => return FirstCommand::Help,
            arg if arg.starts_with("--") => return FirstCommand::None,
            "help" => return FirstCommand::Help,
            arg if verb_by_name(arg).is_some() => return FirstCommand::Verb,
            _ => return FirstCommand::None,
        }
    }
    FirstCommand::None
}

fn parse(args: &[String]) -> Result<Parsed, UsageError> {
    if matches!(first_command_arg(args), FirstCommand::Help) {
        return Ok(Parsed::Help);
    }

    let mut global = GlobalArgs::default();
    let mut flags = FlagMap::default();
    let mut verb: Option<&'static VerbSpec> = None;
    // Issue #98: set once a bare `--` is seen after the verb — every
    // token past it is a positional, never a flag.
    let mut positional_only = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            // Issue #98: after `--`, even flag-SHAPED tokens (and the
            // global-flag literals below) are positionals.
            _ if positional_only => {
                take_positional(verb.unwrap(), &mut flags, arg)?;
                i += 1;
            }
            "-h" | "--help" | "help" => return Ok(Parsed::Help),
            "--json" => {
                global.json = true;
                i += 1;
            }
            "--socket" => {
                global.socket = Some(PathBuf::from(value_after(args, i, "--socket")?));
                i += 2;
            }
            // Issue #98: `--flag=value` is accepted everywhere the
            // space form is (global flags included).
            _ if arg.starts_with("--socket=") => {
                global.socket = Some(PathBuf::from(&arg["--socket=".len()..]));
                i += 1;
            }
            "--session" => {
                global.session = Some(value_after(args, i, "--session")?);
                i += 2;
            }
            _ if arg.starts_with("--session=") => {
                global.session = Some(arg["--session=".len()..].to_string());
                i += 1;
            }
            // Issue #94: `--machine <label>` routes the verb to a saved
            // SSH machine (see machine.rs) with no TUI, in place of the
            // local socket. Global in the same sense as --session/--json.
            "--machine" => {
                global.machine = Some(value_after(args, i, "--machine")?);
                i += 2;
            }
            _ if arg.starts_with("--machine=") => {
                global.machine = Some(arg["--machine=".len()..].to_string());
                i += 1;
            }
            _ if verb.is_none() && verb_by_name(arg).is_some() => {
                verb = verb_by_name(arg);
                i += 1;
            }
            // Issue #98: bare `--` is the end-of-options marker — no
            // token after it is ever parsed as a flag. Distinct from
            // the `--` that must follow `--exec`: that one is consumed
            // by the `--exec` arm below.
            "--" if verb.map(|v| v.name) == Some("run") => {
                let argv: Vec<String> = args[i + 1..].to_vec();
                flags.exec = Some(argv);
                i = args.len();
            }
            "--" if verb.is_some() => {
                positional_only = true;
                i += 1;
            }
            // Issue #76: `--exec -- <argv...>` — everything after the
            // literal `--` is the child's verbatim argv (no quoting
            // loss). Must be the verb's LAST flag: it eats the rest of
            // the command line.
            _ if arg == "--exec" && verb.is_some() => {
                let spec = verb.unwrap();
                if !spec.allowed.contains(&"exec") {
                    return Err(UsageError(format!("unknown flag --exec for {}", spec.name)));
                }
                if flags.exec.is_some() {
                    return Err(UsageError("duplicate --exec".to_string()));
                }
                if args.get(i + 1).map(|s| s.as_str()) != Some("--") {
                    return Err(UsageError(
                        "--exec must be followed by \"--\" and the command argv".to_string(),
                    ));
                }
                let argv: Vec<String> = args[i + 2..].to_vec();
                if argv.is_empty() {
                    return Err(UsageError("--exec needs a command after \"--\"".to_string()));
                }
                flags.exec = Some(argv);
                i = args.len();
            }
            _ if arg.starts_with("--") => {
                let Some(spec) = verb else {
                    return Err(UsageError(format!("unknown global flag {arg:?}")));
                };
                // Issue #98: both spellings — `--flag value` and
                // `--flag=value` — land in the same FlagMap slot, in any
                // position relative to the verb's positionals (the
                // linear scan below is already order-neutral about them).
                let (name, inline) = split_flag(arg);
                if !spec.allowed.contains(&name) {
                    return Err(UsageError(format!("unknown flag --{name} for {}", spec.name)));
                }
                let bare_bool = inline.is_none()
                    && BARE_BOOL_FLAGS.contains(&name)
                    && args.get(i + 1).map(|s| s.starts_with("--")).unwrap_or(true);
                let value = if let Some(value) = inline {
                    value.to_string()
                } else if bare_bool {
                    "true".to_string()
                } else {
                    value_after(args, i, &format!("--{name}"))?
                };
                if flags.values.insert(name.to_string(), value).is_some() {
                    return Err(UsageError(format!("duplicate flag --{name}")));
                }
                i += if bare_bool || inline.is_some() { 1 } else { 2 };
            }
            _ if verb.is_some() => {
                take_positional(verb.unwrap(), &mut flags, arg)?;
                i += 1;
            }
            _ => return Err(UsageError(format!("unknown argument {arg:?}"))),
        }
    }

    let Some(verb) = verb else { return Err(UsageError("missing verb".to_string())) };
    Ok(Parsed::Command(CliArgs { global, verb, flags }))
}

/// Issue #98: split `--flag[=value]` (the caller guarantees the `--`
/// prefix) into its name and optional inline value. Splits on the FIRST
/// `=` so a value may itself contain one (`--env=A=B` → `("env", "A=B")`).
fn split_flag(arg: &str) -> (&str, Option<&str>) {
    match arg[2..].split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (&arg[2..], None),
    }
}

/// Consume one bare positional for `verb` (issue #84's screenshot
/// <file>, and since #98 anything after a bare `--`): verbs listed in
/// POSITIONAL_FLAG_VERBS map it onto its named flag; every other verb
/// rejects it. Shared by the pre-`--` and post-`--` arms of `parse` so
/// both positions behave identically.
fn take_positional(verb: &VerbSpec, flags: &mut FlagMap, arg: &str) -> Result<(), UsageError> {
    match POSITIONAL_FLAG_VERBS.iter().find(|(name, _)| *name == verb.name) {
        Some((_, flag)) if !flags.values.contains_key(*flag) => {
            flags.values.insert(flag.to_string(), arg.to_string());
            Ok(())
        }
        Some((_, flag)) => {
            Err(UsageError(format!("pass --{flag} once: positional and --{flag} given twice")))
        }
        None => Err(UsageError(format!("unexpected argument {arg:?}"))),
    }
}

fn value_after(args: &[String], index: usize, flag: &str) -> Result<String, UsageError> {
    args.get(index + 1).cloned().ok_or_else(|| UsageError(format!("{flag} needs a value")))
}

fn verb_by_name(name: &str) -> Option<&'static VerbSpec> {
    VERBS.iter().find(|verb| verb.name == name)
}

/// Issue #98: the `--json` error envelope — `{"ok":false,"error":{...}}`
/// carrying the process exit code and the human message, so a caller
/// can branch on `ok` instead of scraping stderr text.
fn error_envelope(exit: i32, message: &str) -> Value {
    json!({ "ok": false, "error": { "code": exit, "message": message } })
}

/// Issue #98: one error surface for the control-socket CLI. Non-JSON
/// output is byte-identical to the historical bare string on stderr;
/// with `--json` the same message rides the machine-readable envelope
/// on stdout. The exit code is the caller's and is passed through
/// unchanged.
fn cli_error(json_output: bool, exit: i32, message: &str) -> i32 {
    if json_output {
        println!("{}", error_envelope(exit, message));
    } else {
        eprintln!("{message}");
    }
    exit
}

/// Issue #88: pre-flight capability negotiation for a confirmed `send`.
/// Sends `identify` on the same connection and requires the input-ACK
/// capability record (`mux_core::server::require_input_ack_capability`).
/// A daemon without the capability (protocol <= 6) yields the structured
/// `legacy_host_receipt_rejected` error — never a silent downgrade to
/// fire-and-forget. Transport/protocol failures return exit code 3; the
/// capability rejection is a server-level error (exit 1).
fn input_ack_capability_gate(stream: &mut Box<dyn transport::Stream>) -> Result<(), (i32, String)> {
    let identify = json!({"id": REQUEST_ID, "cmd": "identify"});
    let mut line = match serde_json::to_vec(&identify) {
        Ok(mut line) => {
            line.push(b'\n');
            line
        }
        Err(err) => return Err((2, format!("failed to encode identify pre-flight: {err}"))),
    };
    if let Err(err) = stream.write_all(&line).and_then(|_| stream.flush()) {
        return Err((3, format!("transport error during identify pre-flight: {err}")));
    }
    // Read the response byte-wise: the same stream is later handed to a
    // BufReader, and buffering here could swallow bytes it needs.
    line.clear();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return Err((3, "transport closed before identify response".to_string())),
            Ok(_) => {
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(err) => {
                return Err((3, format!("transport error reading identify response: {err}")));
            }
        }
    }
    let value: Value = match serde_json::from_slice(&line) {
        Ok(value) => value,
        Err(err) => return Err((3, format!("bad identify response: {err}"))),
    };
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        let error = value.get("error").and_then(Value::as_str).unwrap_or("unknown error");
        return Err((3, format!("identify pre-flight failed: {error}")));
    }
    let data = value.get("data").cloned().unwrap_or(Value::Null);
    match mux_core::server::require_input_ack_capability(&data) {
        Ok(()) => Ok(()),
        Err(err) => Err((1, err.to_string())),
    }
}

fn run_command(args: CliArgs) -> i32 {
    // Issue #94: `--machine <label>` routes the verb to a saved SSH
    // machine's mux server instead of the local socket, with no TUI.
    // This is checked BEFORE the special-cased verbs below (list-sessions,
    // screenshot, …) so a machine-scoped invocation can never fall through
    // to a local-only code path. Unknown labels error out here, before any
    // socket work (see machine::route_verb), which is the AC2 contract: a
    // typo'd label never contacts a local socket.
    if let Some(label) = args.global.machine.clone() {
        let registry = match machine::load() {
            Ok(r) => r,
            Err(e) => return cli_error(args.global.json, 1, &format!("mtyx: {e}")),
        };
        let argv = remote_verb_argv(&args);
        return machine::route_verb(&registry, &label, &argv);
    }
    match args.verb.name {
        "list-sessions" => return run_list_sessions(&args.global, &args.flags),
        "kill-session" => return run_kill_session(&args.global, &args.flags),
        "kill-stale" => return run_kill_stale(&args.global, &args.flags),
        "rename-session" => return run_rename_session(&args.global, &args.flags),
        "layout-export" => return run_layout_export(&args.global, &args.flags),
        "layout-apply" => return run_layout_apply(&args.global, &args.flags),
        "layout-export-all" => return run_layout_export_all(&args.global, &args.flags),
        "screenshot" => return run_screenshot(&args.global, &args.flags),
        "agent-start" => return run_agent_start(&args.global, &args.flags),
        "agent-list" => return run_agent_list(&args.global),
        "update" => return run_update(&args.flags),
        _ => {}
    }
    let request = match (args.verb.build)(&args.flags) {
        Ok(mut value) => {
            value["cmd"] = json!(args.verb.name);
            value["id"] = json!(REQUEST_ID);
            value
        }
        Err(err) => return cli_error(args.global.json, 2, &format!("mtyx: {}", err.0)),
    };
    let socket_path = resolve_socket(&args.global);
    let mut stream = match transport::connect(&socket_path) {
        Ok(stream) => stream,
        Err(err) => {
            return cli_error(
                args.global.json,
                3,
                &format!("cannot connect to session socket {}: {err}", socket_path.display()),
            );
        }
    };
    if args.verb.stream {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    } else if args.verb.name == "wait-agent-status" {
        // The wait verb's reply legitimately arrives after up to
        // `--timeout` ms, so give the socket read that budget plus
        // slack instead of the default 10 s (which would kill every
        // longer wait with a spurious "transport error").
        let wait_ms =
            args.flags.optional("timeout").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(wait_ms.saturating_add(5_000))));
    } else if args.verb.name == "wait-ready" {
        // Issue #85: like wait-agent-status, the reply legitimately
        // arrives after up to `--timeout` ms (the server's default when
        // absent is 5 s), so budget the read rather than the 10 s
        // default.
        let wait_ms = args
            .flags
            .optional("timeout")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(mux_core::server::DEFAULT_WAIT_READY_MS);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(wait_ms.saturating_add(5_000))));
    } else if args.verb.name == "wait-for" {
        let wait_ms = args
            .flags
            .optional("timeout-ms")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(wait_ms.saturating_add(5_000))));
    } else if args.verb.name == "send"
        && (request.get("confirm").and_then(Value::as_bool) == Some(true)
            || request.get("wait_activity_ms").is_some())
    {
        // Issue #88/#93: a confirmed or `--wait` send's reply legitimately
        // arrives after up to `--timeout-ms` (receipt) PLUS
        // `--wait-timeout-ms` (observed activity), plus the identify
        // pre-flight below, so budget the socket read accordingly.
        let ack_ms = request
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(mux_core::server::DEFAULT_INPUT_ACK_TIMEOUT_MS);
        let wait_ms = request.get("wait_activity_ms").and_then(Value::as_u64).unwrap_or(0);
        let budget = ack_ms.saturating_add(wait_ms).saturating_add(5_000);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(budget)));
    } else {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    }
    // Issue #88: confirmed send is capability-gated client-side. The
    // identify pre-flight refuses a daemon that lacks input-ACK with
    // `legacy_host_receipt_rejected` (exit 1) instead of silently
    // downgrading to fire-and-forget.
    if args.verb.name == "send" && request.get("confirm").and_then(Value::as_bool) == Some(true) {
        if let Err((code, message)) = input_ack_capability_gate(&mut stream) {
            return cli_error(args.global.json, code, &message);
        }
    }
    let mut line = match serde_json::to_vec(&request) {
        Ok(line) => line,
        Err(err) => {
            return cli_error(args.global.json, 2, &format!("failed to encode request: {err}"));
        }
    };
    line.push(b'\n');
    if let Err(err) = stream.write_all(&line) {
        return cli_error(args.global.json, 3, &format!("transport error: {err}"));
    }

    let mut reader = BufReader::new(stream);
    if args.verb.stream {
        run_stream(reader, args.global.json)
    } else {
        // Issue #85: `wait-ready` reports a timeout as `ok:true` +
        // `ready:false`; map that to a nonzero exit while still printing
        // the JSON payload, so a headless caller can both read the
        // structured result and gate on the exit code (AC2).
        run_one_response(
            &mut reader,
            args.global.json,
            args.verb.print,
            args.verb.name == "wait-ready",
        )
    }
}

/// Issue #94: rebuild the verb's argv for remote execution as
/// `mtyx <verb> [--flag value | --flag=value] [--json]`. The original
/// argv is not kept around by `parse`, so the FlagMap (plus the verb
/// name and the `--exec` argv) is the source of truth. `--machine`
/// itself is dropped: the remote host resolves its own session, not the
/// local label registry. Iteration order is deterministic (BTreeMap),
/// and expandable flags (`--exec`) are re-emitted as their `--exec --
/// <argv…>` form that the receiving side re-parses identically.
fn remote_verb_argv(args: &CliArgs) -> Vec<String> {
    let mut argv = vec![args.verb.name.to_string()];
    if args.global.json {
        argv.push("--json".to_string());
    }
    for (name, value) in &args.flags.values {
        argv.push(format!("--{name}"));
        // Bare booleans were stored as the literal "true"; re-emit the
        // bare form so the remote parser's bare-bool convention matches.
        if !(value == "true" && BARE_BOOL_FLAGS.contains(&name.as_str())) {
            argv.push(value.clone());
        }
    }
    if let Some(exec) = &args.flags.exec {
        argv.push("--exec".to_string());
        argv.push("--".to_string());
        argv.extend(exec.clone());
    }
    argv
}

pub(crate) fn resolve_socket(global: &GlobalArgs) -> PathBuf {
    if let Some(path) = &global.socket {
        return path.clone();
    }
    if let Some(path) = std::env::var_os("MTYX_MUX_SOCKET") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    let session = global.session.as_deref().unwrap_or("main");
    // Rename compat: falls back to a LIVE cmux-era socket when the
    // canonical mtyx one is not up (probe only; never creates).
    mux_core::server::client_socket_path(session)
}

fn run_one_response(
    reader: &mut BufReader<Box<dyn transport::Stream>>,
    json_output: bool,
    print_human: PrintFn,
    fail_unless_ready: bool,
) -> i32 {
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => return cli_error(json_output, 3, "transport closed before response"),
            Ok(_) => {}
            Err(err) => return cli_error(json_output, 3, &format!("transport error: {err}")),
        }
        let value = match serde_json::from_str::<Value>(&line) {
            Ok(value) => value,
            Err(err) => return cli_error(json_output, 3, &format!("bad response: {err}")),
        };
        if value.get("event").is_some() {
            continue;
        }
        return print_response(&value, json_output, print_human, fail_unless_ready);
    }
}

/// Issue #98: `json_output` threads the `--json` flag through so a
/// server-reported error on a streaming verb surfaces as the envelope
/// too. Behaviour is otherwise unchanged: the loop keeps streaming
/// until the transport closes; on a closed stdout pipe the process now
/// ends quietly via SIGPIPE (see `reset_sigpipe_default` in main.rs)
/// instead of panicking inside `println!`.
fn run_stream(mut reader: BufReader<Box<dyn transport::Stream>>, json_output: bool) -> i32 {
    let mut line = String::new();
    loop {
        if crate::shutdown_requested() {
            return 0;
        }
        match reader.read_line(&mut line) {
            Ok(0) => {
                if line.is_empty() {
                    return 0;
                }
                return cli_error(json_output, 3, "transport closed with partial stream line");
            }
            Ok(_) if !line.ends_with('\n') => {
                return cli_error(json_output, 3, "transport closed with partial stream line");
            }
            Ok(_) => {}
            Err(err)
                if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) =>
            {
                continue;
            }
            Err(err) => return cli_error(json_output, 3, &format!("transport error: {err}")),
        }
        let value = match serde_json::from_str::<Value>(&line) {
            Ok(value) => value,
            Err(err) => return cli_error(json_output, 3, &format!("bad stream line: {err}")),
        };
        if value.get("event").is_some() {
            print!("{}", line.trim_end_matches(['\r', '\n']));
            println!();
            line.clear();
            if io::stdout().flush().is_err() {
                return 3;
            }
            continue;
        }
        if value.get("id").and_then(Value::as_u64) != Some(REQUEST_ID) {
            line.clear();
            continue;
        }
        if value.get("ok").and_then(Value::as_bool) == Some(true) {
            line.clear();
            continue;
        }
        let error = value.get("error").and_then(Value::as_str).unwrap_or("unknown error");
        return cli_error(json_output, 1, error);
    }
}

fn print_response(
    value: &Value,
    json_output: bool,
    print_human: PrintFn,
    fail_unless_ready: bool,
) -> i32 {
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        let error = value.get("error").and_then(Value::as_str).unwrap_or("unknown error");
        // Issue #93: a blocked-send refusal is a distinct, expected
        // condition an orchestrator branches on, so it gets its own exit
        // code (3) rather than the generic server-error 1. The code is
        // carried on the wire by `ServerError` (see `Response.code`);
        // fall back to string-matching the `<code>: ` prefix for older
        // daemons that dropped the field.
        let code = value.get("code").and_then(Value::as_str);
        let exit = if code == Some("agent_blocked") || error.starts_with("agent_blocked:") {
            3
        } else {
            1
        };
        // Issue #98: a server-reported error under `--json` is the
        // envelope, not a bare stderr string (non-JSON output unchanged).
        return cli_error(json_output, exit, error);
    }
    let data = value.get("data").unwrap_or(&Value::Null);
    // Issue #85: `wait-ready` exits nonzero when the pane is not ready,
    // but the payload (including `ready:false`) is still printed first
    // so a headless caller can read the JSON and the exit code both.
    let not_ready = fail_unless_ready && data.get("ready").and_then(Value::as_bool) != Some(true);
    let mut stdout = io::stdout();
    let result = if json_output {
        serde_json::to_writer(&mut stdout, data)
            .and_then(|_| stdout.write_all(b"\n").map_err(serde_json::Error::io))
            .map_err(io::Error::other)
    } else {
        print_human(data, &mut stdout)
    };
    match result.and_then(|_| stdout.flush()) {
        Ok(()) if not_ready => 1,
        Ok(()) => 0,
        Err(err) => {
            eprintln!("stdout error: {err}");
            3
        }
    }
}

fn build_no_args(flags: &FlagMap) -> Result<Value, UsageError> {
    flags.reject_remaining()?;
    Ok(json!({}))
}

fn build_surface(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({ "surface": flags.required_u64("surface")? }))
}

/// Issue #92: build a `subscribe` request, forwarding the optional client
/// id that scopes durable-notification replay. No `--client` keeps the
/// pre-#92 wire shape (an empty object), which older daemons accept.
fn build_subscribe(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    flags.insert_optional_string(&mut value, "client");
    Ok(value)
}

fn build_pane(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({ "pane": flags.required_u64("pane")? }))
}

/// Issue #214: re-run a dead pane's recorded command in place. `--force`
/// kills a live pane's child first (tmux `respawn-pane -k` semantics);
/// omit the key when absent so the wire default (`false`) applies.
fn build_respawn(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({ "pane": flags.required_u64("pane")? });
    if let Some(force) = flags.optional_bool("force") {
        value["force"] = json!(force);
    }
    Ok(value)
}

fn build_zoom_pane(flags: &FlagMap) -> Result<Value, UsageError> {
    let pane = match flags.optional("pane") {
        Some(s) => Some(parse_u64("pane", &s)?),
        None => None,
    };
    Ok(json!({ "pane": pane }))
}

fn build_screen(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({ "screen": flags.required_u64("screen")? }))
}

/// Issue #100: `--group` closes the workspace's worktree-child
/// workspaces too; without it they survive and the response reports
/// them. May be passed bare (`--group`) or with a value
/// (`--group 1` / `--group 0`).
fn build_close_workspace(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({ "workspace": flags.required_u64("workspace")? });
    if let Some(group) = flags.optional_bool("group") {
        value["group"] = json!(group);
    }
    Ok(value)
}

/// Issue #93: default `send --wait` observed-activity budget (30 s) when
/// `--wait-timeout-ms` is absent. Long enough for an agent to start
/// working after receiving a prompt, short enough not to hang forever.
const DEFAULT_SEND_WAIT_MS: u64 = 30_000;

fn build_send(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({ "surface": flags.required_u64("surface")? });
    if let Some(text) = flags.optional("text") {
        value["text"] = json!(text);
    }
    if let Some(bytes) = flags.optional("bytes") {
        value["bytes"] = json!(bytes);
    }
    // `--send-cr` (boolean flag) appends a literal CR (0x0D) to the written bytes
    // so that fish (and other line-edited REPLs) submit their input buffer.
    // Default false. See `Command::Send::send_cr` in mux-core/src/server.rs.
    if let Some(send_cr) = flags.optional_bool("send-cr") {
        value["send_cr"] = json!(send_cr);
    }
    // `--shell` (issue #35): shell-aware input sanitisation. `raw` (the
    // default, matching pre-#35 passthrough) writes bytes verbatim; a
    // known shell prefixes a `\n` when the text could be mis-parsed;
    // `auto` resolves the pane's shell from /proc on Linux. See
    // `Command::Send::shell` in mux-core/src/server.rs.
    if let Some(shell) = flags.optional("shell") {
        if !matches!(shell.as_str(), "auto" | "fish" | "bash" | "zsh" | "sh" | "nu" | "raw") {
            return Err(UsageError(format!(
                "--shell must be one of auto, fish, bash, zsh, sh, nu, raw (got {shell:?})"
            )));
        }
        value["shell"] = json!(shell);
    }
    // Issue #88: confirmed (receipted) input is the CLI DEFAULT — the
    // command exits 0 only after the daemon observes the input consumed
    // (surface echo/advance or child exit within the timeout).
    // `--no-confirm` (or `--confirm=false`) preserves the pre-#88
    // fire-and-forget behavior; the two flags cannot disagree.
    let confirm_flag = flags.optional_bool("confirm");
    let no_confirm = flags.optional_bool("no-confirm").unwrap_or(false);
    if confirm_flag == Some(true) && no_confirm {
        return Err(UsageError("--confirm and --no-confirm are mutually exclusive".into()));
    }
    let confirm = !no_confirm && confirm_flag != Some(false);
    if confirm {
        value["confirm"] = json!(true);
        if let Some(raw) = flags.optional("timeout-ms") {
            let timeout_ms = parse_u64("timeout-ms", &raw)?;
            if timeout_ms == 0 {
                return Err(UsageError("--timeout-ms must be at least 1".into()));
            }
            value["timeout_ms"] = json!(timeout_ms);
        }
    }
    // Issue #93: `--force` bypasses the blocked-send gate (raw pre-#93
    // behaviour). Boolean flag; may be spelled `--force` or `--force=true`.
    if let Some(force) = flags.optional_bool("force") {
        value["force"] = json!(force);
    }
    // Issue #93: `--wait` requests observed-transition success — the
    // command returns only after the target agent is seen to enter
    // working/blocked at/after this send. `--wait-timeout-ms` bounds it
    // (default 30 s if absent). `--wait` must have a value form too
    // (`--wait=false` disables), so a bare `--wait` reads as true.
    if let Some(wait) = flags.optional_bool("wait") {
        if wait {
            let timeout_ms = match flags.optional("wait-timeout-ms") {
                Some(raw) => parse_u64("wait-timeout-ms", &raw)?,
                None => DEFAULT_SEND_WAIT_MS,
            };
            value["wait_activity_ms"] = json!(timeout_ms);
        } else if flags.optional("wait-timeout-ms").is_some() {
            return Err(UsageError(
                "--wait-timeout-ms requires --wait (nothing to wait for otherwise)".into(),
            ));
        }
    } else if flags.optional("wait-timeout-ms").is_some() {
        return Err(UsageError(
            "--wait-timeout-ms requires --wait (nothing to wait for otherwise)".into(),
        ));
    }
    if value.get("text").is_none() && value.get("bytes").is_none() {
        let mut text = String::new();
        io::stdin()
            .read_to_string(&mut text)
            .map_err(|err| UsageError(format!("failed to read stdin: {err}")))?;
        value["text"] = json!(text);
    }
    Ok(value)
}

fn build_write_bytes(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({ "bytes": flags.required("bytes")? });
    flags.insert_optional_u64(&mut value, "surface")?;
    Ok(value)
}

fn build_answer(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    flags.insert_optional_u64(&mut value, "surface")?;
    let key = flags.required("key")?;
    let bytes: &[u8] = match key.to_lowercase().as_str() {
        "down" | "arrow-down" | "arrow_down" => b"\x1b[B",
        "up" | "arrow-up" | "arrow_up" => b"\x1b[A",
        "enter" | "return" => b"\r",
        "esc" | "escape" => b"\x1b",
        "ctrl-c" | "ctrl+c" | "c-c" => b"\x03",
        "1" => b"1",
        "2" => b"2",
        "3" => b"3",
        "4" => b"4",
        "5" => b"5",
        "6" => b"6",
        "7" => b"7",
        "8" => b"8",
        "9" => b"9",
        _ => {
            return Err(UsageError(format!(
                "unrecognized answer key {key:?}; expected one of: down, up, enter, esc, ctrl-c, 1-9"
            )))
        }
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    value["bytes"] = json!(encoded);
    value["origin"] = json!("operator-hatch");
    Ok(value)
}

fn build_new_tab(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    flags.insert_optional_u64(&mut value, "pane")?;
    flags.insert_optional_string(&mut value, "cwd");
    flags.insert_optional_size(&mut value)?;
    // Issue #77 AC4: `--branch` creates a worktree and spawns the tab
    // inside it; `--prompt-file` reads the same keys from a leading
    // frontmatter block. The two are mutually exclusive so there is
    // never a precedence question.
    if let Some(path) = flags.optional("prompt-file") {
        if flags.optional("branch").is_some() || flags.optional("label").is_some() {
            return Err(UsageError(
                "--prompt-file frontmatter cannot be combined with --branch/--label".into(),
            ));
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|err| UsageError(format!("failed to read --prompt-file {path:?}: {err}")))?;
        let (branch, label) = parse_prompt_frontmatter(&text)?;
        if let Some(branch) = branch {
            value["branch"] = json!(branch);
        }
        if let Some(label) = label {
            value["label"] = json!(label);
        }
    } else {
        flags.insert_optional_string(&mut value, "branch");
        flags.insert_optional_string(&mut value, "label");
    }
    // Issue #76: `--exec -- <argv...>` / `--env K=V,K2=V2` layer on top
    // of any worktree/frontmatter choices.
    insert_exec_env(flags, &mut value)?;
    Ok(value)
}

/// Issue #76: `--exec -- <argv...>` (verbatim argv passthrough) → the
/// socket command's `command` field, plus the env half via [`insert_env`].
fn insert_exec_env(flags: &FlagMap, value: &mut Value) -> Result<(), UsageError> {
    if let Some(argv) = &flags.exec {
        value["command"] = json!(argv);
    }
    insert_env(flags, value)
}

/// Issue #211: `--env K=V,K2=V2` and `--env-file <path>` → the socket
/// command's `env` field (a string → string object, read client-side; the
/// wire never carries a path). ONE KEY=VALUE splitter is shared by both
/// sources; `--env` overrides `--env-file` (plan D4).
fn insert_env(flags: &FlagMap, value: &mut Value) -> Result<(), UsageError> {
    let mut map = serde_json::Map::new();
    if let Some(path) = flags.optional("env-file") {
        for (key, val) in read_env_file(&path)? {
            map.insert(key, json!(val));
        }
    }
    if let Some(env) = flags.optional("env") {
        for pair in env.split(',') {
            let (key, val) = split_env_entry(pair).map_err(|e| match e {
                EnvEntryError::MissingEq => {
                    UsageError(format!("--env entries must be K=V (got {pair:?})"))
                }
                EnvEntryError::EmptyKey => UsageError("--env keys cannot be empty".to_string()),
            })?;
            map.insert(key.to_string(), json!(val));
        }
    }
    // Default behaviour is unchanged: an empty env/file emits no key at all.
    if !map.is_empty() {
        value["env"] = Value::Object(map);
    }
    Ok(())
}

/// Issue #211: why a `KEY=VALUE` entry could not be split. Deliberately
/// carries no text — a malformed entry may be a secret, and the callers
/// must never echo it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvEntryError {
    MissingEq,
    EmptyKey,
}

/// Issue #211: ONE splitter for both `--env` pairs and `--env-file` lines.
/// Splits on the FIRST `=`, so a value may itself contain one; the key must
/// be non-empty, the value may be empty; neither side is trimmed.
fn split_env_entry(entry: &str) -> Result<(&str, &str), EnvEntryError> {
    let Some((key, val)) = entry.split_once('=') else {
        return Err(EnvEntryError::MissingEq);
    };
    if key.is_empty() {
        return Err(EnvEntryError::EmptyKey);
    }
    Ok((key, val))
}

/// Issue #211: read a `--env-file` (line-oriented `KEY=VALUE`). Blank lines
/// and `#` comment lines (first non-blank char) are skipped; entries go
/// through [`split_env_entry`]; a repeated key keeps the later line. Errors
/// name the path (and the line number for a malformed line) but NEVER the
/// line text — it may be a secret.
fn read_env_file(path: &str) -> Result<Vec<(String, String)>, UsageError> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| UsageError(format!("failed to read --env-file {path}: {err}")))?;
    let mut entries = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (key, val) = split_env_entry(line).map_err(|_| {
            UsageError(format!("--env-file {path} line {} is not K=V", index + 1))
        })?;
        entries.push((key.to_string(), val.to_string()));
    }
    Ok(entries)
}

/// Parse a leading `---` frontmatter block from an agent prompt file
/// (issue #77 AC4). A file that does not start with `---` has no
/// frontmatter and yields `(None, None)`. Strict, per the repo rule
/// that parse errors propagate instead of silently defaulting: the
/// block must close with a `---` line, only `branch`/`label` keys are
/// allowed, keys may not repeat, and values must be non-empty.
fn parse_prompt_frontmatter(text: &str) -> Result<(Option<String>, Option<String>), UsageError> {
    let mut lines = text.lines();
    if lines.next().map(|first| first.trim_end_matches('\r')) != Some("---") {
        return Ok((None, None));
    }
    let mut branch: Option<String> = None;
    let mut label: Option<String> = None;
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line == "---" {
            return Ok((branch, label));
        }
        if line.trim().is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            return Err(UsageError(format!(
                "malformed frontmatter line {line:?}: expected `key: value`"
            )));
        };
        let value = value.trim();
        if value.is_empty() {
            return Err(UsageError(format!("frontmatter key {key:?} needs a non-empty value")));
        }
        let slot = match key.trim() {
            "branch" => &mut branch,
            "label" => &mut label,
            other => {
                return Err(UsageError(format!(
                    "unknown frontmatter key {other:?} (want branch or label)"
                )));
            }
        };
        if slot.is_some() {
            return Err(UsageError(format!("duplicate frontmatter key {key:?}")));
        }
        *slot = Some(value.to_string());
    }
    Err(UsageError("unterminated frontmatter block: missing closing `---`".into()))
}

fn build_new_browser_tab(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({ "url": flags.required("url")? });
    flags.insert_optional_u64(&mut value, "pane")?;
    flags.insert_optional_size(&mut value)?;
    Ok(value)
}

fn build_new_workspace(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    flags.insert_optional_string(&mut value, "name");
    flags.insert_optional_size(&mut value)?;
    Ok(value)
}

fn build_new_screen(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    flags.insert_optional_u64(&mut value, "workspace")?;
    flags.insert_optional_size(&mut value)?;
    Ok(value)
}

fn build_split(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({ "pane": flags.required_u64("pane")?, "dir": flags.required_dir()? });
    flags.insert_optional_size(&mut value)?;
    // Issue #77 AC4: branch/label record a worktree on the new pane.
    flags.insert_optional_string(&mut value, "branch");
    flags.insert_optional_string(&mut value, "label");
    // Issue #76: --exec / --env layer on top.
    insert_exec_env(flags, &mut value)?;
    Ok(value)
}

fn build_set_ratio(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({
        "pane": flags.required_u64("pane")?,
        "dir": flags.required_dir()?,
        "ratio": flags.required_f32("ratio")?,
    }))
}

fn build_set_default_colors(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    flags.insert_optional_string(&mut value, "fg");
    flags.insert_optional_string(&mut value, "bg");
    Ok(value)
}

fn build_set_window_title(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({ "title": flags.required("title")? }))
}

fn build_rename_pane(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({ "pane": flags.required_u64("pane")?, "name": flags.required("name")? }))
}

fn build_rename_surface(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({ "surface": flags.required_u64("surface")?, "name": flags.required("name")? }))
}

fn build_rename_screen(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({ "screen": flags.required_u64("screen")?, "name": flags.required("name")? }))
}

fn build_rename_workspace(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({ "workspace": flags.required_u64("workspace")?, "name": flags.required("name")? }))
}

/// `pane-worktree-create` (issue #77): `--branch` names the branch to
/// create via `git worktree add -b`; `--label` is a display badge.
fn build_pane_worktree_create(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value =
        json!({ "pane": flags.required_u64("pane")?, "branch": flags.required("branch")? });
    flags.insert_optional_string(&mut value, "label");
    Ok(value)
}

fn build_pane_worktree_list(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({ "pane": flags.required_u64("pane")? }))
}

fn build_pane_worktree_remove(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({
        "pane": flags.required_u64("pane")?,
        "branch": flags.required("branch")?,
    }))
}

/// Rewrite the issue-#77 three-word verb form (`mtyx pane worktree
/// create ...`) into the canonical flat verb (`pane-worktree-create`)
/// at the first-command position, so the issue's documented invocation
/// works verbatim while the wire protocol keeps the flat kebab-case
/// shape every other verb uses (scout plan §2.8). Called from `main`
/// BEFORE `is_cli_invocation`, which otherwise would not recognise the
/// triple as a CLI invocation at all.
pub(crate) fn rewrite_pane_worktree_alias(args: &mut Vec<String>) {
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" | "--session" => i += 2,
            // Issue #98: `--flag=value` spellings of the global flags.
            arg if arg.starts_with("--socket=") || arg.starts_with("--session=") => i += 1,
            "--json" => i += 1,
            "pane"
                if args.get(i + 1).map(String::as_str) == Some("worktree")
                    && matches!(
                        args.get(i + 2).map(String::as_str),
                        Some("create" | "list" | "remove")
                    ) =>
            {
                let flat = format!("pane-worktree-{}", args[i + 2]);
                args.splice(i..i + 3, [flat]);
                return;
            }
            _ => return,
        }
    }
}

/// Issue #91: tmux-style verb shorthands, rewritten to the canonical
/// spelling at the verb position (the first token after the global
/// `--socket`/`--session`/`--json` flags) BEFORE dispatch. Exact
/// whole-word match only — never a prefix match — so `ls` cannot
/// shadow `list-sessions`, `new` cannot shadow `new-tab`, and `at`
/// cannot shadow `attach-surface`. Because the rewrite lands before
/// `is_cli_invocation`/`cli::run`, every handler downstream of dispatch
/// sees the long form: the socket request's `cmd` field — what the
/// server switches on — is byte-identical to the long-form invocation,
/// so the `--json` contract is unchanged. `at` targets the TUI
/// `attach` subcommand (not a control-socket verb), so `mtyx at`
/// dispatches exactly like `mtyx attach`. `send` is not aliased: it is
/// already the short form, no longer spelling exists.
const VERB_ALIASES: &[(&str, &str)] = &[
    ("ls", "list-workspaces"),
    ("new", "new-workspace"),
    ("at", "attach"),
    ("read", "read-screen"),
    ("shot", "screenshot"),
    // Issue #136: `gc` collects the stale `.sock`/`.pid` pairs through the
    // same `kill-stale` code path — an alias, not a second verb, so the
    // completions verb-count pin is unaffected.
    ("gc", "kill-stale"),
];

pub(crate) fn resolve_verb_alias(args: &mut [String]) {
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" | "--session" => i += 2,
            // Issue #98: `--flag=value` spellings of the global flags.
            arg if arg.starts_with("--socket=") || arg.starts_with("--session=") => i += 1,
            "--json" => i += 1,
            arg => {
                if let Some((_, canonical)) = VERB_ALIASES.iter().find(|(a, _)| *a == arg) {
                    args[i] = (*canonical).to_string();
                }
                return;
            }
        }
    }
}

/// A colour value is required so an omitted flag never silently clears
/// the workspace colour. `--color` is primary; `--colour` remains an alias.
fn build_set_workspace_color(flags: &FlagMap) -> Result<Value, UsageError> {
    let workspace = flags.required_u64("workspace")?;
    let color = match (flags.optional("color"), flags.optional("colour")) {
        (Some(_), Some(_)) => return Err(UsageError("use only one of --color or --colour".into())),
        (Some(value), None) | (None, Some(value)) => value,
        (None, None) => return Err(UsageError("missing --color".into())),
    };
    let colour = if color.is_empty() { Value::Null } else { json!(color) };
    Ok(json!({ "workspace": workspace, "colour": colour }))
}

fn build_set_status(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({ "icon": flags.required("icon")? });
    flags.insert_optional_u64(&mut value, "workspace")?;
    Ok(value)
}

fn build_workspace_color(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({ "name": flags.required("name")?, "color": flags.required("color")? }))
}

fn build_trigger_flash(flags: &FlagMap) -> Result<Value, UsageError> {
    let workspace = flags.required_u64("workspace")?;
    let mut value = json!({ "workspace": workspace });
    flags.insert_optional_u64(&mut value, "surface")?;
    Ok(value)
}

fn build_resize_surface(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({
        "surface": flags.required_u64("surface")?,
        "cols": flags.required_u16("cols")?,
        "rows": flags.required_u16("rows")?,
    }))
}

fn build_select_tab(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = selector_request(flags)?;
    flags.insert_optional_u64(&mut value, "pane")?;
    Ok(value)
}

fn build_select_screen(flags: &FlagMap) -> Result<Value, UsageError> {
    selector_request(flags)
}

fn build_select_workspace(flags: &FlagMap) -> Result<Value, UsageError> {
    selector_request(flags)
}

fn build_move_tab(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({
        "surface": flags.required_u64("surface")?,
        "pane": flags.required_u64("pane")?,
        "index": flags.required_usize("index")?,
    }))
}

fn build_move_workspace(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({
        "workspace": flags.required_u64("workspace")?,
        "index": flags.required_usize("index")?,
    }))
}

fn build_scroll_surface(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({
        "surface": flags.required_u64("surface")?,
        "delta": flags.required_isize("delta")?,
    }))
}

/// Issue #92: build a `notify-ack` request. `--all` is a bare boolean and
/// is the default; `--id <n>` targets a specific notification. Passing
/// both `--all` and `--id` is rejected rather than guessed at (a silent
/// precedence pick would make an ack that means the opposite easy to
/// write by accident).
fn build_notify_ack(flags: &FlagMap) -> Result<Value, UsageError> {
    let all = flags.optional_bool("all").unwrap_or(false);
    let id = match flags.optional("id") {
        Some(raw) => Some(parse_u64("id", &raw)?),
        None => None,
    };
    if all && id.is_some() {
        return Err(UsageError("--all and --id are mutually exclusive".to_string()));
    }
    let mut value = json!({});
    flags.insert_optional_u64(&mut value, "surface")?;
    if let Some(id) = id {
        value["notification_id"] = json!(id);
    }
    flags.insert_optional_string(&mut value, "client");
    Ok(value)
}

fn build_report_agent(flags: &FlagMap) -> Result<Value, UsageError> {
    // Issue #75 AC1: --surface defaults to $MTYX_MUX_SURFACE so a pane's
    // own child (hook or agent) can self-report without knowing its id.
    let surface = match flags.optional("surface") {
        Some(raw) => parse_u64("surface", &raw)?,
        None => match std::env::var("MTYX_MUX_SURFACE") {
            Ok(value) => parse_u64("MTYX_MUX_SURFACE", &value)?,
            Err(_) => {
                return Err(UsageError(
                    "--surface is required (or run inside a mtyx pane via $MTYX_MUX_SURFACE)"
                        .into(),
                ));
            }
        },
    };
    // --source defaults to "socket": an in-pane self-report keeps the
    // existing authority model where hook reports still override it.
    let mut value = json!({
        "surface": surface,
        "state": flags.required("state")?,
        "source": flags.optional("source").unwrap_or_else(|| "socket".into()),
    });
    if let Some(session) = flags.optional("agent-session") {
        value["session"] = json!(session);
    }
    if let Some(agent) = flags.optional("agent") {
        value["agent"] = json!(agent);
    }
    if let Some(message) = flags.optional("message") {
        value["message"] = json!(message);
    }
    Ok(value)
}

fn build_list_agents(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    flags.insert_optional_u64(&mut value, "surface")?;
    flags.insert_optional_string(&mut value, "state");
    Ok(value)
}

/// Issue #78 AC4: `agent-pattern-add`. Patterns are substring/glob (`*`
/// wildcard), not regex — validated server-side against the same values.
fn build_agent_pattern_add(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({
        "name": flags.required("name")?,
        "pattern": flags.required("pattern")?,
    });
    flags.insert_optional_string(&mut value, "kind");
    flags.insert_optional_string(&mut value, "confidence");
    if let Some(ci) = flags.optional_bool("case-insensitive") {
        value["case_insensitive"] = json!(ci);
    }
    Ok(value)
}

fn build_agent_read(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({ "target": flags.required("target")? });
    if let Some(source) = flags.optional("source") {
        if !matches!(source.as_str(), "visible" | "recent" | "recent-unwrapped") {
            return Err(UsageError(format!(
                "--source must be one of visible, recent, recent-unwrapped (got {source:?})"
            )));
        }
        value["source"] = json!(source);
    }
    if let Some(lines) = flags.optional("lines") {
        value["lines"] = json!(parse_usize("lines", &lines)?);
    }
    // D2.2: `--force` bypasses the server-side `agent_not_idle` gate
    // (mirrors `send --force` vs the `agent_blocked` gate).
    if let Some(f) = flags.optional_bool("force") {
        value["force"] = json!(f);
    }
    Ok(value)
}

fn build_agent_pattern_remove(flags: &FlagMap) -> Result<Value, UsageError> {
    Ok(json!({ "name": flags.required("name")? }))
}

fn build_agent_send(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({
        "target": flags.required("target")?,
        "text": flags.required("text")?,
    });
    if let Some(shell) = flags.optional("shell") {
        if !matches!(shell.as_str(), "auto" | "fish" | "bash" | "zsh" | "sh" | "nu" | "raw") {
            return Err(UsageError(format!(
                "--shell must be one of auto, fish, bash, zsh, sh, nu, raw (got {shell:?})"
            )));
        }
        value["shell"] = json!(shell);
    }
    Ok(value)
}

/// D1: `agent-prompt` — the gated text+CR write into a named agent's
/// pane. Mirrors `agent-send`'s build plus `--force`; the blocked gate
/// itself lives server-side (copied verbatim from `send`).
fn build_agent_prompt(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({
        "target": flags.required("target")?,
        "text": flags.required("text")?,
    });
    if let Some(force) = flags.optional_bool("force") {
        value["force"] = json!(force);
    }
    Ok(value)
}

/// D1: `agent-start` — the carried flags for the two-RPC runner. The
/// actual requests are assembled by `run_agent_start` (new-tab via
/// `build_new_tab`, then agent-register); this documents the schema and
/// keeps a direct flat invocation parseable.
fn build_agent_start(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({ "name": flags.required("name")? });
    flags.insert_optional_string(&mut value, "cwd");
    flags.insert_optional_u64(&mut value, "pane")?;
    flags.insert_optional_size(&mut value)?;
    insert_exec_env(flags, &mut value)?;
    Ok(value)
}

fn build_wait_for(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({
        "surface": flags.required_u64("surface")?,
        "pattern": flags.required("pattern")?,
        "timeout_ms": flags.required_u64("timeout-ms")?,
    });
    // Issue #212: `--new-only` ignores everything on screen when the verb
    // starts (scrollback included) and matches only output produced after
    // it. Only a literal `true` is put on the wire, so a default request
    // stays byte-identical to the pre-#212 payload (an old daemon ignores
    // the extra field and runs the full-screen scan; its reply then lacks
    // the `new_only` key the new daemon adds).
    if flags.optional_bool("new-only") == Some(true) {
        value["new_only"] = json!(true);
    }
    Ok(value)
}

fn build_run(flags: &FlagMap) -> Result<Value, UsageError> {
    let has_argv = flags.exec.as_ref().map(|a| !a.is_empty()).unwrap_or(false);
    let has_cmd = flags.optional("command").is_some();
    if has_argv && has_cmd {
        return Err(UsageError("argv and command are mutually exclusive".to_string()));
    }
    if !has_argv && !has_cmd {
        return Err(UsageError("argv or command is required".to_string()));
    }
    let has_pane = flags.optional("pane").is_some();
    let is_new_ws = flags.optional_bool("new-workspace").unwrap_or(false);
    if has_pane && is_new_ws {
        return Err(UsageError("--pane and --new-workspace are mutually exclusive".to_string()));
    }

    let mut value = json!({});
    if let Some(argv) = &flags.exec {
        value["argv"] = json!(argv);
    }
    flags.insert_optional_string(&mut value, "command");
    flags.insert_optional_string(&mut value, "cwd");
    flags.insert_optional_u64(&mut value, "pane")?;
    if is_new_ws {
        value["new_workspace"] = json!(true);
    }
    flags.insert_optional_string(&mut value, "name");
    flags.insert_optional_size(&mut value)?;
    // Issue #211: `run`'s argv rides `argv`, so this must NOT go through
    // `insert_exec_env` (which would write `command`).
    insert_env(flags, &mut value)?;
    Ok(value)
}

fn build_wait_ready(flags: &FlagMap) -> Result<Value, UsageError> {
    // Issue #85: required surface id; `--timeout` is optional (the
    // server defaults it) and in milliseconds, mirroring
    // `wait-agent-status`'s flag spelling.
    let mut value = json!({ "surface": flags.required_u64("surface")? });
    if let Some(timeout) = flags.optional("timeout") {
        value["timeout_ms"] = json!(parse_u64("timeout", &timeout)?);
    }
    Ok(value)
}

fn build_wait_agent_status(flags: &FlagMap) -> Result<Value, UsageError> {
    // Issue #75 AC5: the issue's flag names (--status / --timeout in ms),
    // mapped onto the wire's state/timeout_ms.
    let status = flags.required("status")?;
    if !matches!(status.as_str(), "idle" | "working" | "blocked" | "done" | "unknown") {
        return Err(UsageError(format!(
            "--status must be one of idle, working, blocked, done, unknown (got {status:?})"
        )));
    }
    let mut value = json!({
        "target": flags.required("target")?,
        "state": status,
        "timeout_ms": parse_u64("timeout", &flags.required("timeout")?)?,
    });
    // Issue #93: `--require-transition` demands an OBSERVED change into
    // the target state at/after this call, rather than accepting a cached
    // state that already matched (see `Command::WaitAgentStatus`).
    if let Some(require) = flags.optional_bool("require-transition") {
        value["require_transition"] = json!(require);
    }
    Ok(value)
}

/// Issue #93: `wait-agent-status --require-transition` is applied by the
/// builder below; declared here so the flag spelling lives in one place.
const _WAIT_AGENT_TRANSITION_DOC: &str = "--require-transition";

/// D1 (`mtyx agent wait`): the default wait budget the noun rewrite
/// supplies when `--timeout` is absent. The flat `wait-agent-status`
/// verb REQUIRES `--timeout`; the rewrite always provides one so the
/// CLI's socket read-timeout override (keyed on the parsed `timeout`
/// flag) tracks the real budget instead of dying at the 10 s default.
/// 60 s covers a turn that ends in an approval prompt without hanging
/// a script forever; the server caps at 10 min
/// (`MAX_AGENT_WAIT_MS`).
pub(crate) const DEFAULT_AGENT_WAIT_MS: u64 = 60_000;

fn build_kill_session(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    flags.insert_optional_string(&mut value, "session");
    Ok(value)
}

/// Issue #138: `list-sessions [--gc|--no-gc]` needs no `build` payload: the
/// verb is special-cased in `run_command` before the generic `build` hook
/// runs, so it keeps [`build_no_args`] like the other client-side verbs and
/// the `--gc`/`--no-gc` conflict is validated once, in `run_list_sessions`
/// (review finding F3).

/// Issue #136: `kill-stale --dry-run`. The verb is client-side (it never
/// issues a socket request), so this payload is inert — it exists only so
/// the flag passes parsing and reaches `run_kill_stale`.
fn build_kill_stale(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    if let Some(dry_run) = flags.optional_bool("dry-run") {
        value["dry_run"] = json!(dry_run);
    }
    Ok(value)
}

/// Layout-verb parsers carry their flags; the runners below do the
/// required-flag checks, the file I/O, and their own exit-code maps
/// (issue #76).
fn build_layout_export(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    flags.insert_optional_string(&mut value, "workspace");
    flags.insert_optional_string(&mut value, "output");
    Ok(value)
}

fn build_layout_apply(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    flags.insert_optional_string(&mut value, "input");
    flags.insert_optional_string(&mut value, "workspace");
    Ok(value)
}

fn build_layout_export_all(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    flags.insert_optional_string(&mut value, "output-dir");
    Ok(value)
}

/// Issue #84 screenshot parser: carries the flags (the positional <file>
/// already landed in `output` during parse); the runner does the
/// required checks, the file I/O, and the exit-code map — special-cased
/// in `run_command` like the layout verbs.
fn build_screenshot(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    flags.insert_optional_string(&mut value, "surface");
    flags.insert_optional_string(&mut value, "output");
    Ok(value)
}

fn build_update(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    if let Some(check) = flags.optional_bool("check") {
        value["check"] = json!(check);
    }
    Ok(value)
}

fn run_update(flags: &FlagMap) -> i32 {
    let check_only = flags.optional_bool("check").unwrap_or(false);
    crate::self_update::run(check_only)
}

/// `rename-session` parser: carry the `--old`/`--new` flags. The real
/// connect/send (and CLI-side name validation + exit-code map) live in
/// `run_rename_session`, which is special-cased in `run_command` like
/// the other name-keyed verbs (list/kill-session/kill-stale).
fn build_rename_session(flags: &FlagMap) -> Result<Value, UsageError> {
    let mut value = json!({});
    flags.insert_optional_string(&mut value, "old");
    flags.insert_optional_string(&mut value, "new");
    Ok(value)
}

/// Runtime dir honoured by `global` for the name-keyed verbs
/// (`kill-session`, `rename-session`): the parent of an explicit
/// `--socket`, else the canonical `platform::runtime_dir()`.
/// Deliberately NOT legacy-aware — those verbs address one exact
/// directory; legacy probing belongs to [`discover_sessions`] and
/// `mux_core::server::client_socket_path`.
pub(crate) fn get_runtime_dir(global: &GlobalArgs) -> PathBuf {
    global
        .socket
        .as_ref()
        .and_then(|s| s.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(mux_core::platform::runtime_dir)
}

/// Directories [`discover_sessions`] scans, in precedence order
/// (issue #83).
///
/// An explicit `--socket <parent>/x.sock` pins discovery to exactly that
/// parent — verbatim, no legacy fallback: the caller asked for one
/// specific location and must not see unrelated roots. Otherwise the
/// canonical `mtyx-<uid>` root is scanned first, then the pre-rename
/// `cmux-<uid>` root, so sessions still served by a live legacy daemon
/// stay listable and attachable. The legacy root is probe-only: the
/// server never binds it.
fn discovery_roots(global: &GlobalArgs) -> Vec<PathBuf> {
    match global.socket.as_ref().and_then(|s| s.parent()) {
        Some(parent) => vec![parent.to_path_buf()],
        None => vec![mux_core::platform::runtime_dir(), mux_core::platform::legacy_runtime_dir()],
    }
}

pub(crate) fn read_pid_file(path: &std::path::Path) -> Option<u32> {
    if let Ok(content) = std::fs::read_to_string(path) {
        content.trim().parse::<u32>().ok()
    } else {
        None
    }
}

/// One discovered mtyx session (issue #63 L1).
///
/// `socket_path` is the exact path to reconnect to; `mtime` is for the
/// picker's newest-first sort (pid-file mtime preferred — the socket mtime
/// can shift on each connect — falling back to socket mtime, then `None`).
#[derive(Clone, Debug)]
pub(crate) struct DiscoveredSession {
    pub(crate) session: String,
    pub(crate) socket_path: PathBuf,
    pub(crate) pid: Option<u32>,
    pub(crate) live: bool,
    pub(crate) mtime: Option<std::time::SystemTime>,
}

/// Socket-centric discovery of mtyx sessions across the runtime roots
/// selected by [`discovery_roots`] (issue #83): the canonical `mtyx-<uid>`
/// dir AND, unless `--socket` pinned discovery to one parent, the legacy
/// `cmux-<uid>` dir. One row per `*.sock`: derive the pid via
/// `server::pid_path`, liveness via `server::is_session_socket_live`, and
/// an mtime for uptime sort. Shared by `run_list_sessions`,
/// `run_kill_stale`, `run_attach_session_list_json`, and the interactive
/// picker. Returned unsorted (read_dir order is filesystem-dependent);
/// callers sort as needed. Each row's `socket_path` names the root it was
/// found in, so attach reconnects to the right (possibly legacy) socket.
pub(crate) fn discover_sessions(global: &GlobalArgs) -> Vec<DiscoveredSession> {
    discover_sessions_in_roots(&discovery_roots(global))
}

/// Issue #138: enumerate sessions and optionally reap stale `.sock`/`.pid`
/// pairs in-place via the single [`reap_stale_discovered`] sweep path.
/// Returns `(surviving_sessions, swept_count)`.
///
/// The reap is scoped to the guarded runtime roots (canonical `mtyx-<uid>`
/// and pre-rename `cmux-<uid>`) even when an explicit `--socket` pinned
/// discovery to another directory: out-of-root pairs are reported but left
/// untouched (review finding F1; the same scope [`sweep_stale_sessions`]
/// has always honoured for the #137 startup sweep).
pub(crate) fn discover_sessions_with_gc(
    global: &GlobalArgs,
    gc: bool,
) -> (Vec<DiscoveredSession>, usize) {
    let mut sessions = discover_sessions(global);
    let swept = if gc {
        let before = sessions.len();
        sessions.retain_mut(|s| {
            if !is_in_guarded_runtime_root(&s.socket_path) {
                return true;
            }
            reap_stale_row(s, None)
        });
        before - sessions.len()
    } else {
        0
    };
    (sessions, swept)
}

/// True when `socket_path` lives directly in one of the guarded runtime
/// roots. The enumerate-time GC ([`discover_sessions_with_gc`]) refuses to
/// unlink anything outside them, so a `--socket`-scoped `list-sessions`
/// cannot delete mtyx-named files in a directory mtyx does not own.
fn is_in_guarded_runtime_root(socket_path: &std::path::Path) -> bool {
    match socket_path.parent() {
        Some(parent) => {
            parent == mux_core::platform::runtime_dir().as_path()
                || parent == mux_core::platform::legacy_runtime_dir().as_path()
        }
        None => false,
    }
}

/// [`discover_sessions`] with an explicit, ordered root list. Roots are
/// scanned in order and a session name already seen in an earlier root is
/// skipped, so on a same-named collision the canonical root (scanned
/// first) wins. Split out from `discover_sessions` so unit tests can drive
/// two synthetic roots without mutating process-global environment.
fn discover_sessions_in_roots(roots: &[PathBuf]) -> Vec<DiscoveredSession> {
    let mut out: Vec<DiscoveredSession> = Vec::new();
    for dir in roots {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("sock") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if out.iter().any(|s| s.session == stem) {
                continue;
            }
            let pid_p = mux_core::server::pid_path(&path);
            let pid = read_pid_file(&pid_p);
            let live = mux_core::server::is_session_socket_live(&path);
            let mtime = std::fs::metadata(&pid_p)
                .and_then(|m| m.modified())
                .or_else(|_| std::fs::metadata(&path).and_then(|m| m.modified()))
                .ok();
            out.push(DiscoveredSession {
                session: stem.to_string(),
                socket_path: path,
                pid,
                live,
                mtime,
            });
        }
    }
    out
}

fn run_list_sessions(global: &GlobalArgs, flags: &FlagMap) -> i32 {
    let gc_flag = flags.optional_bool("gc");
    let no_gc_flag = flags.optional_bool("no-gc");
    if gc_flag == Some(true) && no_gc_flag == Some(true) {
        return cli_error(global.json, 2, "mtyx: use only one of --gc or --no-gc");
    }
    // Issue #138: human-readable `list-sessions` lazily reaps stale pairs by
    // default (`--no-gc` or `--gc 0` opts out); `--json` stays read-only by
    // default so existing scripts/dashboards are never surprised by mutation
    // unless they opt in with `--gc` (which adds `"swept": N` to the envelope).
    let should_gc = if global.json {
        gc_flag == Some(true) && no_gc_flag != Some(true)
    } else {
        no_gc_flag != Some(true) && gc_flag != Some(false)
    };

    let (mut sessions, swept) = discover_sessions_with_gc(global, should_gc);
    // Preserve the historical alphabetical order: the old impl built the
    // name set from a BTreeSet, and read_dir order is filesystem-dependent.
    sessions.sort_by(|a, b| a.session.cmp(&b.session));

    if global.json {
        let json_list: Vec<Value> = sessions
            .iter()
            .map(|s| {
                json!({
                    "session": s.session,
                    "name": s.session,
                    "pid": s.pid,
                    "status": if s.live { "live" } else { "stale" },
                })
            })
            .collect();
        let payload = if should_gc {
            json!({ "sessions": json_list, "swept": swept })
        } else {
            json!({ "sessions": json_list })
        };
        if serde_json::to_writer(io::stdout(), &payload).is_ok() {
            println!();
            0
        } else {
            3
        }
    } else {
        // Issue #138 AC5/F6: the default-on human path is mutating, so say
        // what it removed. stderr leaves stdout's shape stable for existing
        // consumers (a status bar or a `watch` loop scraping the rows).
        if swept > 0 {
            eprintln!("mtyx: swept {swept} stale session(s)");
        }
        // Optional issue-#83 affordance: badge rows whose socket lives in
        // the legacy `cmux-<uid>` root so the origin is visible in human
        // output too (--json carries socket_path per entry already).
        let legacy_root = mux_core::platform::legacy_runtime_dir();
        for s in &sessions {
            let pid_str = s.pid.map(|p| p.to_string()).unwrap_or_else(|| "-".to_string());
            let status = if s.live { "live" } else { "stale" };
            if s.socket_path.parent() == Some(legacy_root.as_path()) {
                println!("{} {} {} legacy", s.session, pid_str, status);
            } else {
                println!("{} {} {}", s.session, pid_str, status);
            }
        }
        0
    }
}

/// `mtyx attach --session-list --json` (issue #63 L1): non-interactive
/// discovery dump. Same shape as `run_list_sessions`'s JSON branch PLUS a
/// `socket_path` per entry, so a caller can reconnect to the exact socket
/// — important when discovery is scoped by `--socket <parent>/x.sock` and
/// `runtime_dir()` would resolve elsewhere, and since issue #83 also for
/// legacy `cmux-<uid>` sessions, whose `socket_path` names that root.
/// Exit 0; 3 on write error.
pub(crate) fn run_attach_session_list_json(global: &GlobalArgs) -> i32 {
    let mut sessions = discover_sessions(global);
    sessions.sort_by(|a, b| a.session.cmp(&b.session));
    let json_list: Vec<Value> = sessions
        .iter()
        .map(|s| {
            json!({
                "session": s.session,
                "name": s.session,
                "pid": s.pid,
                "status": if s.live { "live" } else { "stale" },
                "socket_path": s.socket_path.display().to_string(),
            })
        })
        .collect();
    let payload = json!({ "sessions": json_list });
    if serde_json::to_writer(io::stdout(), &payload).is_ok() {
        println!();
        0
    } else {
        3
    }
}

/// Signal a session daemon: SIGTERM/SIGKILL on unix; on Windows there
/// is no cross-console graceful signal (a headless daemon has no
/// console for GenerateConsoleCtrlEvent), so both spellings
/// hard-terminate via TerminateProcess — `kill-session` on Windows is
/// effectively always the escalated form. Documented degradation.
#[cfg(unix)]
fn signal_session_pid(pid: u32, kill: bool) {
    let sig = if kill { libc::SIGKILL } else { libc::SIGTERM };
    let _ = unsafe { libc::kill(pid as libc::pid_t, sig) };
}

#[cfg(windows)]
fn signal_session_pid(pid: u32, _kill: bool) {
    let _ = pid;
    // mux-core owns the OpenProcess/TerminateProcess plumbing.
    // Public re-export keeps mux-tui free of direct windows-sys use here.
    mux_core::win_terminate_pid(pid);
}

/// Kill the mtyx process owning `socket_path` (SIGTERM, escalate to SIGKILL
/// after 2s, reap up to 1s more) and remove its `.sock`/`.pid`. Shared by
/// `run_kill_session` and the picker's kill-focused (Claim 3). Returns true
/// if the pidfile named a live mtyx process that was signalled (regardless
/// of whether it died in time); false if there was no pid / no mtyx process.
/// The `.sock`/`.pid` are removed unconditionally, matching the historical
/// `run_kill_session` behaviour.
pub(crate) fn kill_session_at(socket_path: &std::path::Path, pid: Option<u32>) -> bool {
    if let Some(pid) = pid {
        if mux_core::server::is_mtyx_process(pid) {
            signal_session_pid(pid, false);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if !mux_core::server::is_process_alive(pid) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if mux_core::server::is_process_alive(pid) {
                signal_session_pid(pid, true);
                let deadline2 = std::time::Instant::now() + Duration::from_secs(1);
                while std::time::Instant::now() < deadline2 {
                    if !mux_core::server::is_process_alive(pid) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }
    let pid_p = mux_core::server::pid_path(socket_path);
    let _ = std::fs::remove_file(socket_path);
    let _ = std::fs::remove_file(&pid_p);
    pid.is_some()
}

/// Outcome of a `rename-session` RPC. Distinguishes a transport failure
/// (CLI exit 3) from a server-reported error (CLI exit 1) so the verb's
/// exit-code table (scout-plan Q5) can map them separately. Shared by the
/// CLI verb (`run_rename_session`) and the picker helper.
enum RenameOutcome {
    /// Server reported ok:true. Carries the new socket path and the
    /// (unchanged) daemon pid from the response.
    Ok { socket_path: PathBuf, pid: u64 },
    /// Server reported ok:false (rename refused/failed) or a malformed reply.
    ServerErr(String),
    /// Could not (re)establish the socket connection or the transport died.
    ConnectErr(String),
}

/// Connect to the daemon at `socket`, send `{"cmd":"rename-session",
/// "new_name":new_name}`, and read one response (skipping any pushed
/// events). Returns the parsed outcome. Used by both `run_rename_session`
/// (CLI verb) and `rename_session_at` (picker helper) so they share one
/// code path.
/// Outcome of a one-shot control-socket RPC (connect → write one request
/// line → read the first matching response, skipping pushed events).
/// Distinguishes a transport failure (`ConnectErr`) from a server-reported
/// error (`ServerErr`, also used for malformed replies) so callers like the
/// `rename-session` exit-code table can map them separately. Shared by
/// `rename_rpc`, the session-manager overlay's `list-workspaces` fetch, and
/// its `select-workspace` remote-focus one-shot (issue #63 L3).
pub(crate) enum OneShotOutcome {
    /// Server reported `ok:true`. Carries the full parsed response.
    Ok(Value),
    /// Server reported `ok:false`, sent a malformed reply, or the transport
    /// closed before a reply.
    ServerErr(String),
    /// Could not establish the connection or a write/read failed.
    ConnectErr(String),
}

/// Connect to `socket`, serialise `request` as one JSON line tagged with
/// `REQUEST_ID`, write it, and read the first non-event response. Bounded by
/// a 10s read timeout set on the fresh stream. No behaviour change versus
/// the inlined body `rename_rpc` previously had; the rename flow keeps its
/// own `RenameOutcome` so its exit-code table (server vs connect error) is
/// preserved, and now just maps from this generic outcome.
pub(crate) fn one_shot_rpc(socket: &std::path::Path, request: Value) -> OneShotOutcome {
    let mut stream = match transport::connect(socket) {
        Ok(stream) => stream,
        Err(err) => {
            return OneShotOutcome::ConnectErr(format!(
                "cannot connect to session socket {}: {err}",
                socket.display()
            ));
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut line = match serde_json::to_vec(&request) {
        Ok(line) => line,
        Err(err) => return OneShotOutcome::ServerErr(format!("failed to encode request: {err}")),
    };
    line.push(b'\n');
    if let Err(err) = stream.write_all(&line) {
        return OneShotOutcome::ConnectErr(format!("transport error: {err}"));
    }
    let mut reader = BufReader::new(stream);
    let mut buf = String::new();
    loop {
        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) => return OneShotOutcome::ServerErr("transport closed before response".into()),
            Ok(_) => {}
            Err(err) => return OneShotOutcome::ConnectErr(format!("transport error: {err}")),
        }
        let value: Value = match serde_json::from_str(&buf) {
            Ok(value) => value,
            Err(err) => return OneShotOutcome::ServerErr(format!("bad response: {err}")),
        };
        if value.get("event").is_some() {
            continue;
        }
        if value.get("ok").and_then(Value::as_bool) == Some(true) {
            return OneShotOutcome::Ok(value);
        }
        let err = value.get("error").and_then(Value::as_str).unwrap_or("request failed");
        return OneShotOutcome::ServerErr(err.to_string());
    }
}

/// Send `rename-session` to the daemon at `socket` and parse the reply into
/// the rename-specific outcome. Delegates the connect/write/read-loop to
/// `one_shot_rpc` so the rename CLI verb, the picker helper, and the
/// session-manager overlay share one transport path.
fn rename_rpc(socket: &std::path::Path, new_name: &str) -> RenameOutcome {
    let request = json!({ "cmd": "rename-session", "new_name": new_name, "id": REQUEST_ID });
    match one_shot_rpc(socket, request) {
        OneShotOutcome::Ok(value) => {
            let data = value.get("data").unwrap_or(&Value::Null);
            let socket_path = data.get("socket_path").and_then(Value::as_str).map(PathBuf::from);
            let pid = data.get("pid").and_then(Value::as_u64);
            match (socket_path, pid) {
                (Some(p), Some(pid)) => RenameOutcome::Ok { socket_path: p, pid },
                _ => RenameOutcome::ServerErr("rename response missing socket_path/pid".into()),
            }
        }
        OneShotOutcome::ServerErr(e) => RenameOutcome::ServerErr(e),
        OneShotOutcome::ConnectErr(e) => RenameOutcome::ConnectErr(e),
    }
}

/// Send `rename-session` to the daemon bound at `socket_path` and return
/// the new socket path on success. Shared by the picker's `r` flow so the
/// TUI keybinding and the CLI verb exercise one code path (`rename_rpc`).
pub(crate) fn rename_session_at(
    socket_path: &std::path::Path,
    new_name: &str,
) -> Result<PathBuf, String> {
    match rename_rpc(socket_path, new_name) {
        RenameOutcome::Ok { socket_path, .. } => Ok(socket_path),
        RenameOutcome::ServerErr(e) | RenameOutcome::ConnectErr(e) => Err(e),
    }
}

/// Send `select-workspace` (by index) as a one-shot RPC to the daemon at
/// `socket` so a *different* session lands on workspace `index`. Used by the
/// in-TUI session manager overlay (issue #63 L3) to focus a workspace in
/// another session before the running TUI switches to it. Reuses
/// `one_shot_rpc`, the same path the rename flow rides. Best-effort: an
/// unreachable socket yields `Err` (the caller renders an `[unreachable]`
/// column rather than crashing).
pub(crate) fn select_workspace_remote(
    socket: &std::path::Path,
    index: usize,
) -> Result<(), String> {
    let request = json!({ "cmd": "select-workspace", "index": index, "id": REQUEST_ID });
    match one_shot_rpc(socket, request) {
        OneShotOutcome::Ok(_) => Ok(()),
        OneShotOutcome::ServerErr(e) | OneShotOutcome::ConnectErr(e) => Err(e),
    }
}

/// `kill-session` targets are matched EXACTLY, case-sensitively (issue
/// #98 AC3): the socket/pid paths are built verbatim from the given
/// name, so `mtyx kill-session --session Main` fails cleanly when only
/// `main` exists — there is deliberately no case-insensitive fallback.
fn run_kill_session(global: &GlobalArgs, flags: &FlagMap) -> i32 {
    let target_session = flags.optional("session").or_else(|| global.session.clone());
    let Some(session_name) = target_session else {
        return cli_error(global.json, 2, "mtyx: --session is required");
    };

    let dir = get_runtime_dir(global);
    let sock_path = dir.join(format!("{session_name}.sock"));
    let pid_p = dir.join(format!("{session_name}.pid"));

    if !sock_path.exists() && !pid_p.exists() {
        return cli_error(global.json, 1, &format!("mtyx: session {session_name:?} not found"));
    }

    let pid = read_pid_file(&pid_p);
    kill_session_at(&sock_path, pid);

    if global.json {
        println!("{}", json!({ "ok": true }));
    }
    0
}

fn run_kill_stale(global: &GlobalArgs, flags: &FlagMap) -> i32 {
    // Issue #136 AC2: `--dry-run` is the read-only preview of the reap —
    // it reports the stale set and unlinks nothing.
    if flags.optional_bool("dry-run") == Some(true) {
        let stale = stale_sessions(global);
        if global.json {
            let rows: Vec<Value> = stale
                .iter()
                .map(|s| {
                    json!({
                        "session": s.session,
                        "socket": s.socket_path.display().to_string(),
                        "pid": s.pid,
                    })
                })
                .collect();
            println!("{}", json!({ "ok": true, "dry_run": true, "cleaned": 0, "stale": rows }));
        } else if stale.is_empty() {
            println!("no stale sessions");
        } else {
            for s in &stale {
                println!("{}\t{}", s.session, s.socket_path.display());
            }
        }
        return 0;
    }

    let cleaned = kill_stale(global);
    if global.json {
        println!("{}", json!({ "ok": true, "cleaned": cleaned }));
    }
    0
}

/// The stale (socket-not-connectable) sessions in the runtime roots
/// honoured by `global`, sorted by session name. Used by the
/// `kill-stale --dry-run` preview to report what a reap would remove; it is
/// a snapshot only — the reap itself ([`reap_stale_discovered`]) re-probes
/// liveness before each unlink (R5), so a session that starts between
/// preview and reap survives (issue #136, review finding F5).
pub(crate) fn stale_sessions(global: &GlobalArgs) -> Vec<DiscoveredSession> {
    let mut sessions = discover_sessions(global);
    sessions.sort_by(|a, b| a.session.cmp(&b.session));
    sessions.retain(|s| !s.live);
    sessions
}

/// Single source of truth for reaping stale `.sock`/`.pid` pairs (issues
/// #136, #137, #138). Re-verifies liveness via [`mux_core::server::is_session_socket_live`]
/// immediately before unlinking each `!live` row (R5 double-signal check):
/// if a daemon came up concurrently between discovery and reap, the row is
/// upgraded to `live = true` and left untouched. Otherwise its `.sock` and
/// `.pid` files are removed and the row is dropped from `sessions`.
pub(crate) fn reap_stale_discovered(
    sessions: &mut Vec<DiscoveredSession>,
    skip_socket: Option<&std::path::Path>,
) -> usize {
    let before = sessions.len();
    sessions.retain_mut(|s| reap_stale_row(s, skip_socket));
    before - sessions.len()
}

/// The single-row reap step shared by every caller of
/// [`reap_stale_discovered`] (and by the root-guarded enumerate path).
/// Returns whether the row survives: `true` keeps it (already live, the
/// session being started, or upgraded to live by the R5 re-probe), `false`
/// drops it after unlinking its `.sock`/`.pid` pair.
fn reap_stale_row(s: &mut DiscoveredSession, skip_socket: Option<&std::path::Path>) -> bool {
    if s.live {
        return true;
    }
    if skip_socket == Some(s.socket_path.as_path()) {
        return true;
    }
    if mux_core::server::is_session_socket_live(&s.socket_path) {
        s.live = true;
        return true;
    }
    let _ = std::fs::remove_file(&s.socket_path);
    let _ = std::fs::remove_file(mux_core::server::pid_path(&s.socket_path));
    false
}

/// Kill every stale (socket-not-connectable) session in the runtime dir
/// honoured by `global` and return how many were cleaned. Mirrors the
/// historical `run_kill_stale` semantics (remove `.sock` + `.pid` for each
/// `!live` row). Shared by the `kill-stale` CLI verb, the interactive
/// pre-attach picker (L1), and the in-TUI session manager (L3) so all three
/// exercise one code path.
pub(crate) fn kill_stale(global: &GlobalArgs) -> usize {
    let mut sessions = discover_sessions(global);
    sessions.sort_by(|a, b| a.session.cmp(&b.session));
    reap_stale_discovered(&mut sessions, None)
}

/// Issue #136 AC1: the daemon-startup reap. Enumerates the canonical and
/// legacy runtime roots (explicit roots — no [`GlobalArgs`], because the
/// headless `run_server` call site has none), skips the session being
/// started (`skip_socket`) and every row classified live, and — like
/// [`kill_stale`] — re-verifies liveness immediately before each unlink
/// (R5) so a concurrently-starting daemon is never reaped. Returns how
/// many `.sock`/`.pid` pairs were removed.
pub(crate) fn sweep_stale_sessions(skip_socket: &std::path::Path) -> usize {
    let mut sessions = discover_sessions_in_roots(&[
        mux_core::platform::runtime_dir(),
        mux_core::platform::legacy_runtime_dir(),
    ]);
    sessions.sort_by(|a, b| a.session.cmp(&b.session));
    reap_stale_discovered(&mut sessions, Some(skip_socket))
}

/// `mtyx rename-session --old <name> --new <name>` (issue #63). Resolves
/// the old session's socket the same way `kill-session` does (parent of
/// `--socket`, else `runtime_dir()`), pre-checks the target, then connects
/// and issues `rename-session`. Exit-code table (scout-plan Q5):
///   0 success · 1 old not found / server ok:false · 2 bad/missing flags,
///     invalid name, or target already live · 3 connect/transport failure.
fn run_rename_session(global: &GlobalArgs, flags: &FlagMap) -> i32 {
    // Parse --old/--new (UsageError -> exit 2).
    let old = match flags.required("old") {
        Ok(v) => v,
        Err(err) => {
            eprintln!("mtyx: {}", err.0);
            return 2;
        }
    };
    let new = match flags.required("new") {
        Ok(v) => v,
        Err(err) => {
            eprintln!("mtyx: {}", err.0);
            return 2;
        }
    };
    // CLI-side name validation (defence in depth; exit 2 before connecting).
    // The server re-validates as the security authority. Validate both the
    // source (`--old`) and destination (`--new`) so a bad `--old` yields a
    // clean "session name …" error instead of a cryptic "session not found".
    for name in [&old, &new] {
        if let Err(err) = mux_core::server::validate_session_name(name) {
            eprintln!("mtyx: {err}");
            return 2;
        }
    }

    let dir = get_runtime_dir(global);
    let old_sock = dir.join(format!("{old}.sock"));
    let old_pid = dir.join(format!("{old}.pid"));
    let new_sock = dir.join(format!("{new}.sock"));

    // Old session must be present (mirrors kill-session's not-found exit 1).
    if !old_sock.exists() && !old_pid.exists() {
        eprintln!("mtyx: session {old:?} not found");
        return 1;
    }
    // Criterion 5: refuse a LIVE target BEFORE connecting (exit 2). The
    // server re-checks inside the handler to cover direct API use and the
    // connect-vs-precheck race.
    if mux_core::server::is_session_socket_live(&new_sock) {
        eprintln!("mtyx: session {new:?} already exists");
        return 2;
    }

    match rename_rpc(&old_sock, &new) {
        RenameOutcome::Ok { socket_path, pid } => {
            if global.json {
                println!(
                    "{}",
                    json!({
                        "session": new,
                        "socket_path": socket_path.display().to_string(),
                        "pid": pid,
                    })
                );
            }
            // Plain mode is quiet, consistent with kill-session/rename-workspace.
            0
        }
        RenameOutcome::ServerErr(err) => {
            eprintln!("mtyx: {err}");
            1
        }
        RenameOutcome::ConnectErr(err) => {
            eprintln!("{err}");
            3
        }
    }
}

// -- issue #76: layout export/apply runners ------------------------------

/// `mtyx layout-export --workspace <name-or-id> --output <path>.json`.
/// The server produces the document; the CLIENT writes the file (tmp +
/// rename, refusing symlinked targets) so no daemon ever touches the
/// invoker's filesystem. Exit codes: 0 ok · 1 server/file error · 2 bad
/// flags · 3 transport.
fn run_layout_export(global: &GlobalArgs, flags: &FlagMap) -> i32 {
    let (workspace, output) = match (flags.required("workspace"), flags.required("output")) {
        (Ok(w), Ok(o)) => (w, o),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("mtyx: {}", e.0);
            return 2;
        }
    };
    let output = PathBuf::from(output);
    if let Err(e) = refuse_symlink(&output) {
        eprintln!("mtyx: {e}");
        return 1;
    }
    let request = json!({ "cmd": "layout-export", "workspace": workspace, "id": REQUEST_ID });
    match one_shot_rpc(&resolve_socket(global), request) {
        OneShotOutcome::Ok(value) => {
            let doc = value.get("data").cloned().unwrap_or(Value::Null);
            let pretty = match serde_json::to_string_pretty(&doc) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("mtyx: encoding layout document: {e}");
                    return 1;
                }
            };
            if let Err(e) = write_json_atomic(&output, &pretty) {
                eprintln!("mtyx: writing {}: {e}", output.display());
                return 1;
            }
            if global.json {
                println!("{}", json!({ "output": output.display().to_string() }));
            } else {
                println!("{}", output.display());
            }
            0
        }
        OneShotOutcome::ServerErr(e) => {
            eprintln!("mtyx: {e}");
            1
        }
        OneShotOutcome::ConnectErr(e) => {
            eprintln!("{e}");
            3
        }
    }
}

/// `mtyx layout-apply --input <path>.json --workspace <name>` (issue #76
/// AC2): replay a saved layout, creating the workspace if missing. The
/// file is parsed structurally here (parse errors propagate, exit 2);
/// the schema gate lives server-side so a version mismatch surfaces as
/// the daemon's loud error (exit 1).
fn run_layout_apply(global: &GlobalArgs, flags: &FlagMap) -> i32 {
    let (input, workspace) = match (flags.required("input"), flags.required("workspace")) {
        (Ok(i), Ok(w)) => (i, w),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("mtyx: {}", e.0);
            return 2;
        }
    };
    let contents = match std::fs::read_to_string(&input) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mtyx: reading layout {input:?}: {e}");
            return 2;
        }
    };
    let document: mux_core::LayoutDocument = match serde_json::from_str(&contents) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("mtyx: parsing layout {input:?}: {e}");
            return 2;
        }
    };
    let request = json!({ "cmd": "layout-apply", "workspace": workspace, "document": document, "id": REQUEST_ID });
    match one_shot_rpc(&resolve_socket(global), request) {
        OneShotOutcome::Ok(value) => {
            if global.json {
                if let Some(data) = value.get("data") {
                    println!("{data}");
                }
            }
            0
        }
        OneShotOutcome::ServerErr(e) => {
            eprintln!("mtyx: {e}");
            1
        }
        OneShotOutcome::ConnectErr(e) => {
            eprintln!("{e}");
            3
        }
    }
}

/// `mtyx layout-export-all --output-dir <dir>` (issue #76 AC3): fetch one
/// document per workspace and fan them out as `<dir>/<sanitized>.json`.
fn run_layout_export_all(global: &GlobalArgs, flags: &FlagMap) -> i32 {
    let dir = match flags.required("output-dir") {
        Ok(d) => d,
        Err(e) => {
            eprintln!("mtyx: {}", e.0);
            return 2;
        }
    };
    let dir = PathBuf::from(dir);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("mtyx: creating {}: {e}", dir.display());
        return 2;
    }
    let request = json!({ "cmd": "layout-export-all", "id": REQUEST_ID });
    match one_shot_rpc(&resolve_socket(global), request) {
        OneShotOutcome::Ok(value) => {
            let files = value
                .get("data")
                .and_then(|d| d.get("files"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if files.is_empty() {
                eprintln!("mtyx: no workspaces to export");
                return 1;
            }
            let mut written = Vec::new();
            for file in &files {
                let Some(name) = file.get("filename").and_then(Value::as_str) else {
                    eprintln!("mtyx: export-all response entry missing filename");
                    return 1;
                };
                // The server sanitizes, but never trust a path component
                // off the wire: refuse anything that could escape --output-dir.
                if name.is_empty()
                    || name == "."
                    || name == ".."
                    || name.contains('/')
                    || name.contains('\\')
                {
                    eprintln!("mtyx: refusing unsafe export filename {name:?}");
                    return 1;
                }
                let path = dir.join(name);
                if let Err(e) = refuse_symlink(&path) {
                    eprintln!("mtyx: {e}");
                    return 1;
                }
                let pretty = match serde_json::to_string_pretty(
                    file.get("document").unwrap_or(&Value::Null),
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("mtyx: encoding layout document: {e}");
                        return 1;
                    }
                };
                if let Err(e) = write_json_atomic(&path, &pretty) {
                    eprintln!("mtyx: writing {}: {e}", path.display());
                    return 1;
                }
                written.push(path.display().to_string());
            }
            if global.json {
                println!("{}", json!({ "files": written }));
            } else {
                for path in &written {
                    println!("{path}");
                }
            }
            0
        }
        OneShotOutcome::ServerErr(e) => {
            eprintln!("mtyx: {e}");
            1
        }
        OneShotOutcome::ConnectErr(e) => {
            eprintln!("{e}");
            3
        }
    }
}

/// D1 `mtyx agent start <name> [flags] -- <argv>`: spawn the agent
/// pane (`new-tab --exec`) and register the name (`agent-register`) in
/// one CLI flow. The registration runs in the SAME flow, immediately
/// after new-tab returns, at HOOK authority — registering via a plain
/// socket-source `report-agent` after the spawn would lose the race
/// against a fast-starting agent whose first hook report lands first
/// (the authority ladder is Detected < Socket < Hook: a hook report
/// current at register time rejects the socket report, so the name is
/// never stored). Exit codes mirror the other runners: 0 ok · 1 server
/// error · 2 bad flags · 3 transport. On a registration failure the
/// just-spawned pane is closed again (best-effort) so a retry with a
/// different name does not leak panes.
fn run_agent_start(global: &GlobalArgs, flags: &FlagMap) -> i32 {
    let name = match flags.required("name") {
        Ok(name) => name,
        Err(err) => return cli_error(global.json, 2, &format!("mtyx: {}", err.0)),
    };
    if flags.exec.as_ref().map(|argv| argv.is_empty()).unwrap_or(true) {
        return cli_error(global.json, 2, "mtyx: agent-start requires --exec -- <agent-cli...>");
    }
    // Same builder as the flat `new-tab` verb, so flag semantics
    // (cwd/env/pane/cols/rows/exec) cannot drift between the two.
    let request = match build_new_tab(flags) {
        Ok(mut value) => {
            value["cmd"] = json!("new-tab");
            value["id"] = json!(REQUEST_ID);
            value
        }
        Err(err) => return cli_error(global.json, 2, &format!("mtyx: {}", err.0)),
    };
    let socket = resolve_socket(global);
    let surface = match one_shot_rpc(&socket, request) {
        OneShotOutcome::Ok(value) => {
            match value.get("data").and_then(|data| data.get("surface")).and_then(Value::as_u64) {
                Some(id) => id,
                None => {
                    return cli_error(global.json, 1, "mtyx: new-tab reply missing surface id");
                }
            }
        }
        OneShotOutcome::ServerErr(e) => return cli_error(global.json, 1, &format!("mtyx: {e}")),
        OneShotOutcome::ConnectErr(e) => return cli_error(global.json, 3, &e),
    };
    let register =
        json!({ "cmd": "agent-register", "surface": surface, "agent": name, "id": REQUEST_ID });
    match one_shot_rpc(&socket, register) {
        OneShotOutcome::Ok(_) => {
            if global.json {
                println!("{}", json!({ "surface": surface, "agent": name }));
            } else {
                println!("{surface}");
            }
            0
        }
        OneShotOutcome::ServerErr(e) => {
            // The pane exists but the name did not take (duplicate /
            // invalid): roll it back best-effort so the retry is clean.
            let _ = one_shot_rpc(
                &socket,
                json!({ "cmd": "close-surface", "surface": surface, "id": REQUEST_ID }),
            );
            cli_error(global.json, 1, &format!("mtyx: {e}"))
        }
        OneShotOutcome::ConnectErr(e) => cli_error(global.json, 3, &e),
    }
}

/// D1 `mtyx agent list [--json]`: the agent registry (`list-agents`:
/// name/state/source/session/message/...) joined with the workspace
/// tree (`list-workspaces` pane_json: kind/cwd), because list-agents
/// carries no cwd/kind and pane_json carries no assigned report name.
/// The join is by surface id, client-side; `--json` prints the merged
/// rows, human output is `<surface> <agent> <state> <kind> <cwd>`.
fn run_agent_list(global: &GlobalArgs) -> i32 {
    let socket = resolve_socket(global);
    let agents = match one_shot_rpc(&socket, json!({ "cmd": "list-agents", "id": REQUEST_ID })) {
        OneShotOutcome::Ok(value) => value
            .get("data")
            .and_then(|data| data.get("agents"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        OneShotOutcome::ServerErr(e) => return cli_error(global.json, 1, &format!("mtyx: {e}")),
        OneShotOutcome::ConnectErr(e) => return cli_error(global.json, 3, &e),
    };
    let tree = match one_shot_rpc(&socket, json!({ "cmd": "list-workspaces", "id": REQUEST_ID })) {
        OneShotOutcome::Ok(value) => value.get("data").cloned().unwrap_or(Value::Null),
        OneShotOutcome::ServerErr(e) => {
            return cli_error(global.json, 1, &format!("mtyx: {e}"));
        }
        OneShotOutcome::ConnectErr(e) => return cli_error(global.json, 3, &e),
    };
    // surface id → (kind, cwd) from every pane's tabs.
    let mut kind_by_surface = BTreeMap::new();
    let mut cwd_by_surface = BTreeMap::new();
    if let Some(workspaces) = tree.get("workspaces").and_then(Value::as_array) {
        for workspace in workspaces {
            let Some(screens) = workspace.get("screens").and_then(Value::as_array) else {
                continue;
            };
            for screen in screens {
                let Some(panes) = screen.get("panes").and_then(Value::as_array) else {
                    continue;
                };
                for pane in panes {
                    let Some(tabs) = pane.get("tabs").and_then(Value::as_array) else {
                        continue;
                    };
                    for tab in tabs {
                        if let Some(id) = tab.get("surface").and_then(Value::as_u64) {
                            kind_by_surface.insert(
                                id,
                                tab.get("kind").and_then(Value::as_str).unwrap_or("?").to_string(),
                            );
                            cwd_by_surface.insert(
                                id,
                                tab.get("cwd").and_then(Value::as_str).map(str::to_string),
                            );
                        }
                    }
                }
            }
        }
    }
    let mut rows: Vec<Value> = agents
        .iter()
        .map(|agent| {
            let mut row = agent.clone();
            let id = agent.get("surface").and_then(Value::as_u64).unwrap_or(0);
            row["kind"] = json!(kind_by_surface.get(&id).map(String::as_str).unwrap_or("?"));
            row["cwd"] = match cwd_by_surface.get(&id) {
                Some(Some(cwd)) => json!(cwd),
                _ => Value::Null,
            };
            row
        })
        .collect();
    rows.sort_by_key(|row| row.get("surface").and_then(Value::as_u64).unwrap_or(0));
    if global.json {
        println!("{}", json!({ "agents": rows }));
    } else {
        for row in &rows {
            println!(
                "{} {} {} {} {}",
                row.get("surface").and_then(Value::as_u64).unwrap_or(0),
                row.get("agent").and_then(Value::as_str).unwrap_or("-"),
                row.get("state").and_then(Value::as_str).unwrap_or("unknown"),
                row.get("kind").and_then(Value::as_str).unwrap_or("?"),
                row.get("cwd").and_then(Value::as_str).unwrap_or("-"),
            );
        }
    }
    0
}

/// `mtyx screenshot --surface <id> [--output] <file>` (issue #84):
/// capture a surface's visible text to a file. The request is the plain
/// `read-screen` command — the file's bytes are exactly what `mtyx
/// read-screen --surface <id>` prints to stdout — and the CLIENT writes
/// the file (tmp + rename, refusing symlinked targets) like
/// layout-export, so no daemon ever touches the invoker's filesystem.
/// Exit codes: 0 ok · 1 server/file error · 2 bad flags · 3 transport.
fn run_screenshot(global: &GlobalArgs, flags: &FlagMap) -> i32 {
    let surface = match flags.required_u64("surface") {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mtyx: {}", e.0);
            return 2;
        }
    };
    let output = match flags.required("output") {
        Ok(o) => PathBuf::from(o),
        Err(e) => {
            eprintln!("mtyx: {}", e.0);
            return 2;
        }
    };
    if let Err(e) = refuse_symlink(&output) {
        eprintln!("mtyx: {e}");
        return 1;
    }
    let request = json!({ "cmd": "read-screen", "surface": surface, "id": REQUEST_ID });
    match one_shot_rpc(&resolve_socket(global), request) {
        OneShotOutcome::Ok(value) => {
            // print_read_screen writes data["text"] verbatim; the file
            // must hold those same bytes — no trailing newline added.
            let text =
                value.get("data").and_then(|d| d.get("text")).and_then(Value::as_str).unwrap_or("");
            if let Err(e) = write_text_atomic(&output, text) {
                eprintln!("mtyx: writing {}: {e}", output.display());
                return 1;
            }
            if global.json {
                println!("{}", json!({ "output": output.display().to_string() }));
            } else {
                println!("{}", output.display());
            }
            0
        }
        OneShotOutcome::ServerErr(e) => {
            eprintln!("mtyx: {e}");
            1
        }
        OneShotOutcome::ConnectErr(e) => {
            eprintln!("{e}");
            3
        }
    }
}

/// Atomic pretty-JSON write (write-to-temp then rename — the
/// `persist::SessionSnapshot::save` pattern) so a crash or a concurrent
/// reader never observes a truncated file.
fn write_json_atomic(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    write_atomic(path, "json.tmp", contents)
}

/// Issue #84: screenshot's plain-text write, same tmp+rename discipline.
fn write_text_atomic(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    write_atomic(path, "txt.tmp", contents)
}

/// Shared core of the atomic file writers: stage the contents in a
/// sibling tmp file, then rename into place.
fn write_atomic(path: &std::path::Path, tmp_ext: &str, contents: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(tmp_ext);
    // A leftover tmp from a crashed run could itself be a symlink; the
    // rename must never write through one.
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path)
}

/// `fs::write` on a symlink path overwrites the TARGET, not the link —
/// refuse symlinked output paths outright (AGENTS.md review checklist).
fn refuse_symlink(path: &std::path::Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("refusing to write through symlink {}", path.display()))
        }
        Ok(_) => Ok(()),
        Err(_) => Ok(()), // nothing there yet — fine
    }
}

fn selector_request(flags: &FlagMap) -> Result<Value, UsageError> {
    match (flags.optional("index"), flags.optional("delta")) {
        (Some(_), Some(_)) => Err(UsageError("use only one of --index or --delta".to_string())),
        (Some(index), None) => Ok(json!({ "index": parse_usize("index", &index)? })),
        (None, Some(delta)) => Ok(json!({ "delta": parse_isize("delta", &delta)? })),
        (None, None) => Err(UsageError("one of --index or --delta is required".to_string())),
    }
}

impl FlagMap {
    fn reject_remaining(&self) -> Result<(), UsageError> {
        if let Some(name) = self.values.keys().next() {
            return Err(UsageError(format!("unexpected --{name}")));
        }
        Ok(())
    }

    fn optional(&self, name: &str) -> Option<String> {
        self.values.get(name).cloned()
    }

    /// Boolean-flag reader. The flag may be passed as `--flag` (true),
    /// `--flag=1` (true), `--flag=0` (false), `--flag=true`, `--flag=false`.
    /// Returns None if the flag wasn't passed at all.
    fn optional_bool(&self, name: &str) -> Option<bool> {
        self.values.get(name).map(|v| {
            // Treat any non-"0"/"false"/"no" value as true; explicit
            // "0" / "false" / "no" as false. Matches the common CLI convention.
            !matches!(v.as_str(), "0" | "false" | "no" | "False" | "No" | "FALSE" | "NO")
        })
    }

    fn required(&self, name: &str) -> Result<String, UsageError> {
        self.optional(name).ok_or_else(|| UsageError(format!("--{name} is required")))
    }

    fn required_u64(&self, name: &str) -> Result<u64, UsageError> {
        parse_u64(name, &self.required(name)?)
    }

    fn required_u16(&self, name: &str) -> Result<u16, UsageError> {
        parse_u16(name, &self.required(name)?)
    }

    fn required_usize(&self, name: &str) -> Result<usize, UsageError> {
        parse_usize(name, &self.required(name)?)
    }

    fn required_isize(&self, name: &str) -> Result<isize, UsageError> {
        parse_isize(name, &self.required(name)?)
    }

    fn required_f32(&self, name: &str) -> Result<f32, UsageError> {
        self.required(name)?
            .parse::<f32>()
            .map_err(|_| UsageError(format!("--{name} must be a number")))
    }

    fn required_dir(&self) -> Result<String, UsageError> {
        let dir = self.required("dir")?;
        if dir == "right" || dir == "down" {
            Ok(dir)
        } else {
            Err(UsageError("--dir must be right or down".to_string()))
        }
    }

    fn insert_optional_string(&self, value: &mut Value, name: &str) {
        if let Some(text) = self.optional(name) {
            value[name] = json!(text);
        }
    }

    fn insert_optional_u64(&self, value: &mut Value, name: &str) -> Result<(), UsageError> {
        if let Some(raw) = self.optional(name) {
            value[name] = json!(parse_u64(name, &raw)?);
        }
        Ok(())
    }

    fn insert_optional_size(&self, value: &mut Value) -> Result<(), UsageError> {
        match (self.optional("cols"), self.optional("rows")) {
            (Some(cols), Some(rows)) => {
                value["cols"] = json!(parse_u16("cols", &cols)?);
                value["rows"] = json!(parse_u16("rows", &rows)?);
                Ok(())
            }
            (None, None) => Ok(()),
            _ => Err(UsageError("--cols and --rows must be supplied together".to_string())),
        }
    }
}

fn parse_u64(name: &str, value: &str) -> Result<u64, UsageError> {
    value.parse::<u64>().map_err(|_| UsageError(format!("--{name} must be a uint64")))
}

fn parse_u16(name: &str, value: &str) -> Result<u16, UsageError> {
    value.parse::<u16>().map_err(|_| UsageError(format!("--{name} must be a uint16")))
}

fn parse_usize(name: &str, value: &str) -> Result<usize, UsageError> {
    value.parse::<usize>().map_err(|_| UsageError(format!("--{name} must be a usize")))
}

fn parse_isize(name: &str, value: &str) -> Result<isize, UsageError> {
    value.parse::<isize>().map_err(|_| UsageError(format!("--{name} must be an isize")))
}

fn print_empty(_: &Value, _: &mut dyn Write) -> io::Result<()> {
    Ok(())
}

/// Issue #100: `close-workspace` output. A default close lists the
/// worktree-child workspaces that SURVIVED (flagging any with a running
/// agent) so orphans are never silent; a `--group` close (closed.len()
/// > 1) also lists every workspace that went with the parent.
fn print_close_workspace(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    let survivors = data["survivors"].as_array().cloned().unwrap_or_default();
    for child in &survivors {
        let id = child["workspace"].as_u64().unwrap_or(0);
        let name = child["name"].as_str().unwrap_or("?");
        let path = child["worktree_path"].as_str().unwrap_or("?");
        let agent =
            if child["running_agent"].as_bool() == Some(true) { " [agent running]" } else { "" };
        match child["worktree_branch"].as_str() {
            Some(branch) => writeln!(
                out,
                "worktree child still open: workspace {id} ({name}) in {path} (branch {branch}){agent}"
            )?,
            None => writeln!(
                out,
                "worktree child still open: workspace {id} ({name}) in {path}{agent}"
            )?,
        }
    }
    let closed = data["closed"].as_array().cloned().unwrap_or_default();
    if closed.len() > 1 {
        for ws in &closed {
            let id = ws["id"].as_u64().unwrap_or(0);
            let name = ws["name"].as_str().unwrap_or("?");
            writeln!(out, "closed workspace {id} ({name})")?;
        }
    }
    Ok(())
}

fn print_agents(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    let Some(agents) = data.get("agents").and_then(Value::as_array) else {
        return Ok(());
    };
    // Issue #75 AC2: the line ends with the agent name and last message
    // (`-` when absent), so the message (which may contain spaces) is
    // always the final, unambiguous column.
    for agent in agents {
        writeln!(
            out,
            "{} {} {} {} {} {}",
            agent.get("surface").and_then(Value::as_u64).unwrap_or(0),
            agent.get("state").and_then(Value::as_str).unwrap_or("unknown"),
            agent.get("source").and_then(Value::as_str).unwrap_or("?"),
            agent.get("session").and_then(Value::as_str).unwrap_or("-"),
            agent.get("agent").and_then(Value::as_str).unwrap_or("-"),
            agent.get("message").and_then(Value::as_str).unwrap_or("-"),
        )?;
    }
    Ok(())
}

/// Issue #78 AC1 human output: `<surface> <agent> <confidence> <evidence>`.
fn print_detect_agent(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    writeln!(
        out,
        "{} {} {} {}",
        data.get("surface").and_then(Value::as_u64).unwrap_or(0),
        data.get("agent").and_then(Value::as_str).unwrap_or("unknown"),
        data.get("confidence").and_then(Value::as_str).unwrap_or("none"),
        data.get("evidence").and_then(Value::as_str).unwrap_or(""),
    )
}

/// Issue #92 human output: one `acked <surface> -> <id>` row and a
/// trailing unread count, or a single line when nothing was acked.
fn print_notify_ack(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    let acked = data.get("acked").and_then(Value::as_array).cloned().unwrap_or_default();
    for entry in &acked {
        writeln!(
            out,
            "acked {} -> {}",
            entry.get("surface").and_then(Value::as_u64).unwrap_or(0),
            entry.get("notification_id").and_then(Value::as_u64).unwrap_or(0),
        )?;
    }
    if acked.is_empty() {
        writeln!(out, "nothing to ack")?;
    }
    writeln!(out, "unread: {}", data.get("unread").and_then(Value::as_u64).unwrap_or(0))
}

/// Issue #78 AC2 human output: `<surface> <agent>` rows, id-ordered.
///
/// Issue #140 AC3: when the reply also carries the `detections` map, each
/// row gains `<state> <source>` (`13 pi idle heuristic`). The map is
/// additive on the wire, so a daemon that predates it keeps printing the
/// original two columns.
fn print_detect_agents(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    let Some(agents) = data.get("agents").and_then(Value::as_object) else {
        return Ok(());
    };
    let detections = data.get("detections").and_then(Value::as_object);
    let mut rows: Vec<(u64, &str)> = agents
        .iter()
        .filter_map(|(id, agent)| Some((id.parse::<u64>().ok()?, agent.as_str()?)))
        .collect();
    rows.sort_unstable();
    for (id, agent) in rows {
        match detections.and_then(|map| map.get(&id.to_string())) {
            Some(detection) => writeln!(
                out,
                "{id} {agent} {} {}",
                detection.get("state").and_then(Value::as_str).unwrap_or("unknown"),
                detection.get("source").and_then(Value::as_str).unwrap_or("none"),
            )?,
            None => writeln!(out, "{id} {agent}")?,
        }
    }
    Ok(())
}

/// Issue #78 AC4 human output: `<name> <kind> <confidence> <pattern>`.
fn print_agent_patterns(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    let Some(patterns) = data.get("patterns").and_then(Value::as_array) else {
        return Ok(());
    };
    for pattern in patterns {
        writeln!(
            out,
            "{} {} {} {}",
            pattern.get("name").and_then(Value::as_str).unwrap_or("?"),
            pattern.get("kind").and_then(Value::as_str).unwrap_or("?"),
            pattern.get("confidence").and_then(Value::as_str).unwrap_or("?"),
            pattern.get("pattern").and_then(Value::as_str).unwrap_or(""),
        )?;
    }

    Ok(())
}

/// Human stdout for `pane-worktree-create` (issue #77): just the
/// worktree path — the thing a caller pipes into something else.
/// `--json` prints the full `{pane,branch,path}` object.
fn print_worktree_created(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    writeln!(out, "{}", data.get("path").and_then(Value::as_str).unwrap_or(""))
}

/// Human stdout for `pane-worktree-list` (issue #77): one line per
/// worktree, `branch path label`, in creation order.
fn print_worktrees(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    let Some(worktrees) = data.get("worktrees").and_then(Value::as_array) else {
        return Ok(());
    };
    for worktree in worktrees {
        writeln!(
            out,
            "{} {} {}",
            worktree.get("branch").and_then(Value::as_str).unwrap_or("unknown"),
            worktree.get("path").and_then(Value::as_str).unwrap_or("-"),
            worktree.get("label").and_then(Value::as_str).unwrap_or("-"),
        )?;
    }
    Ok(())
}

/// Human stdout for `mtyx get-resolved-config`: pretty-print the
/// server's resolved chrome as JSON (matches the shape that
/// `Config::resolved_chrome_value` produces and `mtyx attach
/// --print-resolved-config` prints for the merged view). `--json`
/// mode prints the same object compact via `print_response`.
fn print_get_resolved_config(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    let pretty = serde_json::to_string_pretty(data).unwrap_or_else(|_| "{}".to_string());
    writeln!(out, "{pretty}")
}

fn print_identify(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    writeln!(
        out,
        "mtyx session={} protocol={} pid={}",
        data.get("session").and_then(Value::as_str).unwrap_or(""),
        data.get("protocol").and_then(Value::as_u64).unwrap_or(0),
        data.get("pid").and_then(Value::as_u64).unwrap_or(0)
    )
}

fn print_ping(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    writeln!(
        out,
        "mtyx version={} protocol={}",
        data.get("version").and_then(Value::as_str).unwrap_or(""),
        data.get("protocol").and_then(Value::as_u64).unwrap_or(0)
    )
}

fn print_read_screen(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    write!(out, "{}", data.get("text").and_then(Value::as_str).unwrap_or(""))
}

/// Issue #85 human output: one line naming readiness, the child (if any)
/// and how long it took. `--json` bypasses this and prints the payload.
fn print_wait_ready(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    let ready = data.get("ready").and_then(Value::as_bool).unwrap_or(false);
    let surface = data.get("surface").and_then(Value::as_u64).unwrap_or(0);
    let prompt_seen = data.get("prompt_seen").and_then(Value::as_bool).unwrap_or(false);
    let elapsed = data.get("elapsed_ms").and_then(Value::as_u64).unwrap_or(0);
    let child = match data.get("child") {
        Some(Value::Object(child)) => format!(
            " pid={} comm={}",
            child.get("pid").and_then(Value::as_u64).unwrap_or(0),
            child.get("comm").and_then(Value::as_str).unwrap_or("?")
        ),
        _ => String::new(),
    };
    writeln!(
        out,
        "ready={ready} surface={surface} prompt_seen={prompt_seen}{child} elapsed_ms={elapsed}"
    )
}

fn print_vt_state(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    writeln!(
        out,
        "cols={} rows={} data={}",
        data.get("cols").and_then(Value::as_u64).unwrap_or(0),
        data.get("rows").and_then(Value::as_u64).unwrap_or(0),
        data.get("data").and_then(Value::as_str).unwrap_or("")
    )
}

fn print_surface(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    writeln!(out, "{}", data.get("surface").and_then(Value::as_u64).unwrap_or(0))
}

fn print_zoom_pane(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    match data.get("zoomed") {
        Some(val) if !val.is_null() => {
            writeln!(out, "zoomed pane {}", val.as_u64().unwrap_or(0))
        }
        _ => writeln!(out, "unzoomed"),
    }
}

fn print_tree(data: &Value, out: &mut dyn Write) -> io::Result<()> {
    let Some(workspaces) = data.get("workspaces").and_then(Value::as_array) else {
        return Ok(());
    };
    for workspace in workspaces {
        let workspace_id = id_field(workspace, "id");
        writeln!(
            out,
            "workspace id={} name={} color={} active={}",
            workspace_id,
            atom(workspace.get("name")),
            atom(workspace.get("color")),
            bool_field(workspace, "active")
        )?;
        let Some(screens) = workspace.get("screens").and_then(Value::as_array) else {
            continue;
        };
        for screen in screens {
            let screen_id = id_field(screen, "id");
            writeln!(
                out,
                "screen id={} workspace={} name={} active={} active_pane={}",
                screen_id,
                workspace_id,
                atom(screen.get("name")),
                bool_field(screen, "active"),
                id_field(screen, "active_pane")
            )?;
            let Some(panes) = screen.get("panes").and_then(Value::as_array) else {
                continue;
            };
            for pane in panes {
                let pane_id = id_field(pane, "id");
                if bool_field(pane, "dead") {
                    writeln!(out, "pane id={} screen={} dead=true", pane_id, screen_id)?;
                    continue;
                }
                writeln!(
                    out,
                    "pane id={} screen={} name={} active_tab={}",
                    pane_id,
                    screen_id,
                    atom(pane.get("name")),
                    id_field(pane, "active_tab")
                )?;
                let Some(tabs) = pane.get("tabs").and_then(Value::as_array) else {
                    continue;
                };
                for tab in tabs {
                    let size = tab.get("size");
                    let (cols, rows) = match size {
                        Some(size) if size.is_object() => {
                            (id_field(size, "cols"), id_field(size, "rows"))
                        }
                        _ => (0, 0),
                    };
                    writeln!(
                        out,
                        "tab surface={} pane={} kind={} browser_source={} name={} title={} dead={} cols={} rows={}",
                        id_field(tab, "surface"),
                        pane_id,
                        tab.get("kind").and_then(Value::as_str).unwrap_or(""),
                        atom(tab.get("browser_source")),
                        atom(tab.get("name")),
                        atom(tab.get("title")),
                        bool_field(tab, "dead"),
                        cols,
                        rows
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn id_field(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn bool_field(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn atom(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => serde_json::to_string(text).unwrap_or_default(),
        Some(Value::Null) | None => "null".to_string(),
        Some(value) => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    //! Tests for `cli` internals that a bin-only crate cannot expose to its
    //! integration-test file (`tests/cli.rs` links only against `mux-core`
    //! + the `mtyx` binary, not `mux-tui`'s private modules). These unit
    //! tests can call `pub(crate)` helpers directly and drive an in-process
    //! `mux-core` server — no subprocess spawn needed.
    use super::*;
    use mux_core::{server, Mux, SurfaceOptions};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// AC7/picker (scout-plan T11): the non-TUI helper the picker's `r` flow
    /// uses (`rename_session_at`) renames a live session over a direct socket
    /// connection. Driven against an in-process `mux-core` server so no
    // `CARGO_BIN_EXE_mtyx` (unavailable to in-source unit tests of a bin
    // crate) is needed. The accept thread outlives the assertion but dies
    // with the test process; the temp socket is unique per run.
    // --- prompt-file frontmatter (issue #77 AC4) ---

    #[test]
    fn prompt_frontmatter_parses_branch_and_label() {
        let text = "---\nbranch: feat-auth\nlabel: auth pane\n---\nFix the login flow.\n";
        let (branch, label) = parse_prompt_frontmatter(text).unwrap();
        assert_eq!(branch.as_deref(), Some("feat-auth"));
        assert_eq!(label.as_deref(), Some("auth pane"));

        // Only one key, blank lines tolerated, CRLF line endings.
        let text = "---\r\nbranch: x\r\n\r\n---\r\nbody";
        let (branch, label) = parse_prompt_frontmatter(text).unwrap();
        assert_eq!(branch.as_deref(), Some("x"));
        assert_eq!(label, None);
    }

    #[test]
    fn prompt_frontmatter_absent_when_file_has_no_block() {
        let (branch, label) = parse_prompt_frontmatter("just a prompt body\n").unwrap();
        assert_eq!(branch, None);
        assert_eq!(label, None);
    }

    #[test]
    fn prompt_frontmatter_rejects_malformed_blocks() {
        // Unterminated block.
        assert!(parse_prompt_frontmatter("---\nbranch: x\nbody").is_err());
        // Unknown key.
        assert!(parse_prompt_frontmatter("---\ncommit: abc\n---\nb").is_err());
        // Duplicate key.
        assert!(parse_prompt_frontmatter("---\nbranch: a\nbranch: b\n---\nb").is_err());
        // Empty value.
        assert!(parse_prompt_frontmatter("---\nbranch:\n---\nb").is_err());
        // Not a key: value line.
        assert!(parse_prompt_frontmatter("---\nfeat-auth\n---\nb").is_err());
    }

    #[test]
    fn rename_session_at_renames_via_socket() {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("mtyx-t11-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old_sock = dir.join("old.sock");

        // In-process daemon on old.sock (session "old").
        let mux = Mux::new("old", SurfaceOptions::default());
        server::serve(mux, Some(old_sock.clone())).expect("serve should bind old.sock");

        let new_sock =
            rename_session_at(&old_sock, "bar").expect("rename_session_at should succeed");
        assert!(new_sock.exists(), "returned new socket path should exist");
        assert_eq!(
            new_sock.file_name().and_then(|n| n.to_str()),
            Some("bar.sock"),
            "helper should return the new socket path"
        );
        assert!(server::is_session_socket_live(&new_sock));
        assert!(!old_sock.exists(), "old socket should be gone after helper rename");

        // Best-effort cleanup of the (now-renamed) files; the leaked accept
        // thread is reaped when the test process exits.
        let _ = std::fs::remove_file(&new_sock);
        let _ = std::fs::remove_file(server::pid_path(&new_sock));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- issue #83: legacy cmux-<uid> runtime-root discovery ---

    /// Make `dir` and drop a zero-byte `<name>.sock` in it. A plain file is
    /// enough: `is_session_socket_live` cannot connect to it, so it reads
    /// as `stale` — discovery only cares that the row appears.
    fn mk_sock_root(dir: &std::path::Path, names: &[&str]) {
        std::fs::create_dir_all(dir).unwrap();
        for name in names {
            std::fs::write(dir.join(format!("{name}.sock")), b"").unwrap();
        }
    }

    fn unique_tmp(tag: &str) -> PathBuf {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("mtyx-83-{tag}-{}-{stamp}", std::process::id()))
    }

    /// AC2: two synthetic roots (canonical + legacy) both contribute rows,
    /// each carrying the socket_path of the root it was found in — so a
    /// legacy row reconnects to the legacy socket.
    #[test]
    fn discover_sessions_in_roots_merges_canonical_and_legacy() {
        let base = unique_tmp("merge");
        let canonical = base.join("mtyx-1000");
        let legacy = base.join("cmux-1000");
        mk_sock_root(&canonical, &["alpha"]);
        mk_sock_root(&legacy, &["beta"]);

        let found = discover_sessions_in_roots(&[canonical.clone(), legacy.clone()]);
        let mut names: Vec<String> = found.iter().map(|s| s.session.clone()).collect();
        names.sort();
        assert_eq!(names, vec!["alpha", "beta"]);
        assert_eq!(
            found.iter().find(|s| s.session == "alpha").unwrap().socket_path,
            canonical.join("alpha.sock")
        );
        assert_eq!(
            found.iter().find(|s| s.session == "beta").unwrap().socket_path,
            legacy.join("beta.sock"),
            "legacy row must carry its legacy socket_path so attach connects there"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// AC2: a same-named session in both roots resolves to the canonical
    /// one (the legacy row is dropped, not merged).
    #[test]
    fn discover_sessions_in_roots_canonical_wins_on_collision() {
        let base = unique_tmp("collide");
        let canonical = base.join("mtyx-1000");
        let legacy = base.join("cmux-1000");
        mk_sock_root(&canonical, &["demo"]);
        mk_sock_root(&legacy, &["demo"]);

        let found = discover_sessions_in_roots(&[canonical.clone(), legacy]);
        assert_eq!(found.len(), 1, "collision must dedupe to one row");
        assert_eq!(found[0].session, "demo");
        assert_eq!(found[0].socket_path, canonical.join("demo.sock"));

        let _ = std::fs::remove_dir_all(&base);
    }

    /// An explicit `--socket <parent>/x.sock` pins discovery to that one
    /// parent, verbatim — no legacy root appended (issue #83: must not
    /// regress).
    #[test]
    fn discovery_roots_pins_explicit_socket_parent() {
        let global = GlobalArgs {
            session: None,
            socket: Some(PathBuf::from("/tmp/mtyx-explicit/x.sock")),
            json: false,
            machine: None,
        };
        assert_eq!(discovery_roots(&global), vec![PathBuf::from("/tmp/mtyx-explicit")]);
    }

    /// AC2 (env variant): `XDG_RUNTIME_DIR` pointing at a temp base that
    /// holds both `mtyx-<uid>/` and `cmux-<uid>/` subdirs makes the public
    /// `discover_sessions` see both roots. The env mutation is restored
    /// before any assertion so a panic cannot leak it to sibling tests.
    #[test]
    fn discover_sessions_from_env_roots_includes_legacy() {
        let base = unique_tmp("env");
        std::fs::create_dir_all(&base).unwrap();
        let prev = std::env::var_os("XDG_RUNTIME_DIR");
        std::env::set_var("XDG_RUNTIME_DIR", &base);
        let canonical = mux_core::platform::runtime_dir();
        let legacy = mux_core::platform::legacy_runtime_dir();
        mk_sock_root(&canonical, &["newdemo"]);
        mk_sock_root(&legacy, &["olddemo"]);

        let global = GlobalArgs { session: None, socket: None, json: false, machine: None };
        let found = discover_sessions(&global);

        match prev {
            Some(v) => std::env::set_var("XDG_RUNTIME_DIR", v),
            None => std::env::remove_var("XDG_RUNTIME_DIR"),
        }

        let mut names: Vec<String> = found.iter().map(|s| s.session.clone()).collect();
        names.sort();
        assert_eq!(names, vec!["newdemo", "olddemo"]);
        assert_eq!(
            found.iter().find(|s| s.session == "olddemo").unwrap().socket_path,
            legacy.join("olddemo.sock")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // --- issue #91: tmux-style shorthand aliases ---

    /// AC3: an alias must never collide with an existing verb name (a
    /// colliding alias is dead at best and silently changes an existing
    /// verb's meaning at worst), and every alias target must be a real
    /// command — a VerbSpec, or the TUI `attach` subcommand which
    /// main.rs dispatches before the verb table.
    #[test]
    fn verb_aliases_never_collide_with_existing_verbs() {
        for (alias, canonical) in VERB_ALIASES {
            assert!(
                verb_by_name(alias).is_none(),
                "alias {alias:?} collides with an existing verb name"
            );
            assert!(
                verb_by_name(canonical).is_some() || *canonical == "attach",
                "alias {alias:?} points at unknown command {canonical:?}"
            );
        }
    }

    // --- D1: the `agent` noun vs the verb table ---

    /// `agent` is a main.rs pre-dispatch noun (like `agent-pattern`),
    /// never a VerbSpec or an alias: the noun rewrite happens BEFORE
    /// `is_cli_invocation`, so a verb named `agent` would be dead code
    /// at best and an ambiguously-ordered dispatch at worst. Pin both
    /// invariants the way `verb_aliases_never_collide_with_existing_verbs`
    /// pins the alias set.
    #[test]
    fn agent_noun_is_never_a_verb_or_alias() {
        assert!(verb_by_name("agent").is_none(), "`agent` must not be a VerbSpec");
        assert!(
            VERB_ALIASES.iter().all(|(alias, _)| *alias != "agent"),
            "`agent` must not be a VERB_ALIASES entry"
        );
    }

    /// The flat verb the noun rewrites onto is a real verb with the
    /// documented flags, and `build_agent_prompt` maps them onto the
    /// `agent-prompt` wire shape.
    #[test]
    fn agent_prompt_parses_target_text_force() {
        let parsed = parse_ok(&["agent-prompt", "--target", "demo", "--text", "hi there"]);
        assert_eq!(parsed.verb.name, "agent-prompt");
        let built = (parsed.verb.build)(&parsed.flags).unwrap();
        assert_eq!(built["target"], json!("demo"));
        assert_eq!(built["text"], json!("hi there"));
        assert!(built.get("force").is_none(), "force must be optional");

        let forced = parse_ok(&["agent-prompt", "--target", "demo", "--text", "x", "--force"]);
        let built = (forced.verb.build)(&forced.flags).unwrap();
        assert_eq!(built["force"], json!(true));
    }

    /// `agent-start` carries the name plus the verbatim `--exec --`
    /// argv, and `build_agent_start` maps them onto the new-tab request
    /// shape (the runner reuses `build_new_tab` for the real RPC).
    #[test]
    fn agent_start_carries_name_and_exec() {
        let parsed = parse_ok(&[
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
        ]);
        assert_eq!(parsed.verb.name, "agent-start");
        assert_eq!(
            parsed.flags.exec.as_deref(),
            Some(["bash".to_string(), "-c".to_string(), "sleep 1".to_string()].as_slice())
        );
        let built = (parsed.verb.build)(&parsed.flags).unwrap();
        assert_eq!(built["name"], json!("demo"));
        assert_eq!(built["cwd"], json!("/tmp"));
        assert_eq!(built["command"], json!(["bash", "-c", "sleep 1"]));
    }

    // --- issue #211: per-spawn env injection on `run` (+ --env-file) ---

    /// Write `contents` to a unique temp env-file and hand back its path.
    fn write_env_file(tag: &str, contents: &str) -> PathBuf {
        let path = unique_tmp(tag);
        std::fs::write(&path, contents).unwrap();
        path
    }

    /// Build `argv` through the real parser + verb builder, returning the
    /// wire value or the `UsageError` message.
    fn build_argv(argv: &[&str]) -> Result<Value, String> {
        let parsed = parse_ok(argv);
        (parsed.verb.build)(&parsed.flags).map_err(|err| err.0)
    }

    /// `run --env A=B,C=D -- sh` → `argv` carries the child argv, `env`
    /// carries the pairs, and no `command` key is emitted (`run`'s argv
    /// must never ride the shell-string field).
    #[test]
    fn run_accepts_env_pairs_before_argv() {
        let built = build_argv(&["run", "--env", "A=B,C=D", "--", "sh"]).unwrap();
        assert_eq!(built["argv"], json!(["sh"]));
        assert_eq!(built["env"], json!({"A": "B", "C": "D"}));
        assert!(built.get("command").is_none(), "run argv must not ride command: {built}");
    }

    /// The `--env=A=...` spelling and a value that itself contains `=`.
    #[test]
    fn run_accepts_equals_form_and_values_with_equals() {
        let built = build_argv(&["run", "--env=A=b=c", "--", "sh"]).unwrap();
        assert_eq!(built["env"]["A"], json!("b=c"));
    }

    /// `--env-file` alone: line-oriented KEY=VALUE, comments/blank lines
    /// skipped, values may contain `=`, and an empty value is allowed.
    #[test]
    fn run_env_file_parses_lines_and_values_with_equals() {
        let path = write_env_file("211-lines", "K1=v1\n# c\n\nK2=a=b\nK3=\n");
        let built = build_argv(&["run", "--env-file", path.to_str().unwrap(), "--", "sh"])
            .unwrap();
        assert_eq!(built["env"], json!({"K1": "v1", "K2": "a=b", "K3": ""}));
        let _ = std::fs::remove_file(&path);
    }

    /// D4: `--env` (inline) overrides `--env-file`; non-overridden file
    /// entries survive. Within one source the later entry wins.
    #[test]
    fn run_env_overrides_env_file() {
        let path = write_env_file("211-override", "A=from_file\nB=from_file\nA=later_file\n");
        let built = build_argv(&[
            "run",
            "--env-file",
            path.to_str().unwrap(),
            "--env",
            "A=from_flag",
            "--",
            "sh",
        ])
        .unwrap();
        assert_eq!(built["env"]["A"], json!("from_flag"));
        assert_eq!(built["env"]["B"], json!("from_file"));
        let _ = std::fs::remove_file(&path);
    }

    /// A malformed line names the path + line number only — never the
    /// line text (it may be a secret). A missing file names the path.
    #[test]
    fn run_env_file_errors_never_contain_the_line() {
        let path = write_env_file("211-bad", "GOOD=1\nAPI_KEY sk-live-secret\n");
        let err = build_argv(&["run", "--env-file", path.to_str().unwrap(), "--", "sh"])
            .unwrap_err();
        assert!(err.contains("env-file"), "got {err:?}");
        assert!(err.contains("line 2"), "got {err:?}");
        assert!(!err.contains("sk-live-secret"), "error must not echo the line: {err:?}");
        let _ = std::fs::remove_file(&path);

        let missing = unique_tmp("211-missing");
        let err = build_argv(&["run", "--env-file", missing.to_str().unwrap(), "--", "sh"])
            .unwrap_err();
        assert!(err.contains("failed to read --env-file"), "got {err:?}");
        assert!(err.contains(missing.to_str().unwrap()), "got {err:?}");
    }

    /// Default behaviour is unchanged: no `env` flag → no `env` key.
    #[test]
    fn run_without_env_has_no_env_key() {
        let built = build_argv(&["run", "--", "sh"]).unwrap();
        assert!(built.get("env").is_none(), "default run must stay env-less: {built}");
    }

    /// `agent start` accepts `--env-file` too (it rides `build_new_tab`),
    /// while `new-tab` keeps rejecting it (D5 fence).
    #[test]
    fn agent_start_accepts_env_file() {
        let path = write_env_file("211-agent", "BAZ=a=b\n");
        let parsed = parse_ok(&[
            "agent-start",
            "--name",
            "coder",
            "--env-file",
            path.to_str().unwrap(),
            "--exec",
            "--",
            "claude",
        ]);
        assert_eq!(parsed.verb.name, "agent-start");
        let new_tab = build_new_tab(&parsed.flags).unwrap();
        assert_eq!(new_tab["env"], json!({"BAZ": "a=b"}));
        assert_eq!(new_tab["command"], json!(["claude"]));
        let _ = std::fs::remove_file(&path);

        let err = parse_err(&[
            "new-tab",
            "--env-file",
            path.to_str().unwrap(),
            "--exec",
            "--",
            "ls",
        ]);
        assert_eq!(err, "unknown flag --env-file for new-tab");
    }

    /// The pre-#211 `--env` error strings stay byte-for-byte identical.
    #[test]
    fn run_env_error_strings_are_unchanged() {
        let err = build_argv(&["run", "--env", "NOEQ", "--", "sh"]).unwrap_err();
        assert!(err.contains("--env entries must be K=V"), "got {err:?}");

        let err = build_argv(&["run", "--env", "=v", "--", "sh"]).unwrap_err();
        assert_eq!(err, "--env keys cannot be empty");
        assert!(!err.contains("=v"), "error must not echo the value: {err:?}");
    }

    /// The noun's other two rewrites land on existing verbs
    /// (`wait-agent-status`, `agent-read`), which parse with the
    /// defaults the rewrite supplies.
    #[test]
    fn agent_wait_and_read_rewrite_targets_parse() {
        let wait = parse_ok(&[
            "wait-agent-status",
            "--target",
            "demo",
            "--status",
            "blocked",
            "--timeout",
            "60000",
        ]);
        assert_eq!(wait.verb.name, "wait-agent-status");

        let read = parse_ok(&["agent-read", "--target", "demo", "--source", "recent-unwrapped"]);
        assert_eq!(read.verb.name, "agent-read");
        let built = (read.verb.build)(&read.flags).unwrap();
        assert_eq!(built["target"], json!("demo"));
        assert_eq!(built["source"], json!("recent-unwrapped"));
    }

    /// AC2 + AC1: every alias rewrites to its canonical spelling, and
    /// for verb targets `parse` then resolves the SAME VerbSpec the
    /// long form resolves (pointer-identical handler table entry). The
    /// socket request carries the canonical `cmd`, so `--json` output
    /// is byte-identical to the long-form invocation.
    #[test]
    fn verb_aliases_resolve_to_the_same_verb_spec() {
        for (alias, canonical) in VERB_ALIASES {
            // Rewritten at the verb position after global flags.
            let mut args = vec!["--json".to_string(), alias.to_string()];
            resolve_verb_alias(&mut args);
            assert_eq!(args[0], "--json", "global flags must not be touched");
            assert_eq!(args[1], *canonical, "alias {alias:?} must rewrite to {canonical:?}");

            if *canonical == "attach" {
                // Not a VerbSpec: `mtyx at` must become exactly the argv
                // that `mtyx attach` feeds main.rs's TUI subcommand
                // parse, so both spellings dispatch identically.
                continue;
            }
            let long = vec!["--json".to_string(), canonical.to_string()];
            match (parse(&args), parse(&long)) {
                (Ok(Parsed::Command(short)), Ok(Parsed::Command(full))) => {
                    assert!(
                        std::ptr::eq(short.verb, full.verb),
                        "{alias:?} and {canonical:?} must resolve to the same VerbSpec"
                    );
                    assert_eq!(short.verb.name, *canonical);
                }
                _ => panic!("parse failed for alias {alias:?} / {canonical:?}"),
            }
        }
    }

    /// AC3: exact whole-word match only. Prefixed verbs (`list-sessions`
    /// vs `ls`, `new-tab`/`new-screen` vs `new`, `attach-surface` vs
    /// `at`, `read-screen` vs `read`, `screenshot` vs `shot`) are never
    /// rewritten, an alias-spelled flag VALUE (`--session ls`) is not
    /// the verb position, and a verb-less argv falls through unchanged.
    #[test]
    fn verb_aliases_match_exact_words_and_never_prefixes() {
        for verb in [
            "list-sessions",
            "list-workspaces",
            "new-tab",
            "new-screen",
            "new-workspace",
            "attach-surface",
            "read-screen",
            "screenshot",
        ] {
            assert!(verb_by_name(verb).is_some(), "test premise: {verb:?} is a verb");
            let mut args = vec![verb.to_string()];
            resolve_verb_alias(&mut args);
            assert_eq!(args[0], verb, "exact verb {verb:?} must not be rewritten");
        }
        // A flag value is never the verb position.
        let mut args = vec!["--session".to_string(), "ls".to_string()];
        resolve_verb_alias(&mut args);
        assert_eq!(args[1], "ls", "an alias-spelled --session value must not be rewritten");
        // No verb at all: unchanged (TUI launch flags pass through).
        let mut args = vec!["--headless".to_string()];
        resolve_verb_alias(&mut args);
        assert_eq!(args, vec!["--headless".to_string()]);
    }

    // --- issue #98: flag order, `=` forms, `--` passthrough, envelope ---

    fn parse_ok(args: &[&str]) -> CliArgs {
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        match parse(&owned) {
            Ok(Parsed::Command(args)) => args,
            _ => panic!("parse({args:?}) did not yield a command"),
        }
    }

    fn parse_err(args: &[&str]) -> String {
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        match parse(&owned) {
            Err(UsageError(msg)) => msg,
            _ => panic!("parse({args:?}) should have errored"),
        }
    }

    /// AC2: `--flag value` and `--flag=value` land in the same FlagMap
    /// slot, for both verb flags and the global --socket/--session.
    #[test]
    fn parse_accepts_space_and_equals_flag_forms() {
        let spaced = parse_ok(&["read-screen", "--surface", "7"]);
        assert_eq!(spaced.flags.values.get("surface").map(String::as_str), Some("7"));

        let equals = parse_ok(&["read-screen", "--surface=7"]);
        assert_eq!(equals.flags.values.get("surface").map(String::as_str), Some("7"));

        // A value may itself contain '=' (the first '=' splits).
        let env = parse_ok(&["new-tab", "--env=A=B,C=D"]);
        assert_eq!(env.flags.values.get("env").map(String::as_str), Some("A=B,C=D"));

        // Global flags accept the equals form too, before or after the verb.
        let global = parse_ok(&["--socket=/tmp/x.sock", "identify"]);
        assert_eq!(global.global.socket, Some(PathBuf::from("/tmp/x.sock")));
        let after = parse_ok(&["identify", "--session=work"]);
        assert_eq!(after.global.session.as_deref(), Some("work"));

        // Bare-bool valued forms keep their value (`--group=0` is false).
        let group = parse_ok(&["close-workspace", "--workspace=1", "--group=0"]);
        assert_eq!(group.flags.optional_bool("group"), Some(false));
    }

    /// AC2: flags parse identically before and after the positional
    /// (screenshot's <file> is the one positional-taking verb).
    #[test]
    fn parse_flags_in_any_position_relative_to_positional() {
        for argv in [
            vec!["screenshot", "--surface", "3", "out.png"],
            vec!["screenshot", "out.png", "--surface", "3"],
            vec!["screenshot", "--surface=3", "out.png"],
            vec!["screenshot", "out.png", "--surface=3"],
        ] {
            let parsed = parse_ok(&argv);
            assert_eq!(
                parsed.flags.values.get("surface").map(String::as_str),
                Some("3"),
                "{argv:?}"
            );
            assert_eq!(
                parsed.flags.values.get("output").map(String::as_str),
                Some("out.png"),
                "{argv:?}"
            );
        }
        // Passing both the positional and --output is still an error,
        // whichever way round they appear.
        assert!(parse_err(&["screenshot", "out.png", "--output", "other.png"])
            .contains("duplicate flag --output"));
        assert!(parse_err(&["screenshot", "--output", "other.png", "out.png"]).contains("once"));
    }

    /// AC3: a bare `--` ends flag parsing — everything after it is a
    /// positional, even flag-shaped tokens, global-flag names, and
    /// `--exec` (which only means exec-argv in its `--exec --` form).
    #[test]
    fn parse_dashdash_makes_following_tokens_positional() {
        let parsed = parse_ok(&["screenshot", "--surface=1", "--", "--weird.png"]);
        assert_eq!(parsed.flags.values.get("output").map(String::as_str), Some("--weird.png"));

        // `--json` after `--` is a positional, not the global flag.
        let parsed = parse_ok(&["screenshot", "--", "--json"]);
        assert!(!parsed.global.json);
        assert_eq!(parsed.flags.values.get("output").map(String::as_str), Some("--json"));

        // A verb with no positional slot rejects the token as an
        // unexpected ARGUMENT (not an unknown FLAG).
        let err = parse_err(&["read-screen", "--surface=1", "--", "--weird"]);
        assert!(err.contains("unexpected argument"), "got {err:?}");

        // `--exec` after `--` is a positional too, never the exec form.
        let err = parse_err(&["new-tab", "--", "--exec", "ls"]);
        assert!(err.contains("unexpected argument"), "got {err:?}");

        // The `--exec -- <argv>` form is untouched (issue #76).
        let parsed = parse_ok(&["new-tab", "--exec", "--", "ls", "-la"]);
        assert_eq!(parsed.flags.exec.as_deref(), Some(&["ls".to_string(), "-la".to_string()][..]));
    }

    /// AC4: the --json error envelope carries ok:false plus the exit
    /// code and message.
    #[test]
    fn error_envelope_carries_code_and_message() {
        let envelope = error_envelope(2, "unknown flag --file for agent-read");
        assert_eq!(envelope["ok"].as_bool(), Some(false));
        assert_eq!(envelope["error"]["code"].as_i64(), Some(2));
        assert_eq!(
            envelope["error"]["message"].as_str(),
            Some("unknown flag --file for agent-read")
        );
    }

    // --- issue #85: wait-ready verb ---

    /// `wait-ready` parses --surface (required) and optional --timeout,
    /// and the wire request maps them onto surface/timeout_ms.
    #[test]
    fn wait_ready_builds_request() {
        let parsed = parse_ok(&["wait-ready", "--surface", "7"]);
        assert_eq!(parsed.verb.name, "wait-ready");
        let built = (parsed.verb.build)(&parsed.flags).unwrap();
        assert_eq!(built["surface"].as_u64(), Some(7));
        assert!(built.get("timeout_ms").is_none(), "timeout is optional: {built}");

        let parsed = parse_ok(&["wait-ready", "--surface=9", "--timeout", "2500"]);
        let built = (parsed.verb.build)(&parsed.flags).unwrap();
        assert_eq!(built["surface"].as_u64(), Some(9));
        assert_eq!(built["timeout_ms"].as_u64(), Some(2500));
    }

    /// AC1/AC2: `wait-ready` maps `ready:false` to exit 1 while STILL
    /// printing the JSON payload; `ready:true` exits 0. The flag only
    /// affects `wait-ready`, so a generic ok response is unaffected.
    #[test]
    fn wait_ready_exit_code_tracks_ready_field() {
        let not_ready = json!({
            "ok": true,
            "data": {"ready": false, "surface": 3, "prompt_seen": false, "child": null, "elapsed_ms": 501}
        });
        assert_eq!(print_response(&not_ready, true, print_wait_ready, true), 1);
        // The gate is off for every other verb: ok:true is always exit 0.
        assert_eq!(print_response(&not_ready, true, print_wait_ready, false), 0);

        let ready = json!({
            "ok": true,
            "data": {"ready": true, "surface": 3, "prompt_seen": true,
                     "child": {"pid": 42, "comm": "sleep"}, "elapsed_ms": 12}
        });
        assert_eq!(print_response(&ready, true, print_wait_ready, true), 0);
    }

    /// Issue #92: `notify-ack` builds the documented wire request and
    /// rejects the ambiguous `--all --id N` combination.
    #[test]
    fn notify_ack_build_maps_flags_and_rejects_all_plus_id() {
        let all = parse_ok(&["notify-ack", "--surface", "4", "--client", "c1"]);
        let built = (all.verb.build)(&all.flags).unwrap();
        assert_eq!(built["surface"], json!(4));
        assert_eq!(built["client"], json!("c1"));
        assert!(built.get("notification_id").is_none(), "default is ack-all");

        let by_id = parse_ok(&["notify-ack", "--surface", "4", "--id", "9"]);
        let built = (by_id.verb.build)(&by_id.flags).unwrap();
        assert_eq!(built["notification_id"], json!(9));

        let conflict = parse_ok(&["notify-ack", "--all", "--id", "9"]);
        let err = (conflict.verb.build)(&conflict.flags).unwrap_err();
        assert!(err.0.contains("mutually exclusive"), "got: {}", err.0);

        // No --client keeps the pre-#92 subscribe shape (empty object).
        let sub = parse_ok(&["subscribe"]);
        assert_eq!((sub.verb.build)(&sub.flags).unwrap(), json!({}));
        let sub = parse_ok(&["subscribe", "--client", "c2"]);
        assert_eq!((sub.verb.build)(&sub.flags).unwrap()["client"], json!("c2"));
    }

    #[test]
    fn answer_and_write_bytes_build_requests() {
        let ans_down = parse_ok(&["answer", "down"]);
        let built = (ans_down.verb.build)(&ans_down.flags).unwrap();
        assert_eq!(
            built["bytes"],
            json!(base64::engine::general_purpose::STANDARD.encode(b"\x1b[B"))
        );
        assert_eq!(built["origin"], json!("operator-hatch"));
        assert!(built.get("surface").is_none());

        let ans_surface = parse_ok(&["answer", "--surface", "5", "enter"]);
        let built = (ans_surface.verb.build)(&ans_surface.flags).unwrap();
        assert_eq!(built["surface"], json!(5));
        assert_eq!(
            built["bytes"],
            json!(base64::engine::general_purpose::STANDARD.encode(b"\r"))
        );
        assert_eq!(built["origin"], json!("operator-hatch"));

        let ans_ctrl_c = parse_ok(&["answer", "ctrl-c"]);
        let built = (ans_ctrl_c.verb.build)(&ans_ctrl_c.flags).unwrap();
        assert_eq!(
            built["bytes"],
            json!(base64::engine::general_purpose::STANDARD.encode(b"\x03"))
        );
        assert_eq!(built["origin"], json!("operator-hatch"));

        let ans_digit = parse_ok(&["answer", "2"]);
        let built = (ans_digit.verb.build)(&ans_digit.flags).unwrap();
        assert_eq!(
            built["bytes"],
            json!(base64::engine::general_purpose::STANDARD.encode(b"2"))
        );
        assert_eq!(built["origin"], json!("operator-hatch"));

        let wb = parse_ok(&["write-bytes", "--bytes", "aGVsbG8="]);
        let built = (wb.verb.build)(&wb.flags).unwrap();
        assert_eq!(built["bytes"], json!("aGVsbG8="));
        assert!(built.get("origin").is_none());
    }

    /// Issue #140 AC3: without the new `detections` map the
    /// `detect-agents` human printer is byte-for-byte unchanged, so an
    /// older daemon still renders exactly the `<surface> <agent>` rows.
    #[test]
    fn detect_agents_printer_unchanged_without_detections() {
        let data = json!({"agents": {"13": "pi", "2": "unknown"}});
        let mut out: Vec<u8> = Vec::new();
        print_detect_agents(&data, &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "2 unknown\n13 pi\n");
    }

    /// Issue #140 AC3: when the daemon adds the `detections` map, each row
    /// gains `<state> <source>` columns (`13 pi idle heuristic`), missing
    /// fields degrade like the sibling printers (`none`/`unknown`).
    #[test]
    fn detect_agents_printer_appends_state_and_source_columns() {
        let data = json!({
            "agents": {"13": "pi", "2": "unknown"},
            "detections": {
                "13": {"agent": "pi", "state": "idle", "source": "heuristic",
                       "confidence": "medium", "evidence": "screen marker 'pi> '"},
                "2": {"agent": "unknown", "state": "unknown", "source": null,
                      "confidence": null, "evidence": "no agent markers above confidence threshold"}
            }
        });
        let mut out: Vec<u8> = Vec::new();
        print_detect_agents(&data, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "2 unknown unknown none\n13 pi idle heuristic\n"
        );
    }

    // --- issue #143 AC2 / PR #152 review finding F8: SKILL.md examples ---

    /// The documented `mtyx ...` command lines in `SKILL.md` — fenced bash
    /// blocks plus the backticked cells of the quick-verb table. Prose
    /// mentions and shell scaffolding (`if mtyx ...; then`, `$(...)`
    /// assignments) are deliberately out of scope: this is a representative
    /// checker, not a full shell parser.
    fn skill_command_lines(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut fenced = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("```") {
                fenced = !fenced;
                continue;
            }
            if fenced {
                if trimmed.starts_with("mtyx ") {
                    out.push(trimmed.to_string());
                }
            } else if trimmed.starts_with('|') {
                let mut rest = trimmed;
                while let Some(open) = rest.find('`') {
                    let after = &rest[open + 1..];
                    let Some(close) = after.find('`') else { break };
                    let span = after[..close].trim();
                    if span.starts_with("mtyx ") {
                        out.push(span.to_string());
                    }
                    rest = &after[close + 1..];
                }
            }
        }
        out
    }

    /// Split one documented command line into shell words, stopping at the
    /// first unquoted command separator (`|`, `;`, `&`, `>`) and tolerating
    /// the doc conventions: `[--flag]` optional brackets, `<placeholder>`
    /// values, and quoted strings containing spaces.
    fn skill_argv(line: &str) -> Vec<String> {
        let chars: Vec<char> = line.chars().collect();
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut quote: Option<char> = None;
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' && i + 1 < chars.len() {
                    i += 1;
                    cur.push(chars[i]);
                } else {
                    cur.push(c);
                }
            } else {
                match c {
                    '\'' | '"' => quote = Some(c),
                    '\\' if i + 1 < chars.len() => {
                        i += 1;
                        cur.push(chars[i]);
                    }
                    // Unquoted `#` starts a shell comment (the hygiene
                    // example carries an inline alternative after `gc`).
                    '|' | ';' | '&' | '#' => break,
                    // A redirect ends the command, but `>` closing a
                    // `<placeholder>` is documentation syntax.
                    '>' if !cur.starts_with('<') => break,
                    '[' | ']' => {}
                    c if c.is_whitespace() => {
                        if !cur.is_empty() {
                            out.push(std::mem::take(&mut cur));
                        }
                    }
                    _ => cur.push(c),
                }
            }
            i += 1;
        }
        if !cur.is_empty() {
            out.push(cur);
        }
        out
    }

    /// Index of the first token that is not a global flag (the same scan
    /// `resolve_verb_alias` performs).
    fn skill_first_verb(argv: &[String]) -> Option<usize> {
        let mut i = 0;
        while i < argv.len() {
            match argv[i].as_str() {
                "--socket" | "--session" | "--machine" => i += 2,
                a if a.starts_with("--socket=")
                    || a.starts_with("--session=")
                    || a.starts_with("--machine=") =>
                {
                    i += 1
                }
                "--json" => i += 1,
                _ => return Some(i),
            }
        }
        None
    }

    /// Rewrite the documented noun forms onto their flat verbs the way
    /// `main.rs` does: `agent <start|prompt|wait|read|list>` (via
    /// `rewrite_agent_verb`) and `agent-pattern <add|list|remove>`.
    fn skill_rewrite_nouns(argv: &mut Vec<String>) {
        let Some(idx) = skill_first_verb(argv) else { return };
        let head = argv[..idx].to_vec();
        let rest = &argv[idx..];
        let rewritten: Vec<String> = match rest[0].as_str() {
            "agent" => match rest.get(1).map(String::as_str) {
                Some("start") => {
                    let name = rest.get(2).cloned().expect("agent start needs a name");
                    let tail = &rest[3..];
                    let sep = tail
                        .iter()
                        .position(|t| t == "--")
                        .expect("agent start needs `-- <argv>`");
                    let mut out = vec!["agent-start".to_string(), "--name".into(), name];
                    out.extend(tail[..sep].iter().cloned());
                    out.push("--exec".into());
                    out.push("--".into());
                    out.extend(tail[sep + 1..].iter().cloned());
                    out
                }
                Some("prompt") => {
                    let name = rest.get(2).cloned().expect("agent prompt needs a name");
                    let mut out = vec!["agent-prompt".to_string(), "--target".into(), name];
                    let mut text: Vec<String> = Vec::new();
                    for tok in &rest[3..] {
                        if tok == "--force" {
                            out.push(tok.clone());
                        } else {
                            text.push(tok.clone());
                        }
                    }
                    out.push("--text".into());
                    out.push(text.join(" "));
                    out
                }
                Some(sub @ ("wait" | "read")) => {
                    let name = rest.get(2).cloned().expect("agent wait/read needs a name");
                    let verb = if sub == "wait" { "wait-agent-status" } else { "agent-read" };
                    let mut out = vec![verb.to_string(), "--target".into(), name];
                    out.extend(rest[3..].iter().cloned());
                    out
                }
                Some("list") => {
                    let mut out = vec!["agent-list".to_string()];
                    out.extend(rest[2..].iter().cloned());
                    out
                }
                _ => rest.to_vec(),
            },
            "agent-pattern" => match rest.get(1).map(String::as_str) {
                Some("add") => {
                    let name = rest.get(2).cloned().expect("agent-pattern add needs a name");
                    let mut out =
                        vec!["agent-pattern-add".to_string(), "--name".into(), name];
                    out.extend(rest[3..].iter().cloned());
                    out
                }
                Some("remove") => {
                    let name = rest.get(2).cloned().expect("agent-pattern remove needs a name");
                    vec!["agent-pattern-remove".to_string(), "--name".into(), name]
                }
                Some("list") => vec!["agent-pattern-list".to_string()],
                _ => rest.to_vec(),
            },
            _ => rest.to_vec(),
        };
        let mut out = head;
        out.extend(rewritten);
        *argv = out;
    }

    /// Issue #143 AC2 (PR #152 review finding F8): every `mtyx ...` example
    /// in the shipped `SKILL.md` must name a real verb and only that verb's
    /// allowed flags — the check the AC asked for, using the verb table as
    /// the source of truth rather than a hard-coded list. Verb aliases and
    /// the documented noun forms are rewritten exactly like `main.rs` before
    /// the CLI parser runs. Commands dispatched outside the VerbSpec table
    /// (`attach`, `agents`, …) and the daemon bootstrap (`mtyx --headless`)
    /// are skipped by design.
    #[test]
    fn skill_md_examples_parse_against_verb_specs() {
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let path = repo_root.join("SKILL.md");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));

        // CLI-only commands handled before/outside the VerbSpec table.
        const MAIN_ONLY: &[&str] = &[
            "attach",
            "agents",
            "agent-pattern",
            "ssh",
            "machine",
            "theme",
            "completions",
            "plugin",
            "socket-watchdog",
        ];

        let lines = skill_command_lines(&text);
        assert!(
            lines.len() >= 20,
            "expected to extract SKILL.md examples, got {}",
            lines.len()
        );

        let mut checked = 0usize;
        for line in &lines {
            let argv = skill_argv(line);
            assert_eq!(argv.first().map(String::as_str), Some("mtyx"), "line: {line}");
            let mut argv: Vec<String> = argv.into_iter().skip(1).collect();
            // `--headless` is consumed by main.rs before `cli::parse`.
            argv.retain(|arg| arg != "--headless");
            resolve_verb_alias(&mut argv);
            rewrite_pane_worktree_alias(&mut argv);
            skill_rewrite_nouns(&mut argv);
            let Some(idx) = skill_first_verb(&argv) else {
                // `mtyx --headless --session <name>`: daemon bootstrap.
                continue;
            };
            let verb = argv[idx].as_str();
            if verb_by_name(verb).is_none() {
                assert!(
                    MAIN_ONLY.contains(&verb),
                    "SKILL.md documents an unknown verb `{verb}` in: {line}"
                );
                continue;
            }
            match parse(&argv) {
                Ok(Parsed::Command(_)) => checked += 1,
                Ok(Parsed::Help) => {}
                Err(err) => {
                    panic!("SKILL.md example does not parse: `{line}`\n  mtyx: {}", err.0)
                }
            }
        }
        assert!(checked >= 20, "only {checked} SKILL.md examples were validated");
    }

}
