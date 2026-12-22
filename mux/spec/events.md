# Event Contract

This file specifies event lines emitted by protocol v5 and proposed protocol v6. Event lines are JSON objects with an `event` string and no response envelope.

Implemented event lines can appear on two stream types:

| Stream           | How to start             | Event names                                                                                                      |
| ---------------- | ------------------------ | ---------------------------------------------------------------------------------------------------------------- |
| Subscribe stream | `subscribe` command      | `tree-changed`, `surface-output`, `surface-resized`, `surface-exited`, `title-changed`, `bell`, `clipboard-store`, `flash`, `scroll-changed`, `config-reload-requested`, `window-title-requested`, `empty` |
| Attach stream v5 | `attach-surface` command | `vt-state`, `output`, `detached`                                                                                 |
| Attach stream v6 | `attach-surface` command | `vt-state`, `resized`, `output`, `detached`                                                                      |

Events and command responses share one JSON-lines connection. Clients must route lines by checking for `event`. If `event` is absent, the line is a command response and should be matched by `id`.

## Ordering Guarantees

The socket writes each response or event as one complete JSON line. Lines are not interleaved at the byte level.

For a single subscription, events are delivered in the order the mux broadcasts them. The server does not create a total order across unrelated producer threads beyond the order in which events enter the mux broadcaster.

That order has one documented gap. Each subscription is backed by a bounded queue (4096 events) and the broadcaster never blocks on a slow subscriber: a client that stops reading its stream long enough overflows the queue, and the surplus is dropped for that stream only (other subscribers are unaffected). Since issue #195 the drop is not silent: the first time the stream has room again, the server queues a one-shot `status` event (`{"event":"status","message":"subscriber queue overflow: N events dropped; ..."}`, where `N` counts only what was dropped since that stream was last told) ahead of the next broadcast event, so a client learns of the gap before anything that came after it. A client that tracks state should re-sync (e.g. `list-workspaces`) on that message. The mux-wide drop total since daemon start is the `dropped_events` field of the `identify` reply (`commands.md`).

`subscribe` registers the event receiver before the command response is written. A client must not treat the `subscribe` response as an event-stream barrier.

`subscribe` does not send an initial tree snapshot. Clients that need the current tree must call `list-workspaces`, then subscribe, then reconcile any events that arrive between the two operations according to application needs.

`attach-surface` has a stronger ordering contract. The server takes the VT replay snapshot and registers the live output tap under the same terminal lock. The attach stream therefore has no gap and no duplicated bytes between the `vt-state` replay and subsequent `output` chunks. In v5, the `vt-state` event is sent before the `attach-surface` command response.

Protocol v6 attach streams are ordered as `vt-state -> (resized | output)* -> detached`. The v6 `resized` event carries a fresh replay, and attach clients must replace their mirror terminal from that replay before applying later `output` chunks. Clients that support only protocol 5 or older must refuse protocol v6 attach streams. The field name `replay` on the v6 `resized` event could not be verified against this branch's code.

When a surface exits, the mux removes it from the tree itself. Subscribe streams normally receive `tree-changed` and possibly `empty` before `surface-exited` for that surface. By the time `surface-exited` is observed, frontends should consider the surface reaped from authoritative tree state.

## Implemented Subscribe Events

### tree-changed

| Field  | Value          |
| ------ | -------------- |
| event  | `tree-changed` |
| status | implemented    |
| since  | protocol 5     |

Payload:

```text
object{event:"tree-changed"}
```

Meaning: The workspace, screen, pane, tab, active selection, names, split layout, or surface set changed. The event does not include the new tree. Clients should call `list-workspaces`.

Example:

```json
{ "event": "tree-changed" }
```

### surface-output

| Field  | Value            |
| ------ | ---------------- |
| event  | `surface-output` |
| status | implemented      |
| since  | protocol 5       |

Payload:

```text
object{event:"surface-output",surface:Id}
```

Meaning: A surface has new output or was marked dirty. For PTY surfaces, this is coalesced by the surface dirty flag and is not a byte stream. For browser surfaces, this can indicate a new frame or dirty state. Use `attach-surface` for byte-exact PTY streaming.

