<!-- AUTO-GENERATED FROM mux/docs/protocol.md BY scripts/sync-docs-site.sh — DO NOT EDIT DIRECTLY -->

# Control Socket Protocol

As of protocol v7, every server speaks JSON Lines over a Unix domain socket. Send one JSON object per line. Every request receives one response line. `subscribe` and `attach-surface` also push event lines on the same connection.

For shell use, prefer `mtyx <verb>`; it wraps the same socket commands and preserves JSON output with `--json`.

## Socket Path Resolution

The client (`mtyx <verb>`) resolves the daemon socket in this order:

1. `--socket <path>` — explicit path wins.
2. `$MTYX_MUX_SOCKET` — when set and non-empty. At startup the CLI first runs a legacy shim: if `MTYX_MUX_SOCKET` is unset but `CMUX_MUX_SOCKET` is set, the `CMUX_*` value is copied into the `MTYX_*` variable, so legacy environments keep working.
3. `--session <name>` (default `main`) — the canonical path is
   `$XDG_RUNTIME_DIR/mtyx-<uid>/<session>.sock`, falling back to `$TMPDIR` and
   then `/tmp` when `XDG_RUNTIME_DIR` is unset. If the canonical path is not
   live and the legacy `cmux-<uid>/<session>.sock` at the same base directory
   IS live, the legacy path is used instead.

## identify

