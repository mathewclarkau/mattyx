# CLI Reference & Native MCP Server

For the full control-socket verb table and exit-code contract, see
[`mux/spec/cli.md`](../spec/cli.md) and [`protocol.md`](protocol.md).

## Native MCP Server (`mtyx mcp`)

`mtyx mcp` runs a built-in Model Context Protocol (MCP) JSON-RPC 2.0 server over
newline-delimited stdin/stdout against a live `mtyx` session. It lets MCP-aware
clients (Claude Code, Codex, Cursor, Antigravity, custom orchestrators) inspect
workspaces, read terminal screens, wait on agent transitions, and orchestrate
agents without shelling out to CLI commands.

### Usage & Flags

```bash
mtyx mcp [--session <name> | --socket <path>] [--read-only]
```

| Flag | Description |
| --- | --- |
| `--session <name>` | Connect to the named `mtyx` session (`$XDG_RUNTIME_DIR/mtyx-<uid>/<name>.sock`, with legacy fallback). Mutually exclusive with `--socket`. |
| `--socket <path>` | Connect directly to an explicit control socket path. Mutually exclusive with `--session`. |
| `--read-only` | Expose only read-only tools. Write tools (`spawn_agent`, `prompt_agent`, `send_input`) are omitted from `tools/list` and rejected with a JSON-RPC error (`-32001`) if called. |
| `-h`, `--help` | Print usage and exit. |

When neither `--socket` nor `--session` is supplied, `mtyx mcp` checks
`$MTYX_MUX_SOCKET`, then the default `main` session, and finally falls back to
the newest live session discovered in the runtime directory. If no live session
is reachable, `mtyx mcp` writes a diagnostic to `stderr` and exits with code
`3` without writing anything to `stdout`.

**Transport notes:**
- Compatible with MCP protocol versions `2024-11-05` and `2025-03-26`.
- `stdout` is reserved exclusively for newline-delimited JSON-RPC 2.0 frames;
  all diagnostics go to `stderr`.
- Shuts down cleanly (including background mux subscriptions) on `stdin` EOF.

### Exposed Tools

| Tool | Mode | Description |
| --- | --- | --- |
| `list_workspaces` | Read-only | Returns the live session tree (workspaces, screens, panes, tabs, surfaces, worktrees, agent states) plus registered agents. |
| `read_screen` | Read-only | Reads plain-text screen/scrollback lines for a `surface` (optional `lines` tail and `source`: `visible`, `recent`, `recent-unwrapped`). |
| `read_agent` | Read-only | Calls `agent-read` by agent name or surface ID (`target`, optional `source`, `lines`, `force`). Honors the `agent_not_idle` busy guard unless `force: true`. |
| `wait_agent_status` | Read-only | Waits until `target` (or `surface`) reaches `status` or any state in `statuses` (`idle`, `working`, `blocked`, `done`, `unknown`), up to `timeout_ms` (optional `require_transition`). |
| `wait_for` | Read-only | Calls `wait-for` on `surface` matching regex `pattern` within `timeout_ms` (optional `new_only: true` to ignore prior scrollback). |
| `list_notifications` | Read-only | Calls `list-notifications` to fetch durable daemon notifications (optional `surface`, `unread_only`, `client`). |
| `spawn_agent` | Write | Spawns an agent in a new tab/pane or `workspace` (`name`, `cwd`, `argv` or `command`, optional `env`, `worktree_branch` via `pane-worktree-create`, `worktree_label`, `register_agent`). Hidden and rejected in `--read-only`. |
| `prompt_agent` | Write | Calls `agent-prompt` (`target`, `text`, optional `force`) to submit a prompt + CR. Respects the `agent_blocked` safety gate unless `force: true`. Hidden and rejected in `--read-only`. |
| `send_input` | Write | Sends `text` or base64 `bytes` to `surface` via `send` (`confirm: true` by default, optional `send_cr`, `shell`, `timeout_ms`, `force`). Respects the `agent_blocked` gate and input-ACK capability check. Hidden and rejected in `--read-only`. |

### Exposed Resources & Subscriptions

| Resource URI | MIME Type | Description |
| --- | --- | --- |
| `mtyx://session/<session>/tree` | `application/json` | Live session/workspace/screen/pane/tab/surface hierarchy and agent states. |
| `mtyx://surface/<id>/screen` | `text/plain` | Plain-text screen capture for each live PTY surface `<id>`. |

Clients can call `resources/subscribe` and `resources/unsubscribe` for any
session tree or surface screen URI. `mtyx mcp` maintains a single background
subscription connection using filtered `subscribe`
(`events: ["agent-state-changed", "notification", "osc-notification", "surface-exited", "tree-changed"]`)
and emits `notifications/resources/updated` whenever a subscribed resource
updates. If connected to an older daemon that ignores server-side event
filtering, extra events (such as high-frequency `surface-output`) are filtered
out client-side.

### Example MCP Client Configuration

Add `mtyx` to your MCP client configuration (e.g. Claude Code `.mcp.json`,
Cursor `mcp.json`, or Antigravity MCP config):

```json
{
  "mcpServers": {
    "mtyx": {
      "command": "mtyx",
      "args": ["mcp", "--session", "main"]
    },
    "mtyx-readonly": {
      "command": "mtyx",
      "args": ["mcp", "--session", "main", "--read-only"]
    }
  }
}
```