Example:

```json
{ "event": "surface-output", "surface": 1 }
```

### surface-resized

| Field  | Value             |
| ------ | ----------------- |
| event  | `surface-resized` |
| status | implemented       |
| since  | protocol 5        |

Payload:

```text
object{event:"surface-resized",surface:Id,cols:uint16,rows:uint16}
```

Meaning: A surface's final clamped cell size changed. A same-size `resize-surface` command returns success but emits no `surface-resized` event.

Example:

```json
{ "event": "surface-resized", "surface": 1, "cols": 120, "rows": 40 }
```

### surface-exited

| Field  | Value            |
| ------ | ---------------- |
| event  | `surface-exited` |
| status | implemented      |
| since  | protocol 5       |

Payload:

```text
object{event:"surface-exited",surface:Id}
```

Meaning: A PTY child exited or a browser surface was closed. The mux has already reaped the surface from the tree by the time this event is observed.

Example:

```json
{ "event": "surface-exited", "surface": 1 }
```

### title-changed

| Field  | Value           |
| ------ | --------------- |
| event  | `title-changed` |
| status | implemented     |
| since  | protocol 5      |

Payload:

```text
object{event:"title-changed",surface:Id}
```

Meaning: A surface title changed. The event does not include the new title. Clients should call `list-workspaces` to read the current tab title.

Example:

```json
{ "event": "title-changed", "surface": 1 }
```

### bell

| Field  | Value       |
| ------ | ----------- |
| event  | `bell`      |
| status | implemented |
| since  | protocol 5  |

Payload:

```text
object{event:"bell",surface:Id}
```

Meaning: A PTY surface emitted a terminal bell.

Example:

```json
{ "event": "bell", "surface": 1 }
```

### clipboard-store

| Field  | Value             |
| ------ | ----------------- |
| event  | `clipboard-store` |
| status | implemented       |
| since  | protocol 9        |

Payload:

```text
object{event:"clipboard-store",surface:Id,text:String}
```

Meaning: A PTY surface wrote text to the clipboard via OSC 52 (`\x1b]52;c;<b64>...`). Frontends may forward `text` to the host clipboard.

Example:

```json
{ "event": "clipboard-store", "surface": 1, "text": "hello" }
```

### flash

| Field  | Value       |
| ------ | ----------- |
| event  | `flash`     |
| status | implemented |
| since  | protocol 6  |

Payload:

```text
object{event:"flash",workspace:WorkspaceId,surface:Id|null}
```

Meaning: A manual flash was triggered for a workspace via the
`trigger-flash` command, for frontends to render a transient visual
pulse. `surface` is advisory context about which surface triggered it,
if any -- not validated against the workspace.

Example:

```json
{ "event": "flash", "workspace": 4, "surface": 9 }
```

### scroll-changed