`identify` reports the protocol version and, since protocol 7 (issue #88), a `capabilities` record for feature negotiation. The defined capabilities are `input-ack`: confirmed (receipted) `send` — see [Confirmed Input](#confirmed-input-receipted-send) — and, since protocol 8 (issue #176, additive), `osc7501`: in-band OSC 7501 agent status (see [In-band agent status](#in-band-agent-status-osc-7501)). A client wanting confirmed input must gate on `capabilities["input-ack"] == true` and refuse (structured `legacy_host_receipt_rejected` error) against a daemon lacking it, never silently downgrade. A client that wants OSC 7501 `agent-state-changed` events to parse can gate on `capabilities["osc7501"] == true`. Issue #213 adds three more additive keys: `reload-config` (the `reload-config` verb), `window-title` (`set-window-title`/`clear-window-title`) and `scroll-changed` (`scroll-changed` events on `subscribe` streams) — see [Control verbs](#control-verbs-ping-reload-config-window-title-issue-213). Issue #214 adds the additive `respawn` key: re-run a dead pane's recorded command in place — see [respawn](#respawn-issue-214). Additive keys `list-notifications` (the `list-notifications` RPC) and `filtered-subscribe` (server-side `events`/`surfaces` filtering on `subscribe`) advertise notification listing and filtered subscriptions without a protocol bump.

```json
{"id":1,"cmd":"identify"}
{"id":1,"ok":true,"data":{"app":"mtyx","version":"...","protocol":9,"capabilities":{"input-ack":true,"osc7501":true,"reload-config":true,"window-title":true,"scroll-changed":true,"respawn":true,"list-notifications":true,"filtered-subscribe":true},"session":"main","pid":12345,"dropped_events":0}}
```

Since issue #195 the reply also carries `dropped_events` (additive reply key; no protocol bump): the number of events the daemon's broadcaster has dropped for stalled subscribers since it started, across every subscriber it has had. Each subscriber's queue is bounded (4096 events) and a full queue drops rather than blocks the emitter, so a client that stops reading its `subscribe` stream loses the surplus; `dropped_events` is the operator-visible total — `0` means nothing has overflowed, and it never decreases. The affected stream is told too: see [Events](#events).

## Reply Envelope

Responses have this shape:

```json
{"id":1,"ok":true,"data":{}}
{"id":2,"ok":false,"error":"unknown surface 99"}
{"id":3,"ok":false,"error":"oversized_input: confirmed send payload is 1048577 bytes; the cap is 1048576 bytes (MAX_CONFIRMED_SEND_BYTES)","code":"oversized_input"}
```

`data` is present on success, `error` on failure, both omitted (`skip_serializing_if`) when absent. Bad JSON returns `ok:false` with no request id (`"id":null`). Since protocol 7, structured errors carry a machine-readable `code` field (issue #88); the `error` string keeps the `<code>: ` prefix so string-matching callers see the code too.

## Compatibility Promise

`PROTOCOL_VERSION` (currently **9**) increments on breaking wire changes; additive changes (new commands, new optional request fields, new reply keys, new event kinds) do not bump it. Protocol 9 (issue #242) cuts over `attach-surface` and `vt-state` replay streams to the pure-Rust `mux-vt` terminal engine so attaching TUI clients and daemons pin the same VT replay grammar. Prior additive extensions — the issue #213 control verbs (`ping`, `reload-config`, `set-window-title`, `clear-window-title`) and their `scroll-changed`/`config-reload-requested`/`window-title-requested` events, and issue #214's `respawn` verb — advertise support via `identify`'s `capabilities` record without bumping `PROTOCOL_VERSION`. Consumers pin by checking `identify`'s `protocol` field and gating optional features on the `capabilities` record rather than on version arithmetic. The golden wire-shape tests in `mux-core/tests/wire_contract.rs` pin the reply shape of the read-only command families so a shape cannot silently drift.

### Protocol Compatibility Matrix (`PROTOCOL_VERSION = 9`)

<!-- PROTOCOL_COMPAT_MATRIX_START -->
| Client \ Daemon | Protocol <= 8 (Legacy) | Protocol 9 (Current) | Protocol 9+ (1.x Additive) |
| --- | --- | --- | --- |
| **TUI Attach (`mtyx attach` / `attach-surface`)** | Refused (the v9 client pins protocol 9 so `attach-surface` / `resized` VT replay streams are produced and consumed by the pure-Rust `mux-vt` engine on both ends) | Supported | Supported (unknown event/reply fields ignored) |
| **CLI Read/Layout Verbs (`list-workspaces`, `read-screen`, `agent-read`, `layout-*`)** | Supported for shared verbs | Supported (`wire_contract.rs` pinned) | Supported (field-additive) |
| **Confirmed Input (`mtyx send`, default `--confirm`)** | Refused with `legacy_host_receipt_rejected` on pre-v7 daemons (`capabilities["input-ack"]` absent); supported on v7 | Supported (`capabilities["input-ack"] == true`) | Supported |
| **Unconfirmed Input (`mtyx send --no-confirm`, `write-bytes`)** | Supported | Supported | Supported |
| **Agent Factory Verbs (`agent-register`, `agent-prompt`, `wait-agent-status`)** | Unsupported on pre-v7 daemons; supported on v7 | Supported (`agent_register_shape`, `agent_prompt_shape_and_blocked_gate`) | Supported |
| **In-band agent status (OSC 7501, `report-agent` source `osc7501`)** | `agent-state-changed` events silently dropped (no `osc7501` source parser) | Supported (`capabilities["osc7501"] == true`, `osc7501_source_value_is_pinned_in_agent_and_workspace_payloads`) | Supported (additive capability) |
| **Spawn env (`run`.`env`, issue #211)** | ignored — spawns without injection | Supported (`run_env_shape_and_values_are_not_echoed`, `run_env_reaches_target_child_only`) | Supported (additive field) |
| **Fresh-output wait (`wait-for`.`new_only`, issue #212)** | ignored — scans the full screen, stale scrollback included; its reply lacks `new_only` | Supported (`test_r3_t2_wait_for_new_only_ignores_stale_scrollback`, `test_r3_t1_wait_for_new_only_matches_fresh_output`) | Supported (additive field) |
| **Control verbs (`ping`, `reload-config`, `set-window-title`, `clear-window-title`, `scroll-changed`)** | unknown command (verbs absent) | Supported (`ping_envelope_and_data_shape`, `reload_config_emits_reload_and_keeps_panes_and_agents_mid_session`, `scroll_surface_emits_scroll_changed_on_subscribe_stream`) | Supported (additive) |
| **Respawn verb (`respawn`)** | unknown command (verb absent) | Supported (`respawn_dead_pane_reruns_recorded_command_in_place`) | Supported (additive; `capabilities["respawn"]`) |
| **Notification listing (`list-notifications`)** | unknown command (verb absent) | Supported (`list_notifications_shape_and_filtering`) | Supported (additive; `capabilities["list-notifications"]`) |
| **Filtered subscribe (`subscribe`.`events`, `subscribe`.`surfaces`)** | ignored — streams all events unfiltered | Supported (`filtered_subscribe_events_surfaces_combined_and_unfiltered`, `filtered_subscribe_applies_to_durable_notification_replay`) | Supported (additive; `capabilities["filtered-subscribe"]`) |
<!-- PROTOCOL_COMPAT_MATRIX_END -->

## Command Contract

The full API contract lives in `mux/spec/` (`commands.md`, `events.md`); `report-agent`, `list-agents`, and the `agent-state-changed` event documented there as "proposed" are implemented as of this fork. `mux-core/src/server.rs` remains the source of truth for exactly what's live.

The socket command set (`Command` enum, `#[serde(tag="cmd", rename_all="kebab-case")]`) is:

```text
identify                 ping                          reload-config
send                     write-bytes (alias: answer)   read-screen
wait-for                 run                           vt-state
new-tab                  new-browser-tab               set-cell-pixels
browser-mouse            browser-wheel                 browser-key
browser-insert-text      browser-navigate              browser-back
browser-forward          browser-reload                browser-activate
new-workspace            new-remote-workspace          get-resolved-config
new-screen               split                         set-ratio
move-tab                 move-workspace                set-default-colors
close-surface            close-pane                    close-screen
close-workspace          rename-pane                   rename-surface
rename-screen            rename-workspace              set-workspace-color
set-status               workspace-color               trigger-flash
resize-surface           focus-pane                    zoom-pane
select-tab               select-screen                 select-workspace
subscribe                notify-ack                    list-notifications
attach-surface           scroll-surface                report-agent
list-agents              detect-agent                  detect-agents
agent-pattern-add        agent-pattern-list            agent-pattern-remove
pane-worktree-create     pane-worktree-list            pane-worktree-remove
agent-read               agent-send                    agent-prompt
agent-register           wait-agent-status             wait-ready
rename-session           layout-export                 layout-export-all
layout-apply             set-window-title              clear-window-title
respawn
```

Notes on the mapping between CLI verbs and socket commands:

- `answer` is a serde alias of `write-bytes`: the CLI maps a friendly key name
  (`down`, `up`, `enter`, `esc`, `ctrl-c`, `1`–`9`) to the raw bytes and sends
  a base64 `write-bytes` request. On the wire there is no separate `answer`
  command.
- The CLI verbs `list-sessions`, `kill-session`, `kill-stale` (alias `gc`),
  and `screenshot` are client-side operations (they inspect the runtime
  directory / render locally) — they issue no dedicated socket command of
  the same name. `kill-stale --dry-run` is a read-only preview of the same
  reap: it reports the stale `.sock`/`.pid` pairs and unlinks nothing.
- `mtyx agent <start|prompt|wait|read|list>` is a CLI-only noun rewritten
  onto flat verbs before dispatch (the `agent-pattern` pattern): `agent
  start` composes `new-tab` + `agent-register` in one CLI flow, `agent
  list` joins `list-agents` with `list-workspaces` (client-side), and
  `agent prompt`/`wait`/`read` map to `agent-prompt`/`wait-agent-status`/
  `agent-read`. The noun defaults `agent wait --status blocked --timeout
  60000` when the flags are omitted.
- `theme list`, `agents`, `plugin`, `ssh`, `machine`, `completions`, and the
  agent-integration subcommands (`claude`, `codex`, `pi`, `aider`, `grok`,
  `antigravity`, `opencode`) are CLI-only special cases, not socket commands.

`move-tab` moves a surface to a target pane and insertion index. It supports same-pane reorder and cross-pane moves.

```json
{"id":10,"cmd":"move-tab","surface":4,"pane":2,"index":0}
```

`move-workspace` moves a workspace to an insertion index.

```json
{"id":11,"cmd":"move-workspace","workspace":3,"index":0}
```

### run — spawn with per-child env (issue #211)

`run` spawns a child process into a new workspace (`new_workspace: true`) or
an existing pane (`pane`), with a verbatim `argv` (or a shell `command`
string — exactly one of the two). Since issue #211 it also accepts an
optional `env` object mapping environment variable name → value:

```json
{"id":20,"cmd":"run","argv":["sh","-c","echo $FOO"],"env":{"FOO":"bar"},"new_workspace":true}
```

- Request fields: `argv` *xor* `command`; optional `env` (string → string);
  `pane` *xor* `new_workspace`; `cwd`, `name`, `cols` + `rows`.
- Reply is exactly `{"surface","pane","screen","workspace"}` — unchanged
  by the additive field.
- The `env` values are **never echoed** in the reply, in events, or in
  error text.
- The variables reach **only that child**. Sibling panes spawned later,
  other surfaces, and the daemon process itself do not receive them.
- The CLI merges its `--env K=V,K2=V2` flags and its `--env-file <path>`
  **client-side** into this one object (`--env` overrides `--env-file`;
  within one source the later entry wins). The daemon never sees a file
  path, so the file is resolved where `mtyx` runs, not where the daemon
  runs.
- `agent start` maps its own `--env` / `--env-file` onto `new-tab.env`, the
  same object shape.
- Compatibility: a legacy daemon (protocol ≤ 7) ignores the unknown
  `run.env` (serde default, no `deny_unknown_fields`) and spawns **without**
  the injection — additive, so `PROTOCOL_VERSION` does not change.

The shape is pinned by `run_env_shape_and_values_are_not_echoed`,
`run_env_reaches_target_child_only`, and
`run_without_env_reply_shape_is_unchanged` in
`mux-core/tests/wire_contract.rs`.

### Control verbs: ping, reload-config, window-title (issue #213)

Four additive verbs ported from upstream's control-verb batch. None changes
existing request/reply shapes; there is no `PROTOCOL_VERSION` bump and the
`identify` capability keys `reload-config`, `window-title` and
`scroll-changed` advertise them.

`ping` is a cheap liveness probe. Unlike `identify` it returns no session
metadata:

```json
{"id":2,"cmd":"ping"}
{"id":2,"ok":true,"data":{"ok":true,"version":"0.17.2","protocol":9}}
```

`reload-config` asks attached TUI frontends to re-read the mux config from
the same source as startup (`MTYX_MUX_CONFIG`, then the platform config
path) and redraw. It is safe mid-session: panes, PTYs and agent records are
untouched. Headless servers acknowledge and report the path they would
load:

```json
{"id":3,"cmd":"reload-config"}
{"id":3,"ok":true,"data":{"reloaded":true,"path":"/home/me/.config/mattyx/mux.toml"}}
```

`set-window-title` / `clear-window-title` ask attached TUI frontends to
write OSC 0 and OSC 2 sequences to their controlling stdout (display-only;
C0 controls in `title` are sanitised to spaces). Both reply `{}`:

```json
{"id":4,"cmd":"set-window-title","title":"hello"}
{"id":4,"ok":true,"data":{}}
{"id":5,"cmd":"clear-window-title"}
{"id":5,"ok":true,"data":{}}
```

Emitting events on `subscribe` streams: `reload-config` emits
`config-reload-requested`, the title verbs emit
`window-title-requested` (empty `title` clears), and every settled PTY
viewport move (user scrolling, `scroll-surface`, input snapping to the live
bottom, PTY output that changes the position) emits `scroll-changed` with
`{surface, offset, at_bottom}`. `scroll-changed` is delivered on
`subscribe` streams only — mtyx has no per-surface attach forwarder.

The reply shapes are pinned by `ping_envelope_and_data_shape`,
`reload_config_envelope_and_data_shape`,
`window_title_commands_return_empty_and_emit_requests`,
`reload_config_emits_reload_and_keeps_panes_and_agents_mid_session` and
`scroll_surface_emits_scroll_changed_on_subscribe_stream` in
`mux-core/tests/wire_contract.rs`.

### respawn (issue #214)

`respawn` re-runs a dead pane's recorded command in place: a fresh child
starts in the same pane id and the same tab slot. Death is the zombie-aware
`is_alive(child_pid)` probe, so a pane whose child exited while descendants
still hold the pty open stays in the tree and is respawnable (a cleanly
exited pane is reaped and is simply `unknown pane`). The fresh surface
replays the argv the pane recorded at spawn (the same per-pane recording
`layout-export` uses), inherits the tab name, and re-seeds any registered
agent name at Hook authority with its state reset to `unknown` until hooks
re-report. A live pane is refused with the structured `pane_alive` code
unless `force` is set (tmux `respawn-pane -k` semantics):

```json
{"id":6,"cmd":"respawn","pane":2}
{"id":6,"ok":true,"data":{"surface":9,"pane":2}}
{"id":7,"cmd":"respawn","pane":3}
{"id":7,"ok":false,"error":"pane_alive: pane 3 is alive (surface 5); pass --force to kill and re-run it","code":"pane_alive"}
```

The reply shape is pinned by
`respawn_dead_pane_reruns_recorded_command_in_place`,
`respawn_dead_pane_keeps_agent_name_and_resets_state` and
`respawn_refuses_live_pane_without_force` in
`mux-core/tests/wire_contract.rs`.

### Read-only command shapes (pinned by golden tests)

The reply shapes below are pinned by `mux-core/tests/wire_contract.rs`:

```json
{"id":1,"cmd":"list-workspaces"}
{"id":1,"ok":true,"data":{"workspaces":[{"id":1,"name":"main","active":true,"screens":[...],"color":null,"icon":null,"short_id":"000001"}, ...]}}

{"id":2,"cmd":"get-resolved-config"}
{"id":2,"ok":true,"data":{ ...resolved presentation chrome (theme/tabs/sidebar/keys), or {} when unset... }}

{"id":3,"cmd":"list-agents"}
{"id":3,"ok":true,"data":{"agents":[{"surface":3,"state":"blocked","source":"hook","session":"abc123","updated_at_ms":1710000000000}, ...]}}

{"id":4,"cmd":"agent-pattern-list"}
{"id":4,"ok":true,"data":{"patterns":[...]}}

{"id":5,"cmd":"pane-worktree-list","pane":2}
{"id":5,"ok":true,"data":{"worktrees":[...]}}

{"id":6,"cmd":"layout-export","workspace":"main"}
{"id":6,"ok":true,"data":{ ...layout document for the workspace... }}

{"id":7,"cmd":"read-screen","surface":1}
{"id":7,"ok":true,"data":{"text":"..."}}

{"id":8,"cmd":"notify-ack","client":"my-client","surface":3}
{"id":8,"ok":true,"data":{"client":"my-client","acked":[{"surface":3,"notification_id":12}],"unread":0}}

{"id":9,"cmd":"list-notifications","client":"my-client","surface":3,"unread_only":true}
{"id":9,"ok":true,"data":{"notifications":[{"id":12,"surface":3,"title":"Build failed","body":"...","timestamp_ms":1710000000000,"unread":true}]}}
```

Note the asymmetry: `read-screen` returns only `{"text": ...}`; `agent-read`
returns `{"surface": ..., "text": ...}`.

### wait-for

`wait-for` blocks until a regex matches a PTY surface's plain-text screen — the viewport PLUS every scrollback row still retained — or `timeout_ms` elapses (`0` is a single immediate check). A match replies `{"matched": true, "text": <the searched text>, "elapsed_ms": N}`; a timeout is the error `timeout waiting for pattern` (CLI exit 1); a bad regex fails with `bad regex: ...`.

```json
{"id":10,"cmd":"wait-for","surface":1,"pattern":"ready> $","timeout_ms":5000}
{"id":10,"ok":true,"data":{"matched":true,"text":"...","elapsed_ms":143}}
```

**`new_only` (issue #212, additive).** On a long-lived pane the default scan matches a previous turn's output the instant the verb starts — the stale-scrollback trap. `"new_only": true` (CLI `--new-only`) ignores everything on screen when the call begins and matches only output produced after it: the daemon snapshots the full screen before its first poll and, on every poll, searches the suffix starting at the first row that differs from that snapshot (`mux-core/src/screen_baseline.rs`). Rows that predate the call are never matched; a row rewritten in place (the prompt line the shell echoes a typed command onto, a full-screen app's repaint) is new output from that row down. Scrollback eviction during the wait (`mux-vt` evicts oldest rows from the top once its `max_scrollback` line cap is full) is re-aligned by content, so it never drags stale rows into the scope; anything else that rewrites history (a resize that reflows, a terminal reset, an alternate-screen switch) falls back to the full-screen scan for the rest of the wait. The reply then carries the searched scope in `text` plus the additive key `new_only`:

```json
{"id":11,"cmd":"wait-for","surface":1,"pattern":"BUILD OK","timeout_ms":30000,"new_only":true}
{"id":11,"ok":true,"data":{"matched":true,"text":"$ make\nBUILD OK\n$","elapsed_ms":4211,"new_only":true}}
```

Compatibility: the field is serde-defaulted, so a pre-#212 payload (no `new_only`, or `false`) gets the unchanged full-screen scan and the unchanged reply keys (`matched`, `text`, `elapsed_ms`). A pre-#212 daemon ignores the unknown field and runs that full-screen scan, so its reply lacks `new_only` — a client that asked for `new_only` can detect the downgrade from the reply. `timeout_ms: 0` with `new_only` can only match output that lands between the snapshot and the single check, i.e. it is a "nothing new yet" probe.

### wait-ready

`wait-ready` (issue #85) blocks until a surface is *ready* — its screen shows a recognised prompt (or an agent) AND its PTY has a running process-tree child — or `timeout_ms` elapses (default and cap are server-side constants). Read-only observation: it never writes to the pane or mutates mux state. The reply is always `ok:true`; a timeout is a payload with `"ready": false`, NOT an error:

```json
{"id":9,"cmd":"wait-ready","surface":1,"timeout_ms":5000}
{"id":9,"ok":true,"data":{"ready":true,"surface":1,"prompt_seen":true,"child":{"pid":1234,"comm":"fish"},"elapsed_ms":820}}
```

The CLI maps `ready:false` to a nonzero exit.

### agent-read and the busy guard

`agent-read` reads a pane addressed by agent name or surface id. `source` is one of `visible` (default: viewport rows only), `recent` (a bottom-anchored window including scrollback), or `recent-unwrapped` (the recent window with soft line-wraps re-joined). `lines` tails the last N lines (default 40).

**Busy guard:** when the target's effective agent state (see [Agent State](#agent-state)) is `working`, `agent-read` refuses with the structured error code `agent_not_idle` rather than returning a mid-turn snapshot. Passing `"force": true` (CLI: `--force`) bypasses the guard. Only `working` gates; `blocked`, `idle`, `done`, and unreported surfaces read normally.

```json
{"id":12,"cmd":"agent-read","target":"claude","source":"recent","lines":80}
{"id":12,"ok":false,"error":"agent_not_idle: surface 3 has an agent mid-turn ...; pass --force to read anyway.","code":"agent_not_idle"}
```

**Alternate-screen boundary:** when the target app uses the VT alternate screen (full-screen agent UIs), `recent`/`recent-unwrapped` return the same visible viewport as `visible` — `mux-vt` creates the alternate screen buffer with zero scrollback history (`history_size == 0`), matching standard VT alternate-screen semantics, and exposes the active screen buffer only.

### Named agents: `agent-register` and `agent-prompt`

`agent-register` binds a unique agent NAME to a surface at HOOK authority — the registration primitive behind `mtyx agent start <name> ... -- <argv>` (which composes `new-tab --exec` + `agent-register` in one CLI flow). Names are the addressing key for the name-addressed verbs (`agent-read`, `agent-send`, `agent-prompt`, `wait-agent-status`).

Why hook authority and not a plain socket-source `report-agent --agent <name>` after the spawn: the report authority ladder is Detected < Socket < Hook, and a fast-starting agent's first HOOK report can land before the registration. A socket report is then rejected (`source >= existing.source` fails), and the name is never stored. Registering at hook authority closes that window; later hook reports — which never carry `agent` — keep the established name (reports omitting `agent` preserve it), so the registration survives the pane's lifetime. An existing report's state/session/message are preserved (a hook that already fired is not clobbered); a fresh pane starts at `unknown`.

```json
{"id":70,"cmd":"agent-register","surface":3,"agent":"demo"}
{"id":70,"ok":true,"data":{"surface":3,"state":"unknown","source":"hook","session":null,"agent":"demo","message":null,"updated_at_ms":1710000000000,"state_seq":1}}
```

Errors (both stable `code`s): a name already registered to ANOTHER surface fails with `agent_name_taken` (names must be unique per session — duplicates would make name targets ambiguous); an empty or all-digit name fails with `agent_name_invalid` (an all-digit name would be ambiguous with a surface id in `resolve_agent_target`). Re-registering the same name on the same surface is idempotent (no `state_seq` bump, so `--require-transition` waits cannot be satisfied by it).

`agent-prompt` types text + a literal CR into the pane addressed by agent name or surface id — the `mtyx agent prompt` primitive. It carries the SAME blocked-send gate as `send`: when the target's effective state is `blocked`, the write is refused with the structured `agent_blocked` error and nothing is written, unless `"force": true` (CLI: `--force`). It is deliberately NOT `agent-send`, which is the un-gated, no-CR raw hatch. Text is written verbatim (the target is an agent REPL, not a shell line editor).

```json
{"id":71,"cmd":"agent-prompt","target":"demo","text":"run the tests"}
{"id":71,"ok":true,"data":{"surface":3}}

{"id":72,"cmd":"agent-prompt","target":"demo","text":"run the tests"}
{"id":72,"ok":false,"error":"agent_blocked: surface 3 is blocked by an agent approval/dialog ...; pass --force to send anyway.","code":"agent_blocked"}
```

The reply shapes of both commands are pinned by golden tests in `mux-core/tests/wire_contract.rs` (`agent_register_shape`, `agent_prompt_shape_and_blocked_gate`).

## Events

`subscribe` starts event streaming:

```json
{"id":20,"cmd":"subscribe"}
{"id":21,"cmd":"subscribe","client":"my-client"}
{"id":22,"cmd":"subscribe","client":"my-client","events":["agent-state-changed","notification"],"surfaces":[3,4]}
```

Response data is `{}`. Future event lines may interleave with responses.

The optional `client` string selects the durable-notification replay set (see [Durable Notifications](#durable-notifications-and-notify-ack)): on subscribe, the server first replays that client's unread durable notifications (oldest first) as `notification` events on the same line stream, strictly before any live event. Omitting `client` disables replay.

The optional `events` (`array<string>`) and `surfaces` (`array<SurfaceId>`) fields filter the subscription server-side (advertised by `capabilities["filtered-subscribe"] == true`):

- When `events` is present, only events whose `"event"` string is in `events` are sent.
- When `surfaces` is present, only events belonging to a surface in `surfaces` (i.e. carrying a numeric `"surface"` field whose value is in `surfaces`) are sent; non-surface events and `flash` events with `"surface": null` are omitted.
- When both `events` and `surfaces` are present, both predicates must match (logical AND).
- When both are omitted, the stream is unfiltered (unchanged pre-existing behaviour).
- The same filter applies to the initial durable-notification replay for `client` (replayed lines have `"event": "notification"` and `"surface": <id>`).

Live subscribed event lines are flat objects keyed by `"event"`:

```json
{"event":"surface-output","surface":4}
{"event":"surface-resized","surface":4,"cols":120,"rows":40}
{"event":"surface-exited","surface":4}
{"event":"title-changed","surface":4}
{"event":"bell","surface":4}
{"event":"flash","workspace":3,"surface":4}
{"event":"status","message":"..."}
{"event":"tree-changed"}
{"event":"empty"}
{"event":"agent-state-changed","surface":1,"previous":null,"state":"working","source":"hook","session":"abc123","agent":"claude","message":null,"updated_at_ms":1710000000000,"state_seq":7}
{"event":"agent-state-changed","surface":2,"previous":"working","state":"done","source":"osc7501","session":null,"agent":"my-agent","message":null,"updated_at_ms":1710000000000,"state_seq":9}
{"event":"osc-notification","surface":3,"title":"","body":"Build failed"}
{"event":"clipboard-store","surface":3,"text":"copied text"}
{"event":"notification","surface":3,"id":12,"title":"Build failed","body":"...","timestamp_ms":1710000000000}
{"event":"config-reload-requested"}
{"event":"window-title-requested","title":"hello"}
{"event":"scroll-changed","surface":1,"offset":12,"at_bottom":false}
```

`surface-resized` reports the final clamped cell size and is emitted only when the surface size actually changes. `notification` is a durable record (issue #92) — see below; the same shape is used for subscribe-time replay and live delivery, so a client has one parse path. Since issue #213, `config-reload-requested`, `window-title-requested` and `scroll-changed` are subscribe-stream-only events: `config-reload-requested` is emitted by `reload-config`, `window-title-requested` by `set-window-title`/`clear-window-title` (an empty `title` clears), and `scroll-changed` whenever a PTY surface's viewport position changes (`offset` is the scrollbar row offset, `at_bottom` is true when pinned to the live bottom).

**Slow subscribers (issue #195).** Each `subscribe` stream has a bounded queue (4096 events). A client that stops reading long enough overflows it; the daemon never blocks the emitter on a slow client, so the surplus is dropped for that stream only — other subscribers are unaffected. The loss is not silent: once the stream drains enough for one more event, the daemon delivers a one-shot `status` event first, `subscriber queue overflow: N events dropped; state may be stale, re-sync (list-workspaces)`, where `N` counts only what was dropped since that stream was last told. A client that tracks state (tree, titles, agent state) should treat this message as a re-sync trigger; the mux-wide total is in `identify`'s `dropped_events`.

## Durable Notifications and notify-ack

Durable notifications (`notification` events, issue #92) are recorded server-side per surface with a monotonically increasing `id`. Read state is tracked PER CLIENT STRING: each `client` (default `""`) has a high-water mark, and `notify-ack` advances it:

```json
{"id":22,"cmd":"notify-ack","client":"my-client","surface":3,"notification_id":12}
{"id":22,"ok":true,"data":{"client":"my-client","acked":[{"surface":3,"notification_id":12}],"unread":0}}
```

Both `surface` and `notification_id` are optional — omitting them acks everything outstanding for that client. The reply echoes the client, lists the records actually acked (`acked`, possibly empty, so "acked N" is distinguishable from "nothing to ack" without a second round-trip), and reports the remaining `unread` count. A second `subscribe` with the same `client` after `notify-ack` replays nothing.

`list-notifications` (advertised by `capabilities["list-notifications"] == true`) reads the stored durable notifications without modifying read state:

```json
{"id":23,"cmd":"list-notifications","client":"my-client","surface":3,"unread_only":false}
{"id":23,"ok":true,"data":{"notifications":[{"id":12,"surface":3,"title":"Build failed","body":"...","timestamp_ms":1710000000000,"unread":false}]}}
```

All request fields are optional: `client` defaults to `""` (matching `notify-ack`), `surface` restricts the result to one surface when present, and `unread_only` (default `false`) keeps only records with `id > last_read` for that client. Records are returned ordered by `id` ascending, each carrying an `unread` boolean computed against the client's high-water mark for that record's surface.

Records and read marks belong to a surface, and a surface's are dropped when it closes — through `close-surface`, `close-pane`, `close-screen`, `close-workspace`, its child exiting, or the session shutting down (issue #217). A `subscribe` after the close replays nothing for that surface and `notify-ack` never lists its rows. The same holds for its `agent-register` name: the registration goes with the surface, so the name can be registered on a new pane at once instead of being refused `agent_name_taken`.

## Attach Surface

`attach-surface` streams a PTY surface. Browser surfaces return `browser panes are not supported over attach yet`.

```json
{"id":30,"cmd":"attach-surface","surface":4}
```

The server first sends:

```json
{"event":"vt-state","surface":4,"cols":120,"rows":40,"data":"<base64-vt-replay>"}
```

Then it sends ordered stream frames:

```json
{"event":"output","surface":4,"data":"<base64-pty-bytes>"}
{"event":"resized","surface":4,"cols":132,"rows":43,"data":"<base64-vt-replay>"}
```

The `resized` attach frame carries the new cell size and a fresh VT replay captured at that size. It is delivered in the same attach stream as output frames, so a client can reset its local terminal, apply the replay, and continue consuming later output in order.

When the stream ends, it sends:

```json
{"event":"detached","surface":4}
```

## Client Compatibility

The remote TUI requires protocol v9. It refuses servers reporting any other protocol version because `attach-surface`/`vt-state` replay streams were cut over to the pure-Rust `mux-vt` engine and heuristic agent-state reports must parse identically on both ends (`session/remote.rs`); attach streams also need resize markers carrying replay data (v6) and the v7 `identify` capabilities record (issue #88).

Attach clients mirror PTY surfaces locally. On first render, a client can resize the server surface before requesting `attach-surface`, so the initial VT replay is captured at the visible geometry.

When several attach clients render the same surface at different sizes, sizing follows latest local interaction. A client reasserts its visible sizes after key input, mouse input, paste, focus gained, or terminal resize. Mux-driven redraws update local mirrors from `surface-resized` without reasserting an idle client's viewport.

## Confirmed Input (Receipted Send)

Protocol 7 (issue #88) adds a confirmed mode to `send`: `"confirm": true` (plus optional `"timeout_ms"`, default 5000, cap 60000) returns success only after the daemon OBSERVES the input consumed — the practical receipt is: bytes written to the PTY AND the surface echoed/advanced (the pty reader thread applied output), or the child exited, within the timeout. This is a documented heuristic receipt, not a byte-exact consumption proof.

```json
{"id":40,"cmd":"send","surface":4,"text":"cargo test\n","confirm":true,"timeout_ms":10000}
{"id":40,"ok":true,"data":{"confirmed":true}}
```

Ordering: confirmed sends serialize per-surface on a FIFO ticket, so concurrent confirmed sends to one surface resolve in submission order. Unconfirmed send (absent/false `confirm`) is unchanged fire-and-forget and bypasses the queue.

Bounds and errors:

- Confirmed payloads above 1 MiB (`MAX_CONFIRMED_SEND_BYTES`) are rejected up front with `oversized_input` rather than applying receipt backpressure to an unbounded write.
- A receipt that never arrives fails with `input_ack_timeout` (the bytes were written; delivery is unproven, not failed).
- A client requesting confirmed send against a daemon whose `identify` lacks `input-ack` (protocol <= 6) must refuse with `legacy_host_receipt_rejected` — never silently downgrade. The bundled CLI does this pre-flight automatically; `mtyx send` is confirmed BY DEFAULT, and `--no-confirm` preserves fire-and-forget.

`send` is also gated on agent state: when the target's effective agent state is `blocked` (an agent approval/dialog is up), `send` fails with the structured `agent_blocked` error and nothing is written to the PTY, unless `"force": true` (CLI: `--force`) is passed.

## Browser Limitations

Browser surfaces appear in `list-workspaces` as `kind: "browser"` with `browser_source: "external"` or `"launched"`. PTY and VT commands against browser surfaces return errors. `attach-surface` does not stream browser pixels as of protocol v6, and the remote TUI shows a placeholder for browser panes.

## Working Directory

Each PTY tab in `list-workspaces` carries `cwd`: the shell's live OSC 7 report when available, otherwise the directory the surface was spawned in. It is `null` for browser surfaces and for PTY surfaces spawned without a resolvable home directory.

## Agent State

`report-agent` records coding-agent lifecycle state for a PTY surface (full contract in `spec/commands.md`); every PTY tab in `list-workspaces` also carries `agent_state` (`null` until something reports for that surface). A hook script (see the Claude Code hook layer) is the intended source, but any client can report:

```json
{"id":50,"cmd":"report-agent","surface":1,"state":"working","source":"hook","session":"abc123"}
{"id":50,"ok":true,"data":{"surface":1,"state":"working","source":"hook","session":"abc123","updated_at_ms":1710000000000}}
```

`state` is one of `working`, `blocked`, `idle`, `done`, `unknown`. `source` is `heuristic`, `detected`, `socket`, `hook`, or `osc7501`, lowest to highest authority: a hook report always applies over `socket`/`detected`/`heuristic`; a socket report is rejected while the current source is a hook report (so an ad hoc `report-agent` call from a script can't clobber a live hook integration); a `detected` report — mux-core watching the surface's own output, currently just OSC desktop notifications, see [Desktop Notifications](#desktop-notifications) below — is rejected while the current source is `socket` or `hook`; a `heuristic` report (protocol 8, issue #140) — the zero-config screen-marker classifier behind `detect-agent` and the daemon's background poller — is rejected while any of the other tiers is current; and `osc7501` (protocol 8, issue #176) — mux-core watching the surface's own raw PTY output for the in-band OSC 7501 sequence, see [In-band agent status](#in-band-agent-status-osc-7501) — is the highest tier, rejected only by another `osc7501` report. Hooks (and explicit reports generally) always win over heuristics. Every PTY tab in `list-workspaces` also carries `agent_source` (protocol 8): the applied report's tier, `null` alongside `agent_state` when nothing has reported, so frontends can render hook-grade, in-band, and heuristic-grade state differently. Subscribers see accepted reports as `agent-state-changed`:

```json
{"event":"agent-state-changed","surface":1,"previous":null,"state":"working","source":"hook","session":"abc123","agent":"claude","message":null,"updated_at_ms":1710000000000,"state_seq":7}
```

`agent` (reporter-supplied agent name), `message` (optional free-text), and `state_seq` (per-surface monotonic sequence, used by `wait-agent-status --require-transition` to distinguish a fresh transition from a cached state) round out the record.

`list-agents` returns current records, optionally filtered:

```json
{"id":51,"cmd":"list-agents","state":"blocked"}
{"id":51,"ok":true,"data":{"agents":[{"surface":3,"state":"blocked","source":"hook","session":"abc123","updated_at_ms":1710000000000}]}}
```

The effective agent state used by the `send`/`agent-read` gates is: the latest explicit report (socket/hook/detected/osc7501, by the authority ladder above) if any, otherwise a fresh classification of the screen contents by the built-in agent detector (`detect-agent`/`detect-agents`/`agent-pattern-*` manage the pattern table).

### In-band agent status (OSC 7501)

Protocol 8 (issue #176, additive) adds a third agent-state source: an agent can report its own state by writing the OSC 7501 escape sequence to its PTY. mux-core scans the raw bytes of every PTY read in Rust — no hook install and no configuration — so a bare pane running a 7501-speaking agent shows state on its own:

```text
ESC ] 7501 ; state=working:app=my-agent ESC \
ESC ] 7501 ; state=waiting BEL
```

Supported `state` values map as `working` → `working`, `waiting` → `blocked`, and `done` → `done`. Both terminators are accepted — ST (`ESC \`) and BEL — and a sequence split across PTY read boundaries is reassembled. `app=<name>` becomes the report's `agent` name; an absent `app` keeps the pane's established name, exactly like any other report that omits `agent`. Malformed payloads and unknown state names are ignored without changing pane state.

`osc7501` is the highest authority tier: an active `working`/`blocked` report rejects every lower tier (`hook`, `socket`, `detected`, `heuristic`). A terminal `done` report remains observable as `done`/`osc7501`, but it releases that authority — a newer lower-tier report is then accepted, replaces the stale terminal report, and advances `state_seq`; a fresh active `osc7501` report re-arms the highest authority. Identical `osc7501` reports are **not** deduplicated: each applied report advances `state_seq` and emits `agent-state-changed`.

The additive `identify` capability `capabilities["osc7501"]` advertises support without a protocol bump. An older remote binary lacking the `osc7501` source parser silently drops `agent-state-changed` events whose `source` is `osc7501` (its event parser requires a parseable source), which is exactly why the capability exists — a peer discovers support without version arithmetic.

## Desktop Notifications

mux-core watches every PTY surface's raw output for an OSC 9, OSC 777 (rxvt), or kitty-protocol desktop notification via `mux_vt::OscParser` (a standalone pure-Rust streaming OSC parser recognizing all three formats, including base64-encoded and multi-chunk Kitty OSC 99 payloads). Detection needs no configuration — any program in the pane can trigger it just by writing the sequence, e.g. `printf '\033]9;Build failed\007'`.

Each detected notification does two things: emits `report-agent` with `state: "blocked"`, `source: "detected"` (see Agent State above), and broadcasts an `osc-notification` event to subscribers:

```json
{"event":"osc-notification","surface":3,"title":"","body":"Build failed"}
```

The bundled TUI forwards this to the host desktop via `notify-send`. There is no socket command to trigger this deliberately — it is purely a detector on real pty output — see `spec/events.md` for the full event contract and how this differs from the still-unimplemented `notify`/notification-inbox proposal elsewhere in `spec/`.

## Remote Workspaces

`new-remote-workspace` creates a workspace whose tab is a `mtyxd-remote` session over SSH instead of a local shell (see `getting-started.md`'s "Remote (SSH) workspaces" and `remote_pty.rs`'s module doc for the transport). Building/caching the daemon binary for the remote's OS/arch is the caller's job — the bundled `mtyx ssh <host>` CLI command does it and is the intended way to use this, not calling the socket command directly:

```json
{"id":60,"cmd":"new-remote-workspace","host":"myhost","slot":"mtyx","session_id":"mtyx-...","local_binary_path":"/home/me/.cache/mattyx/mtyxd-remote-linux-amd64","name":"work"}
{"id":60,"ok":true,"data":{"surface":7}}
```

`slot` groups sessions under one persistent remote daemon per host; reuse the same slot for multiple sessions on the same host. `session_id` decides fresh-vs-reattach: a new one starts a new remote shell, an existing one (e.g. from a prior run's persisted snapshot) reattaches to it, replaying scrollback. Closing the resulting surface (`close-surface`/`close-pane`/quitting the tab) detaches rather than killing the remote shell — see `getting-started.md` for how that interacts with session persistence, and for how to actually terminate a stale remote session (no socket command does that today).