| Field  | Value                             |
| ------ | --------------------------------- |
| event  | `scroll-changed`                  |
| status | implemented                       |
| since  | protocol 8 (issue #213, additive) |

Payload:

```text
object{event:"scroll-changed",surface:Id,offset:uint64,at_bottom:boolean}
```

Meaning: A PTY surface viewport moved within its scrollback. Emitted after a settled viewport mutation from user scrolling, `scroll-surface`, input snapping the viewport to the live bottom, or PTY output that changes the viewport position. `offset` is the same row offset used by the scrollbar geometry; `at_bottom` is true when the viewport is pinned to the live bottom.

Delivered on `subscribe` streams only: mtyx has no per-surface attach event forwarder.

Example:

```json
{"event":"scroll-changed","surface":1,"offset":12,"at_bottom":false}
```

### config-reload-requested

| Field  | Value                             |
| ------ | --------------------------------- |
| event  | `config-reload-requested`         |
| status | implemented                       |
| since  | protocol 8 (issue #213, additive) |

Payload:

```text
object{event:"config-reload-requested"}
```

Meaning: Emitted by `reload-config` so attached TUI frontends can re-read local mux config and redraw.

Example:

```json
{"event":"config-reload-requested"}
```

### window-title-requested

| Field  | Value                             |
| ------ | --------------------------------- |
| event  | `window-title-requested`          |
| status | implemented                       |
| since  | protocol 8 (issue #213, additive) |

Payload:

```text
object{event:"window-title-requested",title:string}
```

Meaning: Emitted by `set-window-title` and `clear-window-title` so attached TUI frontends can write OSC 0/2 to their controlling stdout. An empty `title` clears the title.

Example:

```json
{"event":"window-title-requested","title":"hello"}
```

### empty

| Field  | Value       |
| ------ | ----------- |
| event  | `empty`     |
| status | implemented |
| since  | protocol 5  |

Payload:

```text
object{event:"empty"}
```

Meaning: Every workspace is gone. Remote clients also synthesize this event locally when the socket connection is lost.

Example:

```json
{ "event": "empty" }
```

## Implemented Attach Events

### vt-state

| Field  | Value       |
| ------ | ----------- |
| event  | `vt-state`  |
| status | implemented |
| since  | protocol 5  |

Payload:

```text
object{event:"vt-state",surface:Id,cols:uint16,rows:uint16,data:Base64}
```

Meaning: Initial VT replay for an attached PTY surface. Replaying `data` into a fresh `mux-vt` terminal with the supplied cell size reproduces current state.

Example:

```json
{
  "event": "vt-state",
  "surface": 1,
  "cols": 80,
  "rows": 24,
  "data": "G1s/bA=="
}
```

### output

| Field  | Value       |
| ------ | ----------- |
| event  | `output`    |
| status | implemented |
| since  | protocol 5  |

Payload:

```text
object{event:"output",surface:Id,data:Base64}
```

Meaning: Live PTY bytes applied after the `vt-state` snapshot. Chunks preserve byte order for the attached surface. Chunk boundaries are implementation details.

Example:

```json
{ "event": "output", "surface": 1, "data": "bHMNCg==" }
```

### resized

| Field  | Value                                   |
| ------ | --------------------------------------- |
| event  | `resized`                               |
| status | implemented in protocol 6 attach stream |
| since  | protocol 6                              |

Payload:

```text
object{event:"resized",surface:Id,cols:uint16,rows:uint16,replay:Base64}
```

Meaning: Protocol v6 attach-only event indicating that the authoritative surface size changed and the existing mirror must be replaced from the supplied replay. Clients must create a fresh terminal mirror at `cols` by `rows`, replay `replay`, then continue applying later `output` chunks. The `replay` field name could not be verified against this branch's `server.rs`.

Example:

```json
{
  "event": "resized",
  "surface": 1,
  "cols": 100,
  "rows": 30,
  "replay": "G1s/bA=="
}
```

### detached

| Field  | Value       |
| ------ | ----------- |
| event  | `detached`  |
| status | implemented |
| since  | protocol 5  |

Payload:

```text
object{event:"detached",surface:Id}
```

Meaning: The attach stream ended because the surface disappeared or its output tap stopped.

Example:

```json
{ "event": "detached", "surface": 1 }
```

## Proposed Events

### agent-state-changed

| Field  | Value                 |
| ------ | --------------------- |
| event  | `agent-state-changed` |
| status | implemented           |
| since  | protocol 6            |

Payload:

```text
object{
  event:"agent-state-changed",
  surface:Id,
  previous:"working"|"blocked"|"idle"|"done"|"unknown"|null,
  state:"working"|"blocked"|"idle"|"done"|"unknown",
  source:"heuristic"|"detected"|"socket"|"hook"|"osc7501",  // "heuristic" and "osc7501" since protocol 8 (issues #140, #176)
  session:string|null,
  agent:string|null,
  message:string|null,
  updated_at_ms:uint64
}
```

Meaning: The authoritative agent state for a surface changed. Hook-authority and socket reports override detection as described in `commands.md`; `heuristic` (protocol 8, issue #140's zero-config screen heuristics) is the lowest tier, and `osc7501` (protocol 8, issue #176's in-band OSC 7501 watcher reading the pane's own pty output) is the highest — an active `osc7501` `working`/`blocked` report rejects every lower tier, while a terminal `osc7501` `done` report releases its authority to a newer lower-tier report (see `commands.md`'s `report-agent` and `mux/docs/protocol.md`). `agent`/`message` are issue #75's report fields (the pane's agent name and the latest report's free-text message; `null` on older servers). A remote peer whose binary predates the `osc7501` source parser silently drops these events (its parser requires a parseable `source`); the additive `capabilities["osc7501"]` flag advertises support.

Example:

```json
{
  "event": "agent-state-changed",
  "surface": 1,
  "previous": "working",
  "state": "blocked",
  "source": "hook",
  "session": "abc",
  "agent": "worker-1",
  "message": "needs input",
  "updated_at_ms": 1710000000000
}
```

### osc-notification

| Field  | Value                                                |
| ------ | ---------------------------------------------------- |
| event  | `osc-notification`                                   |
| status | implemented                                          |
| since  | protocol 6 (this fork; not in the original proposal) |

Payload:

```text
object{
  event:"osc-notification",
  surface:Id,
  title:string,
  body:string
}
```

Meaning: the surface's pty output contained an OSC 9, OSC 777 (rxvt), or kitty-protocol desktop notification (`mux-core/src/notify.rs`, using `mux_vt::OscParser`). `title` is frequently empty (OSC 9 carries only a body). Every occurrence also triggers a `report-agent` call with `state: "blocked"`, `source: "detected"` — see `agent-state-changed` and `commands.md`'s `report-agent`.

This is a distinct, simpler mechanism from the `notify`/`notification`/`list-notifications` inbox proposed elsewhere in this spec (still unimplemented): it's a raw, ephemeral signal straight from a pane's own output, not a stored, dismissible record with an id and severity level. The bundled TUI forwards it to the desktop via `notify-send`.

Example:

```json
{
  "event": "osc-notification",
  "surface": 3,
  "title": "",
  "body": "Build failed"
}
```

### notification

| Field  | Value                             |
| ------ | --------------------------------- |
| event  | `notification`                    |
| status | implemented (durable OSC replay)  |
| since  | protocol 7 (issue #92, additive)  |

Payload:

```text
object{
  event:"notification",
  surface:Id,
  id:uint64,
  title:string,
  body:string,
  timestamp_ms:uint64
}
```

Meaning: A durable per-pane notification replayed on `subscribe` when `client` is supplied (oldest first by daemon-global monotonic `id`, strictly before live events). Stored records can also be queried on demand via `list-notifications` (advertised by `capabilities["list-notifications"] == true`) and marked read per client via `notify-ack`.

Example:

```json
{
  "event": "notification",
  "surface": 1,
  "id": 44,
  "title": "Build failed",
  "body": "api tests failed",
  "timestamp_ms": 1710000000000
}
```

## Subscribe Filters

Protocol 9 (additive, advertised by `capabilities["filtered-subscribe"] == true`) extends `subscribe` with optional server-side filters:

Params:

| Name       | JSON type       | Required/default | Constraints                                                  |
| ---------- | --------------- | ---------------- | ------------------------------------------------------------ |
| `events`   | `array<string>` | default all      | Event `"event"` names to include                             |
| `surfaces` | `array<Id>`     | default all      | Numeric surface IDs to include (surface-scoped events only)  |

Request:

```json
{
  "id": 1,
  "cmd": "subscribe",
  "client": "my-client",
  "events": ["bell", "agent-state-changed", "notification"],
  "surfaces": [1, 2]
}
```

- When `events` is set, only events whose JSON `"event"` string is in `events` are delivered.
- When `surfaces` is set, only events belonging to a surface in `surfaces` (numeric `"surface"` field matching an entry in `surfaces`) are delivered; non-surface events (`tree-changed`, `empty`, `status`, `config-reload-requested`, `window-title-requested`) and `flash` events with `"surface": null` are filtered out.
- When both `events` and `surfaces` are set, both predicates must match.
- When both are omitted, all events are delivered (preserving unfiltered behaviour).
- The same filter applies to the initial durable-notification replay when `client` is set.
