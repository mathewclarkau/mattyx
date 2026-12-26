//! Native MCP (Model Context Protocol) stdio server for `mtyx`.
//!
//! Exposes a live `mtyx` session over newline-delimited JSON-RPC 2.0 on
//! stdin/stdout (compatible with MCP protocol versions `2024-11-05` and
//! `2025-03-26`). Diagnostics are written exclusively to stderr; stdout
//! carries only JSON-RPC 2.0 frames, serialized behind a mutex shared
//! with the background mux event subscription thread.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mux_core::platform::transport;
use serde_json::{json, Value};

use crate::cli::{self, GlobalArgs};

const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26"];

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_WAIT_AGENT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_WAIT_FOR_TIMEOUT_MS: u64 = 10_000;
const MAX_WAIT_TIMEOUT_MS: u64 = 600_000;
const SUB_READ_TIMEOUT: Duration = Duration::from_millis(100);

/// Low-volume structural/agent event types requested from the daemon on
/// filtered `subscribe` connections. Older daemons ignore `events` and
/// stream everything; the subscription thread applies the same filter
/// client-side so high-frequency `surface-output` frames are never
/// turned into MCP notifications.
const SUBSCRIBE_EVENTS: &[&str] = &[
    "agent-state-changed",
    "notification",
    "osc-notification",
    "surface-exited",
    "tree-changed",
];

// JSON-RPC 2.0 / MCP error codes.
const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_INTERNAL: i64 = -32603;
const ERR_READ_ONLY: i64 = -32001;
const ERR_RESOURCE_NOT_FOUND: i64 = -32002;

const MCP_USAGE: &str = "\
mtyx mcp - native Model Context Protocol (MCP) stdio server

USAGE:
  mtyx mcp [--session <name> | --socket <path>] [--read-only]

OPTIONS:
  --session <name>  Connect to the named mtyx session (mutually exclusive with --socket)
  --socket <path>   Connect to an explicit control socket path
  --read-only       Omit and reject write tools (spawn_agent, prompt_agent, send_input)
  -h, --help        Show this help and exit
";

/// Parsed CLI options for `mtyx mcp`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct McpArgs {
    pub(crate) session: Option<String>,
    pub(crate) socket: Option<PathBuf>,
    pub(crate) read_only: bool,
    pub(crate) help: bool,
}

/// Entrypoint called from `main.rs` when `raw_args[command_index] == "mcp"`.
pub(crate) fn run(raw_args: &[String], command_index: usize) -> i32 {
    let args = match parse_mcp_args(raw_args, command_index) {
        Ok(args) => args,
        Err(msg) => {
            eprintln!("mtyx mcp: {msg}");
            return 2;
        }
    };
    if args.help {
        // `--help` exits before entering the JSON-RPC stdio transport.
        print!("{MCP_USAGE}");
        return 0;
    }

    let socket_path = match resolve_target_socket(&args) {
        Ok(path) => path,
        Err(msg) => {
            eprintln!("mtyx mcp: {msg}");
            return 3;
        }
    };

    let backend = SocketBackend::new(socket_path.clone());
    let identify_resp = match backend.request(json!({ "id": 1, "cmd": "identify" }), DEFAULT_RPC_TIMEOUT) {
        Ok(resp) => resp,
        Err(err) => {
            eprintln!(
                "mtyx mcp: cannot connect to session socket {}: {}",
                socket_path.display(),
                err.message
            );
            return 3;
        }
    };

    let identify_data = identify_resp.get("data").cloned().unwrap_or(Value::Null);
    let session_name = identify_data
        .get("session")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            socket_path.file_stem().and_then(|s| s.to_str()).map(str::to_string)
        })
        .unwrap_or_else(|| "main".to_string());

    let stdout = Arc::new(Mutex::new(io::stdout()));
    let mut server = McpServer::new(backend, session_name, identify_data, args.read_only, stdout);
    let stdin = io::stdin();
    let reader = stdin.lock();
    let code = match server.serve(reader) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("mtyx mcp: {err}");
            1
        }
    };
    server.shutdown();
    code
}

/// Parse `mtyx [--session X | --socket Y] mcp [--session X | --socket Y] [--read-only]`.
pub(crate) fn parse_mcp_args(raw_args: &[String], command_index: usize) -> Result<McpArgs, String> {
    let mut out = McpArgs::default();
    // Collect tokens before `mcp` and after `mcp`.
    let tokens: Vec<&str> = raw_args[..command_index]
        .iter()
        .chain(raw_args[command_index + 1..].iter())
        .map(String::as_str)
        .collect();

    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        match tok {
            "-h" | "--help" => {
                out.help = true;
                i += 1;
            }
            "--read-only" => {
                out.read_only = true;
                i += 1;
            }
            "--session" => {
                let val = tokens
                    .get(i + 1)
                    .ok_or_else(|| "--session requires a value".to_string())?;
                if out.session.is_some() {
                    return Err("duplicate flag --session".to_string());
                }
                out.session = Some((*val).to_string());
                i += 2;
            }
            _ if tok.starts_with("--session=") => {
                if out.session.is_some() {
                    return Err("duplicate flag --session".to_string());
                }
                let val = &tok["--session=".len()..];
                if val.is_empty() {
                    return Err("--session requires a non-empty value".to_string());
                }
                out.session = Some(val.to_string());
                i += 1;
            }
            "--socket" => {
                let val = tokens
                    .get(i + 1)
                    .ok_or_else(|| "--socket requires a value".to_string())?;
                if out.socket.is_some() {
                    return Err("duplicate flag --socket".to_string());
                }
                out.socket = Some(PathBuf::from(val));
                i += 2;
            }
            _ if tok.starts_with("--socket=") => {
                if out.socket.is_some() {
                    return Err("duplicate flag --socket".to_string());
                }
                let val = &tok["--socket=".len()..];
                if val.is_empty() {
                    return Err("--socket requires a non-empty value".to_string());
                }
                out.socket = Some(PathBuf::from(val));
                i += 1;
            }
            other => {
                return Err(format!("unknown argument {other:?} (try `mtyx mcp --help`)"));
            }
        }
    }

    if out.session.is_some() && out.socket.is_some() {
        return Err("--session and --socket are mutually exclusive".to_string());
    }
    Ok(out)
}

/// Resolve the target daemon socket path for `mtyx mcp`.
///
/// Precedence:
/// 1. Explicit `--socket <path>`
/// 2. Explicit `--session <name>` (checked directly via `client_socket_path`)
/// 3. Existing CLI resolution (`$MTYX_MUX_SOCKET`, else default `main` session)
/// 4. If no explicit target or env override was given and `main` is not live,
///    fall back to the newest live session from `cli::discover_sessions`.
fn resolve_target_socket(args: &McpArgs) -> Result<PathBuf, String> {
    if let Some(path) = &args.socket {
        return Ok(path.clone());
    }
    if let Some(session) = &args.session {
        let path = mux_core::server::client_socket_path(session);
        if mux_core::server::is_session_socket_live(&path) {
            return Ok(path);
        }
        return Err(format!(
            "no live mtyx session {session:?} found at {}",
            path.display()
        ));
    }

    let env_socket = std::env::var_os("MTYX_MUX_SOCKET").filter(|v| !v.is_empty());
    let default_global = GlobalArgs::default();
    let default_path = cli::resolve_socket(&default_global);
    if env_socket.is_some() {
        return Ok(default_path);
    }
    if mux_core::server::is_session_socket_live(&default_path) {
        return Ok(default_path);
    }

    // Fall back to discovering any live session (newest first).
    let mut live: Vec<_> = cli::discover_sessions(&default_global)
        .into_iter()
        .filter(|s| s.live)
        .collect();
    live.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.session.cmp(&b.session)));
    if let Some(found) = live.into_iter().next() {
        return Ok(found.socket_path);
    }

    Err(format!(
        "no live mtyx session found (checked {}); start a session with `mtyx` or pass --session / --socket",
        default_path.display()
    ))
}

// ---------------------------------------------------------------------------
// Backend abstraction (real mux socket + mockable in unit tests)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct RpcError {
    pub(crate) code: Option<String>,
    pub(crate) message: String,
}

impl RpcError {
    fn transport(message: impl Into<String>) -> Self {
        Self { code: None, message: message.into() }
    }

    fn server(code: Option<String>, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    fn display_text(&self) -> String {
        match &self.code {
            Some(code) if !self.message.starts_with(&format!("{code}:")) => {
                format!("{code}: {}", self.message)
            }
            _ => self.message.clone(),
        }
    }
}

pub(crate) struct SubscriptionStream {
    pub(crate) reader: Box<dyn BufRead + Send>,
    pub(crate) initial_events: Vec<Value>,
}

pub(crate) trait MuxBackend: Send + Sync {
    fn request(&self, req: Value, timeout: Duration) -> Result<Value, RpcError>;
    fn subscribe(
        &self,
        client: &str,
        events: &[&str],
        surfaces: Option<&[u64]>,
    ) -> Result<SubscriptionStream, RpcError>;
}

pub(crate) struct SocketBackend {
    socket_path: PathBuf,
}

impl SocketBackend {
    pub(crate) fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    fn connect(&self) -> Result<Box<dyn transport::Stream>, RpcError> {
        transport::connect(&self.socket_path).map_err(|err| {
            RpcError::transport(format!(
                "cannot connect to session socket {}: {err}",
                self.socket_path.display()
            ))
        })
    }
}

impl MuxBackend for SocketBackend {
    fn request(&self, req: Value, timeout: Duration) -> Result<Value, RpcError> {
        let mut stream = self.connect()?;
        let _ = stream.set_read_timeout(Some(timeout));
        let mut line = serde_json::to_vec(&req)
            .map_err(|err| RpcError::transport(format!("failed to encode request: {err}")))?;
        line.push(b'\n');
        stream
            .write_all(&line)
            .and_then(|_| stream.flush())
            .map_err(|err| RpcError::transport(format!("transport write error: {err}")))?;

        let mut reader = BufReader::new(stream);
        let mut buf = String::new();
        loop {
            buf.clear();
            match reader.read_line(&mut buf) {
                Ok(0) => return Err(RpcError::transport("transport closed before response")),
                Ok(_) => {}
                Err(err) => return Err(RpcError::transport(format!("transport read error: {err}"))),
            }
            let value: Value = serde_json::from_str(&buf)
                .map_err(|err| RpcError::transport(format!("malformed daemon response: {err}")))?;
            if value.get("event").is_some() {
                continue;
            }
            if value.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(value);
            }
            let code = value.get("code").and_then(Value::as_str).map(str::to_string);
            let error = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("daemon request failed")
                .to_string();
            return Err(RpcError::server(code, error));
        }
    }

    fn subscribe(
        &self,
        client: &str,
        events: &[&str],
        surfaces: Option<&[u64]>,
    ) -> Result<SubscriptionStream, RpcError> {
        let mut stream = self.connect()?;
        let _ = stream.set_read_timeout(Some(DEFAULT_RPC_TIMEOUT));
        let req = build_subscribe_request(client, events, surfaces);
        let mut line = serde_json::to_vec(&req)
            .map_err(|err| RpcError::transport(format!("failed to encode subscribe: {err}")))?;
        line.push(b'\n');
        stream
            .write_all(&line)
            .and_then(|_| stream.flush())
            .map_err(|err| RpcError::transport(format!("subscribe write error: {err}")))?;

        let mut reader = BufReader::new(stream);
        let mut initial_events = Vec::new();
        let mut buf = String::new();
        loop {
            buf.clear();
            match reader.read_line(&mut buf) {
                Ok(0) => {
                    return Err(RpcError::transport(
                        "transport closed before subscribe acknowledgement",
                    ))
                }
                Ok(_) => {}
                Err(err) => {
                    return Err(RpcError::transport(format!("subscribe read error: {err}")))
                }
            }
            let value: Value = serde_json::from_str(&buf)
                .map_err(|err| RpcError::transport(format!("malformed subscribe line: {err}")))?;
            if value.get("event").is_some() {
                initial_events.push(value);
                continue;
            }
            if value.get("ok").and_then(Value::as_bool) == Some(true) {
                break;
            }
            let code = value.get("code").and_then(Value::as_str).map(str::to_string);
            let error = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("subscribe failed")
                .to_string();
            return Err(RpcError::server(code, error));
        }

        // Switch to short read timeout so the background thread wakes
        // promptly to observe `stop_flag` on stdin EOF.
        let _ = reader.get_ref().set_read_timeout(Some(SUB_READ_TIMEOUT));
        Ok(SubscriptionStream { reader: Box::new(reader), initial_events })
    }
}

/// Build the filtered `subscribe` JSON request matching the `core-proto` wire contract.
pub(crate) fn build_subscribe_request(
    client: &str,
    events: &[&str],
    surfaces: Option<&[u64]>,
) -> Value {
    let mut req = json!({
        "id": 1,
        "cmd": "subscribe",
        "client": client,
        "events": events,
    });
    if let Some(surfaces) = surfaces {
        req["surfaces"] = json!(surfaces);
    }
    req
}

// ---------------------------------------------------------------------------
// Resource URIs & Subscription event routing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ResourceUri {
    SessionTree { session: String },
    SurfaceScreen { surface: u64 },
}

impl ResourceUri {
    pub(crate) fn parse(uri: &str) -> Result<Self, String> {
        if let Some(rest) = uri.strip_prefix("mtyx://session/") {
            if let Some(session) = rest.strip_suffix("/tree") {
                if !session.is_empty() && !session.contains('/') {
                    return Ok(Self::SessionTree { session: session.to_string() });
                }
            }
            return Err(format!("invalid session resource URI {uri:?}"));
        }
        if let Some(rest) = uri.strip_prefix("mtyx://surface/") {
            if let Some(id_str) = rest.strip_suffix("/screen") {
                if let Ok(surface) = id_str.parse::<u64>() {
                    return Ok(Self::SurfaceScreen { surface });
                }
            }
            return Err(format!("invalid surface resource URI {uri:?}"));
        }
        Err(format!("unsupported resource URI {uri:?}"))
    }

    pub(crate) fn to_uri_string(&self) -> String {
        match self {
            Self::SessionTree { session } => format!("mtyx://session/{session}/tree"),
            Self::SurfaceScreen { surface } => format!("mtyx://surface/{surface}/screen"),
        }
    }
}

/// Client-side filter + routing from a daemon `subscribe` event to the set
/// of subscribed MCP resource URIs that should receive
/// `notifications/resources/updated`.
pub(crate) fn matching_subscribed_uris(
    event: &Value,
    session_name: &str,
    subscriptions: &HashSet<ResourceUri>,
) -> Vec<String> {
    let Some(kind) = event.get("event").and_then(Value::as_str) else {
        return Vec::new();
    };
    let mut matched = BTreeSet::new();
    let tree_uri = ResourceUri::SessionTree { session: session_name.to_string() };

    match kind {
        "tree-changed" => {
            if subscriptions.contains(&tree_uri) {
                matched.insert(tree_uri.to_uri_string());
            }
        }
        "agent-state-changed" | "notification" | "osc-notification" | "surface-exited" => {
            if subscriptions.contains(&tree_uri) {
                matched.insert(tree_uri.to_uri_string());
            }
            if let Some(surface) = event.get("surface").and_then(Value::as_u64) {
                let surface_uri = ResourceUri::SurfaceScreen { surface };
                if subscriptions.contains(&surface_uri) {
                    matched.insert(surface_uri.to_uri_string());
                }
            }
        }
        // Ignore high-volume or unrelated events (e.g. `surface-output`,
        // `scroll-changed`, `title-changed`, `bell`) when connected to an
        // older daemon that ignores server-side `events` filtering.
        _ => {}
    }

    matched.into_iter().collect()
}

// ---------------------------------------------------------------------------
// Tool catalog
// ---------------------------------------------------------------------------

const WRITE_TOOLS: &[&str] = &["spawn_agent", "prompt_agent", "send_input"];

pub(crate) fn is_write_tool(name: &str) -> bool {
    WRITE_TOOLS.contains(&name)
}

pub(crate) fn is_known_tool(name: &str) -> bool {
    matches!(
        name,
        "list_workspaces"
            | "read_screen"
            | "read_agent"
            | "wait_agent_status"
            | "wait_for"
            | "list_notifications"
            | "spawn_agent"
            | "prompt_agent"
            | "send_input"
    )
}

pub(crate) fn tool_definitions(read_only: bool) -> Vec<Value> {
    let mut tools = vec![
        json!({
            "name": "list_workspaces",
            "description": "List the live mtyx session workspace/screen/pane/tab/surface tree along with per-surface agent states and registered agents.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }
        }),
        json!({
            "name": "read_screen",
            "description": "Read plain-text screen/scrollback lines from a PTY surface.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "surface": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Numeric PTY surface ID."
                    },
                    "lines": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional number of trailing non-blank lines to return."
                    },
                    "source": {
                        "type": "string",
                        "enum": ["visible", "recent", "recent-unwrapped"],
                        "description": "Optional capture source: full/visible screen (default), recent scrollback, or recent-unwrapped."
                    }
                },
                "required": ["surface"],
                "additionalProperties": false
            },
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }
        }),
        json!({
            "name": "read_agent",
            "description": "Read an agent pane by agent name or numeric surface ID. Honors the daemon busy guard (refuses while agent is working) unless force=true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Registered agent name or numeric surface ID."
                    },
                    "source": {
                        "type": "string",
                        "enum": ["visible", "recent", "recent-unwrapped"],
                        "description": "Capture source (default: visible)."
                    },
                    "lines": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Number of trailing lines to return (default: 40)."
                    },
                    "force": {
                        "type": "boolean",
                        "description": "Bypass the busy guard (agent_not_idle) when true."
                    }
                },
                "required": ["target"],
                "additionalProperties": false
            },
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }
        }),
        json!({
            "name": "wait_agent_status",
            "description": "Block until an agent/surface reaches a target status (or any of target statuses) or timeout_ms elapses.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Registered agent name or numeric surface ID (alias: surface)."
                    },
                    "surface": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Numeric surface ID (alternative to target)."
                    },
                    "status": {
                        "type": "string",
                        "enum": ["idle", "working", "blocked", "done", "unknown"],
                        "description": "Single target agent status to wait for."
                    },
                    "statuses": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": ["idle", "working", "blocked", "done", "unknown"]
                        },
                        "minItems": 1,
                        "description": "One or more target agent statuses to wait for."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_WAIT_TIMEOUT_MS,
                        "description": "Timeout in milliseconds (default: 30000, max: 600000; 0 for immediate check)."
                    },
                    "require_transition": {
                        "type": "boolean",
                        "description": "Require an observed state transition after the call starts."
                    }
                },
                "additionalProperties": false
            },
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }
        }),
        json!({
            "name": "wait_for",
            "description": "Block until a regular expression matches a PTY surface's screen text or timeout_ms elapses.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "surface": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Numeric PTY surface ID."
                    },
                    "pattern": {
                        "type": "string",
                        "description": "Regular expression pattern to match."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_WAIT_TIMEOUT_MS,
                        "description": "Timeout in milliseconds (default: 10000, max: 600000)."
                    },
                    "new_only": {
                        "type": "boolean",
                        "description": "Match only output produced after this call starts (default: false)."
                    }
                },
                "required": ["surface", "pattern"],
                "additionalProperties": false
            },
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }
        }),
        json!({
            "name": "list_notifications",
            "description": "List durable notifications recorded by the mtyx daemon, optionally filtered by surface or unread status.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "surface": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional surface ID filter."
                    },
                    "unread_only": {
                        "type": "boolean",
                        "description": "Return only unread notifications (default: false)."
                    },
                    "client": {
                        "type": "string",
                        "description": "Optional client identifier for per-client read watermarks."
                    }
                },
                "additionalProperties": false
            },
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }
        }),
    ];

    if !read_only {
        tools.extend([
            json!({
                "name": "spawn_agent",
                "description": "Spawn an agent in a new pane or workspace, optionally creating a per-pane git worktree and registering the agent name at hook authority.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "workspace": {
                            "type": "string",
                            "description": "Create a new workspace with this name for the agent (mutually exclusive with pane)."
                        },
                        "pane": {
                            "type": "integer",
                            "minimum": 0,
                            "description": "Target pane ID to open a new tab in (mutually exclusive with workspace)."
                        },
                        "name": {
                            "type": "string",
                            "description": "Agent / surface display name (also used for agent registration)."
                        },
                        "cwd": {
                            "type": "string",
                            "description": "Working directory for the spawned process (and git repo root when worktree_branch is set)."
                        },
                        "argv": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1,
                            "description": "Explicit command argv to execute (mutually exclusive with command)."
                        },
                        "command": {
                            "type": "string",
                            "description": "Shell command string to execute (mutually exclusive with argv)."
                        },
                        "env": {
                            "type": "object",
                            "additionalProperties": { "type": "string" },
                            "description": "Optional extra environment variables for the child process."
                        },
                        "worktree_branch": {
                            "type": "string",
                            "description": "Optional git branch name to create via pane-worktree-create."
                        },
                        "worktree_label": {
                            "type": "string",
                            "description": "Optional display label for the created worktree."
                        },
                        "register_agent": {
                            "type": "boolean",
                            "description": "Register `name` via agent-register (defaults to true when name is supplied)."
                        }
                    },
                    "additionalProperties": false
                },
                "annotations": {
                    "readOnlyHint": false,
                    "destructiveHint": false,
                    "idempotentHint": false,
                    "openWorldHint": true
                }
            }),
            json!({
                "name": "prompt_agent",
                "description": "Submit a prompt (text + CR) to a named agent or surface via agent-prompt. Respects the agent_blocked safety gate unless force=true.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "target": {
                            "type": "string",
                            "description": "Registered agent name or numeric surface ID (alias: surface)."
                        },
                        "surface": {
                            "type": "integer",
                            "minimum": 0,
                            "description": "Numeric surface ID (alternative to target)."
                        },
                        "text": {
                            "type": "string",
                            "description": "Prompt text to send and submit with Enter (CR)."
                        },
                        "force": {
                            "type": "boolean",
                            "description": "Bypass the agent_blocked safety gate when true."
                        }
                    },
                    "required": ["text"],
                    "additionalProperties": false
                },
                "annotations": {
                    "readOnlyHint": false,
                    "destructiveHint": false,
                    "idempotentHint": false,
                    "openWorldHint": true
                }
            }),
            json!({
                "name": "send_input",
                "description": "Send text or base64-encoded bytes to a PTY surface via `send` (confirm=true by default, respecting the blocked-send gate).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "surface": {
                            "type": "integer",
                            "minimum": 0,
                            "description": "Numeric PTY surface ID."
                        },
                        "text": {
                            "type": "string",
                            "description": "Text to write to the PTY."
                        },
                        "bytes": {
                            "type": "string",
                            "description": "Base64-encoded raw bytes to write to the PTY."
                        },
                        "send_cr": {
                            "type": "boolean",
                            "description": "Append a trailing CR (0x0D) to submit line input."
                        },
                        "shell": {
                            "type": "string",
                            "enum": ["auto", "fish", "bash", "zsh", "sh", "nu", "raw"],
                            "description": "Shell-aware input sanitisation mode (default: raw)."
                        },
                        "confirm": {
                            "type": "boolean",
                            "description": "Wait for daemon input-ACK receipt (default: true)."
                        },
                        "timeout_ms": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 60000,
                            "description": "Receipt timeout in ms when confirm=true (default: 5000)."
                        },
                        "force": {
                            "type": "boolean",
                            "description": "Bypass the agent_blocked gate when true."
                        }
                    },
                    "required": ["surface"],
                    "additionalProperties": false
                },
                "annotations": {
                    "readOnlyHint": false,
                    "destructiveHint": false,
                    "idempotentHint": false,
                    "openWorldHint": true
                }
            }),
        ]);
    }

    tools
}

// ---------------------------------------------------------------------------
// MCP Server core
// ---------------------------------------------------------------------------

pub(crate) struct McpServer<B: MuxBackend, W: Write + Send + 'static> {
    backend: B,
    session_name: String,
    identify_data: Value,
    read_only: bool,
    stdout: Arc<Mutex<W>>,
    subscriptions: Arc<Mutex<HashSet<ResourceUri>>>,
    stop_flag: Arc<AtomicBool>,
    sub_alive: Arc<AtomicBool>,
    sub_thread: Option<JoinHandle<()>>,
}

impl<B: MuxBackend, W: Write + Send + 'static> McpServer<B, W> {
    pub(crate) fn new(
        backend: B,
        session_name: String,
        identify_data: Value,
        read_only: bool,
        stdout: Arc<Mutex<W>>,
    ) -> Self {
        Self {
            backend,
            session_name,
            identify_data,
            read_only,
            stdout,
            subscriptions: Arc::new(Mutex::new(HashSet::new())),
            stop_flag: Arc::new(AtomicBool::new(false)),
            sub_alive: Arc::new(AtomicBool::new(false)),
            sub_thread: None,
        }
    }

    /// Run the newline-delimited JSON-RPC 2.0 loop until stdin EOF or shutdown.
    pub(crate) fn serve<R: BufRead>(&mut self, mut reader: R) -> io::Result<()> {
        let mut line = String::new();
        loop {
            if crate::shutdown_requested() {
                break;
            }
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(response) = self.handle_line(trimmed) {
                write_json_line(&self.stdout, &response)?;
            }
        }
        Ok(())
    }

    /// Tear down the background subscription thread cleanly.
    pub(crate) fn shutdown(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.sub_thread.take() {
            let _ = handle.join();
        }
    }

    /// Parse and dispatch one JSON-RPC 2.0 line. Returns `None` for notifications.
    pub(crate) fn handle_line(&mut self, line: &str) -> Option<Value> {
        let parsed: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(err) => {
                return Some(jsonrpc_error(
                    Value::Null,
                    ERR_PARSE,
                    &format!("parse error: {err}"),
                ));
            }
        };

        let Some(obj) = parsed.as_object() else {
            return Some(jsonrpc_error(
                Value::Null,
                ERR_INVALID_REQUEST,
                "invalid request: expected JSON object",
            ));
        };

        let id = obj.get("id").cloned();

        if let Some(version) = obj.get("jsonrpc") {
            if version.as_str() != Some("2.0") {
                return Some(jsonrpc_error(
                    id.unwrap_or(Value::Null),
                    ERR_INVALID_REQUEST,
                    "invalid request: jsonrpc must be \"2.0\"",
                ));
            }
        }

        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            // If there's no method and no id, ignore; otherwise invalid request.
            return id.map(|id| {
                jsonrpc_error(
                    id,
                    ERR_INVALID_REQUEST,
                    "invalid request: missing string \"method\"",
                )
            });
        };

        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

        // Notifications (no `id` field) never get a JSON-RPC response.
        if id.is_none() || method.starts_with("notifications/") {
            match method {
                "notifications/initialized" | "notifications/cancelled" => {}
                _ => {}
            }
            return None;
        }

        let id = id.unwrap();
        let outcome = match method {
            "initialize" => Ok(self.handle_initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_definitions(self.read_only) })),
            "tools/call" => self.handle_tools_call(&params),
            "resources/list" => self.handle_resources_list(),
            "resources/read" => self.handle_resources_read(&params),
            "resources/subscribe" => self.handle_resources_subscribe(&params),
            "resources/unsubscribe" => self.handle_resources_unsubscribe(&params),
            other => Err((ERR_METHOD_NOT_FOUND, format!("method not found: {other}"))),
        };

        Some(match outcome {
            Ok(result) => jsonrpc_result(id, result),
            Err((code, message)) => jsonrpc_error(id, code, &message),
        })
    }

    fn handle_initialize(&self, params: &Value) -> Value {
        let negotiated = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
            .unwrap_or(DEFAULT_PROTOCOL_VERSION);

        json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": {},
                "resources": {
                    "subscribe": true
                }
            },
            "serverInfo": {
                "name": "mtyx",
                "version": mux_core::VERSION
            }
        })
    }

    fn handle_tools_call(&mut self, params: &Value) -> Result<Value, (i64, String)> {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Err((ERR_INVALID_PARAMS, "tools/call requires string \"name\"".to_string()));
        };
        if !is_known_tool(name) {
            return Err((ERR_INVALID_PARAMS, format!("unknown tool {name:?}")));
        }
        if self.read_only && is_write_tool(name) {
            return Err((
                ERR_READ_ONLY,
                format!("tool {name:?} is disabled in --read-only mode"),
            ));
        }

        let args = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(v) if v.is_object() => v.clone(),
            Some(_) => {
                return Err((
                    ERR_INVALID_PARAMS,
                    "tools/call \"arguments\" must be a JSON object".to_string(),
                ))
            }
        };

        let result = match name {
            "list_workspaces" => self.tool_list_workspaces(),
            "read_screen" => self.tool_read_screen(&args),
            "read_agent" => self.tool_read_agent(&args),
            "wait_agent_status" => self.tool_wait_agent_status(&args),
            "wait_for" => self.tool_wait_for(&args),
            "list_notifications" => self.tool_list_notifications(&args),
            "spawn_agent" => self.tool_spawn_agent(&args),
            "prompt_agent" => self.tool_prompt_agent(&args),
            "send_input" => self.tool_send_input(&args),
            _ => unreachable!("checked by is_known_tool"),
        };

        match result {
            Ok(ToolOutput::Ok(text)) => Ok(tool_success_result(text)),
            Ok(ToolOutput::ToolError(text)) => Ok(tool_error_result(text)),
            Err(rpc_err) => Err(rpc_err),
        }
    }

    fn tool_list_workspaces(&self) -> Result<ToolOutput, (i64, String)> {
        let ws_resp = match self
            .backend
            .request(json!({ "id": 1, "cmd": "list-workspaces" }), DEFAULT_RPC_TIMEOUT)
        {
            Ok(v) => v,
            Err(e) => return Ok(ToolOutput::ToolError(e.display_text())),
        };
        let mut payload = ws_resp.get("data").cloned().unwrap_or_else(|| json!({}));
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("session".to_string(), json!(self.session_name));
            if let Ok(agents_resp) = self
                .backend
                .request(json!({ "id": 1, "cmd": "list-agents" }), DEFAULT_RPC_TIMEOUT)
            {
                if let Some(agents) =
                    agents_resp.get("data").and_then(|d| d.get("agents")).cloned()
                {
                    obj.insert("agents".to_string(), agents);
                }
            }
        }
        Ok(ToolOutput::Ok(pretty_json(&payload)))
    }

    fn tool_read_screen(&self, args: &Value) -> Result<ToolOutput, (i64, String)> {
        let surface = req_u64(args, "surface")?;
        let lines = opt_usize(args, "lines")?;
        let source = opt_str(args, "source")?;

        if let Some(src) = source {
            if !matches!(src, "visible" | "recent" | "recent-unwrapped") {
                return Err((
                    ERR_INVALID_PARAMS,
                    format!("source must be visible, recent, or recent-unwrapped (got {src:?})"),
                ));
            }
            if src != "visible" {
                let mut req = json!({
                    "id": 1,
                    "cmd": "agent-read",
                    "target": surface.to_string(),
                    "source": src,
                    "force": true,
                });
                if let Some(n) = lines {
                    req["lines"] = json!(n);
                }
                return match self.backend.request(req, DEFAULT_RPC_TIMEOUT) {
                    Ok(resp) => {
                        let text = resp
                            .get("data")
                            .and_then(|d| d.get("text"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        Ok(ToolOutput::Ok(text.to_string()))
                    }
                    Err(e) => Ok(ToolOutput::ToolError(e.display_text())),
                };
            }
        }

        match self.backend.request(
            json!({ "id": 1, "cmd": "read-screen", "surface": surface }),
            DEFAULT_RPC_TIMEOUT,
        ) {
            Ok(resp) => {
                let raw = resp
                    .get("data")
                    .and_then(|d| d.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let text = match lines {
                    Some(n) => tail_lines(raw, n),
                    None => raw.to_string(),
                };
                Ok(ToolOutput::Ok(text))
            }
            Err(e) => Ok(ToolOutput::ToolError(e.display_text())),
        }
    }

    fn tool_read_agent(&self, args: &Value) -> Result<ToolOutput, (i64, String)> {
        let target = req_target(args)?;
        let source = opt_str(args, "source")?;
        if let Some(src) = source {
            if !matches!(src, "visible" | "recent" | "recent-unwrapped") {
                return Err((
                    ERR_INVALID_PARAMS,
                    format!("source must be visible, recent, or recent-unwrapped (got {src:?})"),
                ));
            }
        }
        let lines = opt_usize(args, "lines")?;
        let force = opt_bool(args, "force")?;

        let mut req = json!({ "id": 1, "cmd": "agent-read", "target": target });
        if let Some(src) = source {
            req["source"] = json!(src);
        }
        if let Some(n) = lines {
            req["lines"] = json!(n);
        }
        if let Some(f) = force {
            req["force"] = json!(f);
        }

        match self.backend.request(req, DEFAULT_RPC_TIMEOUT) {
            Ok(resp) => {
                let data = resp.get("data").cloned().unwrap_or(Value::Null);
                Ok(ToolOutput::Ok(pretty_json(&data)))
            }
            Err(e) => Ok(ToolOutput::ToolError(e.display_text())),
        }
    }

    fn tool_wait_agent_status(&self, args: &Value) -> Result<ToolOutput, (i64, String)> {
        let target = req_target(args)?;
        let statuses = parse_target_statuses(args)?;
        let timeout_ms = opt_u64(args, "timeout_ms")?.unwrap_or(DEFAULT_WAIT_AGENT_TIMEOUT_MS);
        if timeout_ms > MAX_WAIT_TIMEOUT_MS {
            return Err((
                ERR_INVALID_PARAMS,
                format!("timeout_ms {timeout_ms} exceeds maximum {MAX_WAIT_TIMEOUT_MS}"),
            ));
        }
        let require_transition = opt_bool(args, "require_transition")?.unwrap_or(false);

        if statuses.len() == 1 {
            let mut req = json!({
                "id": 1,
                "cmd": "wait-agent-status",
                "target": target,
                "state": statuses[0],
                "timeout_ms": timeout_ms,
            });
            if require_transition {
                req["require_transition"] = json!(true);
            }
            let budget = Duration::from_millis(timeout_ms.saturating_add(5_000));
            return match self.backend.request(req, budget) {
                Ok(resp) => {
                    let data = resp.get("data").cloned().unwrap_or(Value::Null);
                    Ok(ToolOutput::Ok(pretty_json(&data)))
                }
                Err(e) => Ok(ToolOutput::ToolError(e.display_text())),
            };
        }

        // Multiple target statuses: resolve target to surface ID and watch
        // filtered subscribe stream until any wanted status is observed.
        let surface_id = match self.resolve_agent_target_surface(&target) {
            Ok(id) => id,
            Err(msg) => return Ok(ToolOutput::ToolError(msg)),
        };

        let client = format!("mtyx-mcp-wait-{}", std::process::id());
        let mut sub = match self.backend.subscribe(
            &client,
            &["agent-state-changed", "surface-exited"],
            Some(&[surface_id]),
        ) {
            Ok(s) => s,
            Err(e) => return Ok(ToolOutput::ToolError(e.display_text())),
        };

        let started = Instant::now();
        let initial_report = self.fetch_agent_report(surface_id);
        let started_seq = initial_report
            .as_ref()
            .and_then(|r| r.get("state_seq"))
            .and_then(Value::as_u64)
            .unwrap_or(0);

        if !require_transition {
            if let Some(ref rep) = initial_report {
                if let Some(st) = rep.get("state").and_then(Value::as_str) {
                    if statuses.iter().any(|s| s == st) {
                        let text = self.best_effort_read_screen(surface_id);
                        return Ok(ToolOutput::Ok(pretty_json(&json!({
                            "matched": true,
                            "surface": surface_id,
                            "state": st,
                            "agent": rep.get("agent").cloned().unwrap_or(Value::Null),
                            "message": rep.get("message").cloned().unwrap_or(Value::Null),
                            "updated_at_ms": rep.get("updated_at_ms").cloned().unwrap_or(Value::Null),
                            "elapsed_ms": started.elapsed().as_millis() as u64,
                            "text": text,
                        }))));
                    }
                }
            }
        }

        if timeout_ms == 0 {
            return Ok(ToolOutput::ToolError(format!(
                "timeout waiting for agent status in [{}]",
                statuses.join(", ")
            )));
        }

        let deadline = started + Duration::from_millis(timeout_ms);
        let mut buf = String::new();
        loop {
            if Instant::now() >= deadline {
                return Ok(ToolOutput::ToolError(format!(
                    "timeout waiting for agent status in [{}]",
                    statuses.join(", ")
                )));
            }
            buf.clear();
            match sub.reader.read_line(&mut buf) {
                Ok(0) => {
                    return Ok(ToolOutput::ToolError(
                        "daemon closed subscription while waiting for agent status".to_string(),
                    ));
                }
                Ok(_) => {
                    let Ok(ev) = serde_json::from_str::<Value>(&buf) else { continue };
                    match ev.get("event").and_then(Value::as_str) {
                        Some("agent-state-changed")
                            if ev.get("surface").and_then(Value::as_u64) == Some(surface_id) =>
                        {
                            let state = ev.get("state").and_then(Value::as_str).unwrap_or("");
                            let seq = ev.get("state_seq").and_then(Value::as_u64).unwrap_or(0);
                            if statuses.iter().any(|s| s == state)
                                && (!require_transition || seq > started_seq)
                            {
                                let text = self.best_effort_read_screen(surface_id);
                                return Ok(ToolOutput::Ok(pretty_json(&json!({
                                    "matched": true,
                                    "surface": surface_id,
                                    "state": state,
                                    "agent": ev.get("agent").cloned().unwrap_or(Value::Null),
                                    "message": ev.get("message").cloned().unwrap_or(Value::Null),
                                    "updated_at_ms": ev.get("updated_at_ms").cloned().unwrap_or(Value::Null),
                                    "elapsed_ms": started.elapsed().as_millis() as u64,
                                    "text": text,
                                }))));
                            }
                        }
                        Some("surface-exited")
                            if ev.get("surface").and_then(Value::as_u64) == Some(surface_id) =>
                        {
                            return Ok(ToolOutput::ToolError(format!(
                                "surface {surface_id} exited while waiting for agent status"
                            )));
                        }
                        _ => {}
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(err) => {
                    return Ok(ToolOutput::ToolError(format!(
                        "transport error while waiting for agent status: {err}"
                    )));
                }
            }
        }
    }

    fn tool_wait_for(&self, args: &Value) -> Result<ToolOutput, (i64, String)> {
        let surface = req_u64(args, "surface")?;
        let pattern = req_str(args, "pattern")?;
        let timeout_ms = opt_u64(args, "timeout_ms")?.unwrap_or(DEFAULT_WAIT_FOR_TIMEOUT_MS);
        if timeout_ms > MAX_WAIT_TIMEOUT_MS {
            return Err((
                ERR_INVALID_PARAMS,
                format!("timeout_ms {timeout_ms} exceeds maximum {MAX_WAIT_TIMEOUT_MS}"),
            ));
        }
        let new_only = opt_bool(args, "new_only")?.unwrap_or(false);

        let mut req = json!({
            "id": 1,
            "cmd": "wait-for",
            "surface": surface,
            "pattern": pattern,
            "timeout_ms": timeout_ms,
        });
        if new_only {
            req["new_only"] = json!(true);
        }

        let budget = Duration::from_millis(timeout_ms.saturating_add(5_000));
        match self.backend.request(req, budget) {
            Ok(resp) => {
                let data = resp.get("data").cloned().unwrap_or(Value::Null);
                Ok(ToolOutput::Ok(pretty_json(&data)))
            }
            Err(e) => Ok(ToolOutput::ToolError(e.display_text())),
        }
    }

    fn tool_list_notifications(&self, args: &Value) -> Result<ToolOutput, (i64, String)> {
        let surface = opt_u64(args, "surface")?;
        let unread_only = opt_bool(args, "unread_only")?.unwrap_or(false);
        let client = opt_str(args, "client")?;

        let mut req = json!({
            "id": 1,
            "cmd": "list-notifications",
            "unread_only": unread_only,
        });
        if let Some(c) = client {
            req["client"] = json!(c);
        }
        if let Some(s) = surface {
            req["surface"] = json!(s);
        }

        match self.backend.request(req, DEFAULT_RPC_TIMEOUT) {
            Ok(resp) => {
                // Handle both standard `data.notifications` envelope and
                // top-level `notifications` cleanly.
                let notifications = resp
                    .get("data")
                    .and_then(|d| d.get("notifications"))
                    .or_else(|| resp.get("notifications"))
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                Ok(ToolOutput::Ok(pretty_json(&json!({ "notifications": notifications }))))
            }
            Err(e) => Ok(ToolOutput::ToolError(e.display_text())),
        }
    }

    fn tool_spawn_agent(&self, args: &Value) -> Result<ToolOutput, (i64, String)> {
        let workspace = opt_str(args, "workspace")?.map(str::to_string);
        let pane = opt_u64(args, "pane")?;
        let name = opt_str(args, "name")?.map(str::to_string);
        let cwd = opt_str(args, "cwd")?.map(str::to_string);
        let command = opt_str(args, "command")?.map(str::to_string);
        let worktree_branch = opt_str(args, "worktree_branch")?.map(str::to_string);
        let worktree_label = opt_str(args, "worktree_label")?.map(str::to_string);
        let register_agent = opt_bool(args, "register_agent")?.unwrap_or(name.is_some());

        let argv: Option<Vec<String>> = match args.get("argv") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => {
                if items.is_empty() {
                    return Err((ERR_INVALID_PARAMS, "argv must not be empty".to_string()));
                }
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let Some(s) = item.as_str() else {
                        return Err((
                            ERR_INVALID_PARAMS,
                            "argv elements must all be strings".to_string(),
                        ));
                    };
                    out.push(s.to_string());
                }
                Some(out)
            }
            Some(_) => return Err((ERR_INVALID_PARAMS, "argv must be an array of strings".to_string())),
        };

        let env: Option<BTreeMap<String, String>> = match args.get("env") {
            None | Some(Value::Null) => None,
            Some(Value::Object(map)) => {
                let mut out = BTreeMap::new();
                for (k, v) in map {
                    let Some(vs) = v.as_str() else {
                        return Err((
                            ERR_INVALID_PARAMS,
                            format!("env.{k} must be a string"),
                        ));
                    };
                    out.insert(k.clone(), vs.to_string());
                }
                Some(out)
            }
            Some(_) => {
                return Err((ERR_INVALID_PARAMS, "env must be a string-to-string object".to_string()))
            }
        };

        if argv.is_some() && command.is_some() {
            return Err((
                ERR_INVALID_PARAMS,
                "argv and command are mutually exclusive".to_string(),
            ));
        }
        if workspace.is_some() && pane.is_some() {
            return Err((
                ERR_INVALID_PARAMS,
                "workspace and pane are mutually exclusive".to_string(),
            ));
        }
        if register_agent && name.is_none() {
            return Err((
                ERR_INVALID_PARAMS,
                "register_agent=true requires a non-empty name".to_string(),
            ));
        }

        let has_exec = argv.is_some() || command.is_some();

        // Spawn path:
        // - With `worktree_branch`: ensure a pane anchored at `cwd`, run
        //   `pane-worktree-create`, and if `argv`/`command` was given, launch
        //   the agent in that pane with `cwd = worktree_path`.
        // - Without `worktree_branch`: spawn directly via `run` (if argv/command)
        //   or `new-workspace`/`new-tab` (for bare shell).
        let (surface_id, pane_id, workspace_id, worktree_path) = if let Some(ref branch) =
            worktree_branch
        {
            let (target_pane, bootstrap_surface, ws_id) =
                match self.ensure_pane_for_worktree(workspace.as_deref(), pane, cwd.as_deref()) {
                    Ok(v) => v,
                    Err(e) => return Ok(ToolOutput::ToolError(e.display_text())),
                };

            let mut wt_req = json!({
                "id": 1,
                "cmd": "pane-worktree-create",
                "pane": target_pane,
                "branch": branch,
            });
            if let Some(ref lbl) = worktree_label {
                wt_req["label"] = json!(lbl);
            }
            let wt_resp = match self.backend.request(wt_req, DEFAULT_RPC_TIMEOUT) {
                Ok(r) => r,
                Err(e) => return Ok(ToolOutput::ToolError(e.display_text())),
            };
            let wt_path = wt_resp
                .get("data")
                .and_then(|d| d.get("path"))
                .and_then(Value::as_str)
                .map(str::to_string);

            if has_exec {
                let mut run_req = json!({
                    "id": 1,
                    "cmd": "run",
                    "pane": target_pane,
                });
                if let Some(ref a) = argv {
                    run_req["argv"] = json!(a);
                }
                if let Some(ref c) = command {
                    run_req["command"] = json!(c);
                }
                if let Some(ref p) = wt_path {
                    run_req["cwd"] = json!(p);
                } else if let Some(ref c) = cwd {
                    run_req["cwd"] = json!(c);
                }
                if let Some(ref n) = name {
                    run_req["name"] = json!(n);
                }
                if let Some(ref e) = env {
                    run_req["env"] = json!(e);
                }
                let run_resp = match self.backend.request(run_req, DEFAULT_RPC_TIMEOUT) {
                    Ok(r) => r,
                    Err(e) => return Ok(ToolOutput::ToolError(e.display_text())),
                };
                let data = run_resp.get("data").unwrap_or(&Value::Null);
                let sid = data.get("surface").and_then(Value::as_u64).unwrap_or(0);
                let pid = data.get("pane").and_then(Value::as_u64).or(Some(target_pane));
                let wid = data.get("workspace").and_then(Value::as_u64).or(ws_id);
                if let Some(boot_sid) = bootstrap_surface {
                    if boot_sid != sid {
                        let _ = self.backend.request(
                            json!({ "id": 1, "cmd": "close-surface", "surface": boot_sid }),
                            DEFAULT_RPC_TIMEOUT,
                        );
                    }
                }
                (sid, pid, wid, wt_path)
            } else {
                let sid = bootstrap_surface
                    .or_else(|| self.active_surface_of_pane(target_pane))
                    .unwrap_or(0);
                if let Some(ref n) = name {
                    if sid != 0 {
                        let _ = self.backend.request(
                            json!({ "id": 1, "cmd": "rename-surface", "surface": sid, "name": n }),
                            DEFAULT_RPC_TIMEOUT,
                        );
                    }
                }
                (sid, Some(target_pane), ws_id, wt_path)
            }
        } else if has_exec {
            let mut run_req = json!({ "id": 1, "cmd": "run" });
            if let Some(ref a) = argv {
                run_req["argv"] = json!(a);
            }
            if let Some(ref c) = command {
                run_req["command"] = json!(c);
            }
            if let Some(ref c) = cwd {
                run_req["cwd"] = json!(c);
            }
            if let Some(p) = pane {
                run_req["pane"] = json!(p);
            }
            if let Some(ref ws) = workspace {
                run_req["new_workspace"] = json!(true);
                run_req["name"] = json!(ws);
            } else if let Some(ref n) = name {
                run_req["name"] = json!(n);
            }
            if let Some(ref e) = env {
                run_req["env"] = json!(e);
            }
            let run_resp = match self.backend.request(run_req, DEFAULT_RPC_TIMEOUT) {
                Ok(r) => r,
                Err(e) => return Ok(ToolOutput::ToolError(e.display_text())),
            };
            let data = run_resp.get("data").unwrap_or(&Value::Null);
            let sid = data.get("surface").and_then(Value::as_u64).unwrap_or(0);
            let pid = data.get("pane").and_then(Value::as_u64);
            let wid = data.get("workspace").and_then(Value::as_u64);
            // If both `workspace` and a distinct `name` were supplied,
            // `run` used `workspace` as the workspace name; rename the
            // surface to `name` so the tab reflects the agent's name.
            if let (Some(ws), Some(n)) = (&workspace, &name) {
                if ws != n && sid != 0 {
                    let _ = self.backend.request(
                        json!({ "id": 1, "cmd": "rename-surface", "surface": sid, "name": n }),
                        DEFAULT_RPC_TIMEOUT,
                    );
                }
            }
            (sid, pid, wid, None)
        } else if let Some(ref ws) = workspace {
            let ws_resp = match self.backend.request(
                json!({ "id": 1, "cmd": "new-workspace", "name": ws }),
                DEFAULT_RPC_TIMEOUT,
            ) {
                Ok(r) => r,
                Err(e) => return Ok(ToolOutput::ToolError(e.display_text())),
            };
            let initial_sid = ws_resp
                .get("data")
                .and_then(|d| d.get("surface"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let (pid, wid) = self.locate_surface(initial_sid);
            let sid = if let (Some(p), Some(ref dir)) = (pid, &cwd) {
                match self.backend.request(
                    json!({ "id": 1, "cmd": "new-tab", "pane": p, "cwd": dir }),
                    DEFAULT_RPC_TIMEOUT,
                ) {
                    Ok(tab_resp) => {
                        let new_sid = tab_resp
                            .get("data")
                            .and_then(|d| d.get("surface"))
                            .and_then(Value::as_u64)
                            .unwrap_or(initial_sid);
                        if new_sid != initial_sid {
                            let _ = self.backend.request(
                                json!({ "id": 1, "cmd": "close-surface", "surface": initial_sid }),
                                DEFAULT_RPC_TIMEOUT,
                            );
                        }
                        new_sid
                    }
                    Err(e) => return Ok(ToolOutput::ToolError(e.display_text())),
                }
            } else {
                initial_sid
            };
            if let Some(ref n) = name {
                if sid != 0 {
                    let _ = self.backend.request(
                        json!({ "id": 1, "cmd": "rename-surface", "surface": sid, "name": n }),
                        DEFAULT_RPC_TIMEOUT,
                    );
                }
            }
            (sid, pid, wid, None)
        } else {
            let mut tab_req = json!({ "id": 1, "cmd": "new-tab" });
            if let Some(p) = pane {
                tab_req["pane"] = json!(p);
            }
            if let Some(ref c) = cwd {
                tab_req["cwd"] = json!(c);
            }
            if let Some(ref e) = env {
                tab_req["env"] = json!(e);
            }
            let tab_resp = match self.backend.request(tab_req, DEFAULT_RPC_TIMEOUT) {
                Ok(r) => r,
                Err(e) => return Ok(ToolOutput::ToolError(e.display_text())),
            };
            let sid = tab_resp
                .get("data")
                .and_then(|d| d.get("surface"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let (pid, wid) = self.locate_surface(sid);
            if let Some(ref n) = name {
                if sid != 0 {
                    let _ = self.backend.request(
                        json!({ "id": 1, "cmd": "rename-surface", "surface": sid, "name": n }),
                        DEFAULT_RPC_TIMEOUT,
                    );
                }
            }
            (sid, pid, wid, None)
        };

        if surface_id == 0 {
            return Ok(ToolOutput::ToolError(
                "daemon response missing spawned surface id".to_string(),
            ));
        }

        let registered_name = if register_agent {
            let agent_name = name.as_deref().unwrap();
            let reg_req = json!({
                "id": 1,
                "cmd": "agent-register",
                "surface": surface_id,
                "agent": agent_name,
            });
            match self.backend.request(reg_req, DEFAULT_RPC_TIMEOUT) {
                Ok(_) => Some(agent_name.to_string()),
                Err(e) => {
                    // Roll back the spawned surface on duplicate/invalid agent name.
                    let _ = self.backend.request(
                        json!({ "id": 1, "cmd": "close-surface", "surface": surface_id }),
                        DEFAULT_RPC_TIMEOUT,
                    );
                    return Ok(ToolOutput::ToolError(e.display_text()));
                }
            }
        } else {
            None
        };

        let mut result = json!({ "surface": surface_id });
        if let Some(pid) = pane_id {
            result["pane"] = json!(pid);
        }
        if let Some(wid) = workspace_id {
            result["workspace"] = json!(wid);
        }
        if let Some(agent) = registered_name {
            result["agent"] = json!(agent);
        }
        if let Some(wt_path) = worktree_path {
            result["worktree_path"] = json!(wt_path);
        }
        if let Some(branch) = worktree_branch {
            result["worktree_branch"] = json!(branch);
        }
        Ok(ToolOutput::Ok(pretty_json(&result)))
    }

    fn tool_prompt_agent(&self, args: &Value) -> Result<ToolOutput, (i64, String)> {
        let target = req_target(args)?;
        let text = req_str(args, "text")?;
        let force = opt_bool(args, "force")?;

        let mut req = json!({
            "id": 1,
            "cmd": "agent-prompt",
            "target": target,
            "text": text,
        });
        if let Some(f) = force {
            req["force"] = json!(f);
        }

        match self.backend.request(req, DEFAULT_RPC_TIMEOUT) {
            Ok(resp) => {
                let data = resp.get("data").cloned().unwrap_or_else(|| json!({}));
                Ok(ToolOutput::Ok(pretty_json(&data)))
            }
            Err(e) => Ok(ToolOutput::ToolError(e.display_text())),
        }
    }

    fn tool_send_input(&self, args: &Value) -> Result<ToolOutput, (i64, String)> {
        let surface = req_u64(args, "surface")?;
        let text = opt_str(args, "text")?;
        let bytes = opt_str(args, "bytes")?;
        if text.is_none() && bytes.is_none() {
            return Err((
                ERR_INVALID_PARAMS,
                "send_input requires at least one of \"text\" or \"bytes\"".to_string(),
            ));
        }
        let send_cr = opt_bool(args, "send_cr")?;
        let shell = opt_str(args, "shell")?;
        if let Some(sh) = shell {
            if !matches!(sh, "auto" | "fish" | "bash" | "zsh" | "sh" | "nu" | "raw") {
                return Err((
                    ERR_INVALID_PARAMS,
                    format!("shell must be one of auto, fish, bash, zsh, sh, nu, raw (got {sh:?})"),
                ));
            }
        }
        let confirm = opt_bool(args, "confirm")?.unwrap_or(true);
        let timeout_ms = opt_u64(args, "timeout_ms")?;
        if let Some(ms) = timeout_ms {
            if ms == 0 || ms > mux_core::server::MAX_INPUT_ACK_TIMEOUT_MS {
                return Err((
                    ERR_INVALID_PARAMS,
                    format!(
                        "timeout_ms must be between 1 and {}",
                        mux_core::server::MAX_INPUT_ACK_TIMEOUT_MS
                    ),
                ));
            }
        }
        let force = opt_bool(args, "force")?;

        if confirm {
            if let Err(err) = mux_core::server::require_input_ack_capability(&self.identify_data) {
                return Ok(ToolOutput::ToolError(err.to_string()));
            }
        }

        let mut req = json!({
            "id": 1,
            "cmd": "send",
            "surface": surface,
            "confirm": confirm,
        });
        if let Some(t) = text {
            req["text"] = json!(t);
        }
        if let Some(b) = bytes {
            req["bytes"] = json!(b);
        }
        if let Some(cr) = send_cr {
            req["send_cr"] = json!(cr);
        }
        if let Some(sh) = shell {
            req["shell"] = json!(sh);
        }
        if let Some(ms) = timeout_ms {
            req["timeout_ms"] = json!(ms);
        }
        if let Some(f) = force {
            req["force"] = json!(f);
        }

        let ack_ms = timeout_ms.unwrap_or(mux_core::server::DEFAULT_INPUT_ACK_TIMEOUT_MS);
        let budget = if confirm {
            Duration::from_millis(ack_ms.saturating_add(5_000))
        } else {
            DEFAULT_RPC_TIMEOUT
        };

        match self.backend.request(req, budget) {
            Ok(resp) => {
                let data = resp.get("data").cloned().unwrap_or_else(|| json!({}));
                Ok(ToolOutput::Ok(pretty_json(&data)))
            }
            Err(e) => Ok(ToolOutput::ToolError(e.display_text())),
        }
    }

    // -----------------------------------------------------------------------
    // Resources
    // -----------------------------------------------------------------------

    fn handle_resources_list(&self) -> Result<Value, (i64, String)> {
        let ws_resp = self
            .backend
            .request(json!({ "id": 1, "cmd": "list-workspaces" }), DEFAULT_RPC_TIMEOUT)
            .map_err(|e| (ERR_INTERNAL, e.display_text()))?;

        let tree = ws_resp.get("data").unwrap_or(&Value::Null);
        let mut resources = vec![json!({
            "uri": ResourceUri::SessionTree { session: self.session_name.clone() }.to_uri_string(),
            "name": format!("Session tree ({})", self.session_name),
            "description": format!(
                "Workspace, screen, pane, tab, surface, and agent-state hierarchy for session {}",
                self.session_name
            ),
            "mimeType": "application/json"
        })];

        if let Some(workspaces) = tree.get("workspaces").and_then(Value::as_array) {
            for ws in workspaces {
                let ws_name = ws.get("name").and_then(Value::as_str).unwrap_or("workspace");
                let Some(screens) = ws.get("screens").and_then(Value::as_array) else { continue };
                for screen in screens {
                    let Some(panes) = screen.get("panes").and_then(Value::as_array) else {
                        continue;
                    };
                    for pane in panes {
                        let Some(tabs) = pane.get("tabs").and_then(Value::as_array) else {
                            continue;
                        };
                        for tab in tabs {
                            let kind = tab.get("kind").and_then(Value::as_str).unwrap_or("pty");
                            let dead = tab.get("dead").and_then(Value::as_bool).unwrap_or(false);
                            if kind != "pty" || dead {
                                continue;
                            }
                            let Some(surface) = tab.get("surface").and_then(Value::as_u64) else {
                                continue;
                            };
                            let label = tab
                                .get("name")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    tab.get("title")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                })
                                .unwrap_or("pty");
                            resources.push(json!({
                                "uri": ResourceUri::SurfaceScreen { surface }.to_uri_string(),
                                "name": format!("Surface {surface} ({label})"),
                                "description": format!(
                                    "Plain-text screen capture for PTY surface {surface} in workspace {ws_name}"
                                ),
                                "mimeType": "text/plain"
                            }));
                        }
                    }
                }
            }
        }

        Ok(json!({ "resources": resources }))
    }

    fn handle_resources_read(&self, params: &Value) -> Result<Value, (i64, String)> {
        let Some(uri_str) = params.get("uri").and_then(Value::as_str) else {
            return Err((ERR_INVALID_PARAMS, "resources/read requires string \"uri\"".to_string()));
        };
        let uri = ResourceUri::parse(uri_str).map_err(|e| (ERR_INVALID_PARAMS, e))?;

        match uri {
            ResourceUri::SessionTree { session } => {
                if session != self.session_name {
                    return Err((
                        ERR_RESOURCE_NOT_FOUND,
                        format!(
                            "resource not found: session {session:?} does not match connected session {:?}",
                            self.session_name
                        ),
                    ));
                }
                let resp = self
                    .backend
                    .request(json!({ "id": 1, "cmd": "list-workspaces" }), DEFAULT_RPC_TIMEOUT)
                    .map_err(|e| (ERR_INTERNAL, e.display_text()))?;
                let mut data = resp.get("data").cloned().unwrap_or_else(|| json!({}));
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("session".to_string(), json!(self.session_name));
                }
                Ok(json!({
                    "contents": [{
                        "uri": uri_str,
                        "mimeType": "application/json",
                        "text": pretty_json(&data),
                    }]
                }))
            }
            ResourceUri::SurfaceScreen { surface } => {
                let resp = self
                    .backend
                    .request(
                        json!({ "id": 1, "cmd": "read-screen", "surface": surface }),
                        DEFAULT_RPC_TIMEOUT,
                    )
                    .map_err(|e| {
                        let code = if e.message.contains("unknown surface") {
                            ERR_RESOURCE_NOT_FOUND
                        } else {
                            ERR_INTERNAL
                        };
                        (code, e.display_text())
                    })?;
                let text = resp
                    .get("data")
                    .and_then(|d| d.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(json!({
                    "contents": [{
                        "uri": uri_str,
                        "mimeType": "text/plain",
                        "text": text,
                    }]
                }))
            }
        }
    }

    fn handle_resources_subscribe(&mut self, params: &Value) -> Result<Value, (i64, String)> {
        let Some(uri_str) = params.get("uri").and_then(Value::as_str) else {
            return Err((
                ERR_INVALID_PARAMS,
                "resources/subscribe requires string \"uri\"".to_string(),
            ));
        };
        let uri = ResourceUri::parse(uri_str).map_err(|e| (ERR_INVALID_PARAMS, e))?;
        if let ResourceUri::SessionTree { ref session } = uri {
            if session != &self.session_name {
                return Err((
                    ERR_RESOURCE_NOT_FOUND,
                    format!(
                        "resource not found: session {session:?} does not match connected session {:?}",
                        self.session_name
                    ),
                ));
            }
        }

        self.subscriptions.lock().unwrap().insert(uri);
        self.ensure_subscription_thread()?;
        Ok(json!({}))
    }

    fn handle_resources_unsubscribe(&mut self, params: &Value) -> Result<Value, (i64, String)> {
        let Some(uri_str) = params.get("uri").and_then(Value::as_str) else {
            return Err((
                ERR_INVALID_PARAMS,
                "resources/unsubscribe requires string \"uri\"".to_string(),
            ));
        };
        let uri = ResourceUri::parse(uri_str).map_err(|e| (ERR_INVALID_PARAMS, e))?;
        self.subscriptions.lock().unwrap().remove(&uri);
        Ok(json!({}))
    }

    fn ensure_subscription_thread(&mut self) -> Result<(), (i64, String)> {
        if self.sub_alive.load(Ordering::Acquire) {
            return Ok(());
        }
        // Reap any previously exited subscription thread before reconnecting.
        if let Some(handle) = self.sub_thread.take() {
            let _ = handle.join();
        }

        let client = format!("mtyx-mcp-{}", std::process::id());
        let sub = self
            .backend
            .subscribe(&client, SUBSCRIBE_EVENTS, None)
            .map_err(|e| (ERR_INTERNAL, format!("failed to subscribe to mux events: {}", e.display_text())))?;

        let subscriptions = Arc::clone(&self.subscriptions);
        let stdout = Arc::clone(&self.stdout);
        let stop_flag = Arc::clone(&self.stop_flag);
        let sub_alive = Arc::clone(&self.sub_alive);
        let session_name = self.session_name.clone();
        sub_alive.store(true, Ordering::Release);

        let handle = std::thread::Builder::new()
            .name("mtyx-mcp-sub".to_string())
            .spawn(move || {
                subscription_loop(
                    sub,
                    &session_name,
                    &subscriptions,
                    &stdout,
                    &stop_flag,
                );
                sub_alive.store(false, Ordering::Release);
            })
            .map_err(|e| (ERR_INTERNAL, format!("failed to spawn subscription thread: {e}")))?;

        self.sub_thread = Some(handle);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    fn resolve_agent_target_surface(&self, target: &str) -> Result<u64, String> {
        if let Ok(id) = target.parse::<u64>() {
            return Ok(id);
        }
        let resp = self
            .backend
            .request(json!({ "id": 1, "cmd": "list-agents" }), DEFAULT_RPC_TIMEOUT)
            .map_err(|e| e.display_text())?;
        let agents = resp
            .get("data")
            .and_then(|d| d.get("agents"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for agent in agents {
            if agent.get("agent").and_then(Value::as_str) == Some(target) {
                if let Some(id) = agent.get("surface").and_then(Value::as_u64) {
                    return Ok(id);
                }
            }
        }
        Err(format!("unknown agent {target:?}"))
    }

    fn fetch_agent_report(&self, surface: u64) -> Option<Value> {
        let resp = self
            .backend
            .request(
                json!({ "id": 1, "cmd": "list-agents", "surface": surface }),
                DEFAULT_RPC_TIMEOUT,
            )
            .ok()?;
        resp.get("data")
            .and_then(|d| d.get("agents"))
            .and_then(Value::as_array)?
            .first()
            .cloned()
    }

    fn best_effort_read_screen(&self, surface: u64) -> String {
        self.backend
            .request(
                json!({ "id": 1, "cmd": "read-screen", "surface": surface }),
                DEFAULT_RPC_TIMEOUT,
            )
            .ok()
            .and_then(|r| r.get("data").and_then(|d| d.get("text")).and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default()
    }

    fn locate_surface(&self, surface_id: u64) -> (Option<u64>, Option<u64>) {
        let Ok(resp) = self
            .backend
            .request(json!({ "id": 1, "cmd": "list-workspaces" }), DEFAULT_RPC_TIMEOUT)
        else {
            return (None, None);
        };
        let Some(workspaces) =
            resp.get("data").and_then(|d| d.get("workspaces")).and_then(Value::as_array)
        else {
            return (None, None);
        };
        for ws in workspaces {
            let wid = ws.get("id").and_then(Value::as_u64);
            let Some(screens) = ws.get("screens").and_then(Value::as_array) else { continue };
            for screen in screens {
                let Some(panes) = screen.get("panes").and_then(Value::as_array) else { continue };
                for pane in panes {
                    let pid = pane.get("id").and_then(Value::as_u64);
                    let Some(tabs) = pane.get("tabs").and_then(Value::as_array) else { continue };
                    if tabs.iter().any(|t| t.get("surface").and_then(Value::as_u64) == Some(surface_id))
                    {
                        return (pid, wid);
                    }
                }
            }
        }
        (None, None)
    }

    fn active_surface_of_pane(&self, pane_id: u64) -> Option<u64> {
        let resp = self
            .backend
            .request(json!({ "id": 1, "cmd": "list-workspaces" }), DEFAULT_RPC_TIMEOUT)
            .ok()?;
        let workspaces =
            resp.get("data").and_then(|d| d.get("workspaces")).and_then(Value::as_array)?;
        for ws in workspaces {
            let Some(screens) = ws.get("screens").and_then(Value::as_array) else { continue };
            for screen in screens {
                let Some(panes) = screen.get("panes").and_then(Value::as_array) else { continue };
                for pane in panes {
                    if pane.get("id").and_then(Value::as_u64) != Some(pane_id) {
                        continue;
                    }
                    let tabs = pane.get("tabs").and_then(Value::as_array)?;
                    let idx = pane.get("active_tab").and_then(Value::as_u64).unwrap_or(0) as usize;
                    return tabs
                        .get(idx)
                        .or_else(|| tabs.first())
                        .and_then(|t| t.get("surface"))
                        .and_then(Value::as_u64);
                }
            }
        }
        None
    }

    /// Ensure a pane exists whose active tab sits in `cwd` (if supplied) so
    /// `pane-worktree-create` resolves the intended repository.
    /// Returns `(pane_id, optional_bootstrap_surface_id, optional_workspace_id)`.
    fn ensure_pane_for_worktree(
        &self,
        workspace: Option<&str>,
        pane: Option<u64>,
        cwd: Option<&str>,
    ) -> Result<(u64, Option<u64>, Option<u64>), RpcError> {
        if let Some(ws) = workspace {
            let ws_resp = self.backend.request(
                json!({ "id": 1, "cmd": "new-workspace", "name": ws }),
                DEFAULT_RPC_TIMEOUT,
            )?;
            let initial_sid = ws_resp
                .get("data")
                .and_then(|d| d.get("surface"))
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::server(None, "new-workspace reply missing surface id"))?;
            let (pid, wid) = self.locate_surface(initial_sid);
            let pid = pid.ok_or_else(|| {
                RpcError::server(None, "could not locate pane for newly created workspace")
            })?;
            if let Some(dir) = cwd {
                let tab_resp = self.backend.request(
                    json!({ "id": 1, "cmd": "new-tab", "pane": pid, "cwd": dir }),
                    DEFAULT_RPC_TIMEOUT,
                )?;
                let tab_sid = tab_resp
                    .get("data")
                    .and_then(|d| d.get("surface"))
                    .and_then(Value::as_u64)
                    .unwrap_or(initial_sid);
                if tab_sid != initial_sid {
                    let _ = self.backend.request(
                        json!({ "id": 1, "cmd": "close-surface", "surface": initial_sid }),
                        DEFAULT_RPC_TIMEOUT,
                    );
                }
                return Ok((pid, Some(tab_sid), wid));
            }
            return Ok((pid, Some(initial_sid), wid));
        }

        if let Some(pid) = pane {
            if let Some(dir) = cwd {
                let tab_resp = self.backend.request(
                    json!({ "id": 1, "cmd": "new-tab", "pane": pid, "cwd": dir }),
                    DEFAULT_RPC_TIMEOUT,
                )?;
                let sid = tab_resp
                    .get("data")
                    .and_then(|d| d.get("surface"))
                    .and_then(Value::as_u64);
                let (_, wid) = sid.map(|s| self.locate_surface(s)).unwrap_or((Some(pid), None));
                return Ok((pid, sid, wid));
            }
            return Ok((pid, None, None));
        }

        let mut tab_req = json!({ "id": 1, "cmd": "new-tab" });
        if let Some(dir) = cwd {
            tab_req["cwd"] = json!(dir);
        }
        let tab_resp = self.backend.request(tab_req, DEFAULT_RPC_TIMEOUT)?;
        let sid = tab_resp
            .get("data")
            .and_then(|d| d.get("surface"))
            .and_then(Value::as_u64)
            .ok_or_else(|| RpcError::server(None, "new-tab reply missing surface id"))?;
        let (pid, wid) = self.locate_surface(sid);
        let pid = pid.ok_or_else(|| {
            RpcError::server(None, "could not locate pane for newly created tab")
        })?;
        Ok((pid, Some(sid), wid))
    }
}

fn subscription_loop<W: Write + Send>(
    mut sub: SubscriptionStream,
    session_name: &str,
    subscriptions: &Arc<Mutex<HashSet<ResourceUri>>>,
    stdout: &Arc<Mutex<W>>,
    stop_flag: &Arc<AtomicBool>,
) {
    // Emit any notifications that arrived during initial replay before the subscribe ack.
    for ev in &sub.initial_events {
        if stop_flag.load(Ordering::Acquire) {
            return;
        }
        if emit_resource_updates(ev, session_name, subscriptions, stdout).is_err() {
            return;
        }
    }

    let mut buf = String::new();
    loop {
        if stop_flag.load(Ordering::Acquire) || crate::shutdown_requested() {
            break;
        }
        buf.clear();
        match sub.reader.read_line(&mut buf) {
            Ok(0) => break,
            Ok(_) => {
                let Ok(ev) = serde_json::from_str::<Value>(&buf) else { continue };
                if emit_resource_updates(&ev, session_name, subscriptions, stdout).is_err() {
                    break;
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
}

fn emit_resource_updates<W: Write + Send>(
    event: &Value,
    session_name: &str,
    subscriptions: &Arc<Mutex<HashSet<ResourceUri>>>,
    stdout: &Arc<Mutex<W>>,
) -> io::Result<()> {
    let uris = {
        let guard = subscriptions.lock().unwrap();
        matching_subscribed_uris(event, session_name, &guard)
    };
    for uri in uris {
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/resources/updated",
            "params": { "uri": uri }
        });
        write_json_line(stdout, &notif)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// JSON-RPC & argument helpers
// ---------------------------------------------------------------------------

enum ToolOutput {
    Ok(String),
    ToolError(String),
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn tool_success_result(text: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false,
    })
}

fn tool_error_result(text: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": true,
    })
}

fn write_json_line<W: Write>(writer: &Arc<Mutex<W>>, value: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    bytes.push(b'\n');
    let mut guard = writer.lock().unwrap();
    guard.write_all(&bytes)?;
    guard.flush()
}

fn pretty_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn tail_lines(text: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let mut lines: Vec<&str> = text.lines().collect();
    while matches!(lines.last(), Some(last) if last.trim().is_empty()) {
        lines.pop();
    }
    if lines.len() > n {
        lines.drain(..lines.len() - n);
    }
    lines.join("\n")
}

fn req_u64(args: &Value, key: &str) -> Result<u64, (i64, String)> {
    match args.get(key) {
        Some(v) => v.as_u64().ok_or_else(|| {
            (ERR_INVALID_PARAMS, format!("parameter {key:?} must be a non-negative integer"))
        }),
        None => Err((ERR_INVALID_PARAMS, format!("missing required parameter {key:?}"))),
    }
}

fn opt_u64(args: &Value, key: &str) -> Result<Option<u64>, (i64, String)> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().map(Some).ok_or_else(|| {
            (ERR_INVALID_PARAMS, format!("parameter {key:?} must be a non-negative integer"))
        }),
    }
}

fn opt_usize(args: &Value, key: &str) -> Result<Option<usize>, (i64, String)> {
    opt_u64(args, key)?
        .map(|v| {
            usize::try_from(v).map_err(|_| {
                (ERR_INVALID_PARAMS, format!("parameter {key:?} is out of range"))
            })
        })
        .transpose()
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, (i64, String)> {
    match args.get(key) {
        Some(v) => v
            .as_str()
            .ok_or_else(|| (ERR_INVALID_PARAMS, format!("parameter {key:?} must be a string"))),
        None => Err((ERR_INVALID_PARAMS, format!("missing required parameter {key:?}"))),
    }
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, (i64, String)> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| (ERR_INVALID_PARAMS, format!("parameter {key:?} must be a string"))),
    }
}

fn opt_bool(args: &Value, key: &str) -> Result<Option<bool>, (i64, String)> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| (ERR_INVALID_PARAMS, format!("parameter {key:?} must be a boolean"))),
    }
}

/// Resolve `target` (string or integer) or fallback `surface` (integer) to a target string.
fn req_target(args: &Value) -> Result<String, (i64, String)> {
    if let Some(t) = args.get("target") {
        if let Some(s) = t.as_str() {
            if !s.is_empty() {
                return Ok(s.to_string());
            }
            return Err((ERR_INVALID_PARAMS, "parameter \"target\" must not be empty".to_string()));
        }
        if let Some(n) = t.as_u64() {
            return Ok(n.to_string());
        }
        return Err((
            ERR_INVALID_PARAMS,
            "parameter \"target\" must be a string or non-negative integer".to_string(),
        ));
    }
    if let Some(s) = args.get("surface") {
        if let Some(n) = s.as_u64() {
            return Ok(n.to_string());
        }
        return Err((
            ERR_INVALID_PARAMS,
            "parameter \"surface\" must be a non-negative integer".to_string(),
        ));
    }
    Err((ERR_INVALID_PARAMS, "missing required parameter \"target\" (or \"surface\")".to_string()))
}

fn parse_target_statuses(args: &Value) -> Result<Vec<String>, (i64, String)> {
    let valid = |s: &str| matches!(s, "idle" | "working" | "blocked" | "done" | "unknown");
    let mut out = Vec::new();
    if let Some(st) = args.get("status").filter(|v| !v.is_null()) {
        let Some(s) = st.as_str() else {
            return Err((ERR_INVALID_PARAMS, "parameter \"status\" must be a string".to_string()));
        };
        if !valid(s) {
            return Err((
                ERR_INVALID_PARAMS,
                format!("bad status {s:?} (want idle, working, blocked, done, or unknown)"),
            ));
        }
        out.push(s.to_string());
    }
    if let Some(list) = args.get("statuses").filter(|v| !v.is_null()) {
        let Some(arr) = list.as_array() else {
            return Err((
                ERR_INVALID_PARAMS,
                "parameter \"statuses\" must be an array of strings".to_string(),
            ));
        };
        for item in arr {
            let Some(s) = item.as_str() else {
                return Err((
                    ERR_INVALID_PARAMS,
                    "parameter \"statuses\" entries must be strings".to_string(),
                ));
            };
            if !valid(s) {
                return Err((
                    ERR_INVALID_PARAMS,
                    format!("bad status {s:?} (want idle, working, blocked, done, or unknown)"),
                ));
            }
            if !out.iter().any(|existing| existing == s) {
                out.push(s.to_string());
            }
        }
    }
    if out.is_empty() {
        return Err((
            ERR_INVALID_PARAMS,
            "missing required parameter \"status\" or \"statuses\"".to_string(),
        ));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct MockBackend {
        requests: Arc<Mutex<Vec<Value>>>,
        handler: Box<dyn Fn(&Value) -> Result<Value, RpcError> + Send + Sync>,
        sub_lines: Arc<Mutex<Vec<String>>>,
    }

    impl MockBackend {
        fn new(handler: impl Fn(&Value) -> Result<Value, RpcError> + Send + Sync + 'static) -> Self {
            Self {
                requests: Arc::new(Mutex::new(Vec::new())),
                handler: Box::new(handler),
                sub_lines: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn with_sub_lines(self, lines: Vec<String>) -> Self {
            *self.sub_lines.lock().unwrap() = lines;
            self
        }
    }

    impl MuxBackend for MockBackend {
        fn request(&self, req: Value, _timeout: Duration) -> Result<Value, RpcError> {
            self.requests.lock().unwrap().push(req.clone());
            (self.handler)(&req)
        }

        fn subscribe(
            &self,
            client: &str,
            events: &[&str],
            surfaces: Option<&[u64]>,
        ) -> Result<SubscriptionStream, RpcError> {
            self.requests
                .lock()
                .unwrap()
                .push(build_subscribe_request(client, events, surfaces));
            let joined = self.sub_lines.lock().unwrap().join("\n") + "\n";
            Ok(SubscriptionStream {
                reader: Box::new(Cursor::new(joined.into_bytes())),
                initial_events: Vec::new(),
            })
        }
    }

    fn make_server(
        backend: MockBackend,
        read_only: bool,
    ) -> (McpServer<MockBackend, Vec<u8>>, Arc<Mutex<Vec<u8>>>) {
        let out = Arc::new(Mutex::new(Vec::new()));
        let identify = json!({
            "app": "mtyx",
            "version": mux_core::VERSION,
            "protocol": 9,
            "session": "dev",
            "capabilities": {
                "input-ack": true,
                "filtered-subscribe": true,
                "list-notifications": true,
            }
        });
        let server = McpServer::new(backend, "dev".to_string(), identify, read_only, Arc::clone(&out));
        (server, out)
    }

    #[test]
    fn parse_mcp_args_handles_flags_before_and_after_subcommand() {
        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse_mcp_args(&s(&["mcp", "--session", "work", "--read-only"]), 0).unwrap(),
            McpArgs {
                session: Some("work".into()),
                socket: None,
                read_only: true,
                help: false,
            }
        );
        assert_eq!(
            parse_mcp_args(&s(&["--socket=/tmp/a.sock", "mcp"]), 1).unwrap(),
            McpArgs {
                session: None,
                socket: Some(PathBuf::from("/tmp/a.sock")),
                read_only: false,
                help: false,
            }
        );
        assert!(parse_mcp_args(&s(&["mcp", "--session", "a", "--socket", "/tmp/b"]), 0).is_err());
        assert!(parse_mcp_args(&s(&["mcp", "--bogus"]), 0).is_err());
    }

    #[test]
    fn resource_uri_parser_accepts_valid_and_rejects_malformed() {
        assert_eq!(
            ResourceUri::parse("mtyx://session/main/tree").unwrap(),
            ResourceUri::SessionTree { session: "main".into() }
        );
        assert_eq!(
            ResourceUri::parse("mtyx://surface/42/screen").unwrap(),
            ResourceUri::SurfaceScreen { surface: 42 }
        );
        for bad in [
            "mtyx://session//tree",
            "mtyx://session/a/b/tree",
            "mtyx://surface/abc/screen",
            "mtyx://surface/-1/screen",
            "http://example.com",
            "mtyx://unknown/1/screen",
        ] {
            assert!(ResourceUri::parse(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn initialize_uses_mux_core_version_and_negotiates_protocol() {
        let backend = MockBackend::new(|_| Ok(json!({ "ok": true, "data": {} })));
        let (mut server, _) = make_server(backend, false);

        let resp = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#)
            .unwrap();
        assert_eq!(resp["id"], json!(1));
        assert_eq!(resp["result"]["protocolVersion"], json!("2024-11-05"));
        assert_eq!(resp["result"]["serverInfo"]["name"], json!("mtyx"));
        assert_eq!(resp["result"]["serverInfo"]["version"], json!(mux_core::VERSION));
        assert_eq!(resp["result"]["capabilities"]["resources"]["subscribe"], json!(true));

        // notifications/initialized produces no response.
        assert!(server
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none());

        // ping returns empty object.
        let pong = server
            .handle_line(r#"{"jsonrpc":"2.0","id":"p1","method":"ping"}"#)
            .unwrap();
        assert_eq!(pong, json!({"jsonrpc": "2.0", "id": "p1", "result": {}}));
    }

    #[test]
    fn read_only_mode_hides_and_rejects_all_write_tools() {
        let backend = MockBackend::new(|_| Ok(json!({ "ok": true, "data": {} })));
        let requests = Arc::clone(&backend.requests);
        let (mut rw_server, _) = make_server(backend, false);

        let rw_list = rw_server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .unwrap();
        let rw_names: Vec<&str> = rw_list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(rw_names.len(), 9);
        assert!(rw_names.contains(&"spawn_agent"));
        assert!(rw_names.contains(&"prompt_agent"));
        assert!(rw_names.contains(&"send_input"));

        let ro_backend = MockBackend::new(|_| Ok(json!({ "ok": true, "data": {} })));
        let ro_requests = Arc::clone(&ro_backend.requests);
        let (mut ro_server, _) = make_server(ro_backend, true);

        let ro_list = ro_server
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .unwrap();
        let ro_names: Vec<&str> = ro_list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(ro_names.len(), 6);
        for write_tool in WRITE_TOOLS {
            assert!(!ro_names.contains(write_tool), "{write_tool} must be hidden in --read-only");
            let call = json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": { "name": write_tool, "arguments": { "surface": 1, "text": "hi" } }
            });
            let resp = ro_server.handle_line(&call.to_string()).unwrap();
            assert!(resp.get("error").is_some(), "{write_tool} must return JSON-RPC error");
            assert_eq!(resp["error"]["code"], json!(ERR_READ_ONLY));
            assert!(resp["error"]["message"].as_str().unwrap().contains("--read-only"));
        }
        assert!(ro_requests.lock().unwrap().is_empty(), "rejected write tools must never hit daemon");
        let _ = requests;
    }

    #[test]
    fn jsonrpc_framing_and_error_handling() {
        let backend = MockBackend::new(|_| Ok(json!({ "ok": true, "data": {} })));
        let (mut server, _) = make_server(backend, false);

        // Parse error.
        let parse_err = server.handle_line("{not json").unwrap();
        assert_eq!(parse_err["error"]["code"], json!(ERR_PARSE));
        assert!(parse_err["id"].is_null());

        // Non-object request.
        let arr_err = server.handle_line("[1, 2]").unwrap();
        assert_eq!(arr_err["error"]["code"], json!(ERR_INVALID_REQUEST));

        // Unknown method.
        let method_err = server
            .handle_line(r#"{"jsonrpc":"2.0","id":7,"method":"nope/method"}"#)
            .unwrap();
        assert_eq!(method_err["id"], json!(7));
        assert_eq!(method_err["error"]["code"], json!(ERR_METHOD_NOT_FOUND));

        // Unknown tool.
        let tool_err = server
            .handle_line(r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"bogus"}}"#)
            .unwrap();
        assert_eq!(tool_err["error"]["code"], json!(ERR_INVALID_PARAMS));

        // Unknown notification gets no response.
        assert!(server.handle_line(r#"{"jsonrpc":"2.0","method":"notifications/other"}"#).is_none());
    }

    #[test]
    fn list_notifications_uses_wire_contract_and_handles_both_envelopes() {
        let backend = MockBackend::new(|req| {
            assert_eq!(req["cmd"], json!("list-notifications"));
            assert_eq!(req["surface"], json!(5));
            assert_eq!(req["unread_only"], json!(true));
            Ok(json!({
                "ok": true,
                "data": {
                    "notifications": [{
                        "id": 1,
                        "surface": 5,
                        "title": "Done",
                        "body": "Tests passed",
                        "timestamp_ms": 123456,
                        "unread": true
                    }]
                }
            }))
        });
        let (mut server, _) = make_server(backend, true);

        let resp = server
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_notifications","arguments":{"surface":5,"unread_only":true}}}"#)
            .unwrap();
        assert_eq!(resp["result"]["isError"], json!(false));
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["notifications"][0]["title"], json!("Done"));
    }

    #[test]
    fn subscription_routing_filters_extra_events_and_matches_uris() {
        let mut subs = HashSet::new();
        subs.insert(ResourceUri::SessionTree { session: "dev".into() });
        subs.insert(ResourceUri::SurfaceScreen { surface: 7 });

        // High-volume surface-output is ignored client-side too.
        let output_ev = json!({"event": "surface-output", "surface": 7});
        assert!(matching_subscribed_uris(&output_ev, "dev", &subs).is_empty());

        // tree-changed notifies only session tree.
        let tree_ev = json!({"event": "tree-changed"});
        assert_eq!(
            matching_subscribed_uris(&tree_ev, "dev", &subs),
            vec!["mtyx://session/dev/tree"]
        );

        // agent-state-changed on surface 7 notifies both tree and surface 7.
        let agent_ev = json!({"event": "agent-state-changed", "surface": 7, "state": "blocked"});
        assert_eq!(
            matching_subscribed_uris(&agent_ev, "dev", &subs),
            vec!["mtyx://session/dev/tree", "mtyx://surface/7/screen"]
        );

        // notification on unsubscribed surface 9 notifies only session tree.
        let notif_ev = json!({"event": "notification", "surface": 9, "id": 1});
        assert_eq!(
            matching_subscribed_uris(&notif_ev, "dev", &subs),
            vec!["mtyx://session/dev/tree"]
        );
    }

    #[test]
    fn subscribe_emits_resource_updated_notifications_via_stdout_mutex() {
        let backend = MockBackend::new(|_| Ok(json!({ "ok": true, "data": {} }))).with_sub_lines(vec![
            json!({"event": "surface-output", "surface": 3}).to_string(),
            json!({"event": "agent-state-changed", "surface": 3, "state": "done"}).to_string(),
            json!({"event": "tree-changed"}).to_string(),
        ]);
        let requests = Arc::clone(&backend.requests);
        let (mut server, out) = make_server(backend, false);

        let sub_resp = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"resources/subscribe","params":{"uri":"mtyx://surface/3/screen"}}"#)
            .unwrap();
        assert_eq!(sub_resp["result"], json!({}));

        // Verify filtered subscribe wire payload was sent.
        let sent = requests.lock().unwrap();
        assert_eq!(sent[0]["cmd"], json!("subscribe"));
        assert_eq!(
            sent[0]["events"],
            json!([
                "agent-state-changed",
                "notification",
                "osc-notification",
                "surface-exited",
                "tree-changed"
            ])
        );
        drop(sent);

        // Join the mock subscription thread (EOF ends it promptly).
        if let Some(h) = server.sub_thread.take() {
            h.join().unwrap();
        }

        let written = String::from_utf8(out.lock().unwrap().clone()).unwrap();
        let lines: Vec<Value> = written
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["method"], json!("notifications/resources/updated"));
        assert_eq!(lines[0]["params"]["uri"], json!("mtyx://surface/3/screen"));
    }

    #[test]
    fn send_input_defaults_to_confirm_true_and_gates_legacy_daemon() {
        let out = Arc::new(Mutex::new(Vec::new()));
        let backend = MockBackend::new(|_| Ok(json!({ "ok": true, "data": {} })));
        let legacy_identify = json!({ "app": "mtyx", "protocol": 6, "session": "dev" });
        let mut server = McpServer::new(backend, "dev".into(), legacy_identify, false, out);

        let resp = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"send_input","arguments":{"surface":1,"text":"hi"}}}"#)
            .unwrap();
        assert_eq!(resp["result"]["isError"], json!(true));
        let msg = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(msg.contains("legacy_host_receipt_rejected"), "got: {msg}");
    }

    #[test]
    fn read_screen_tails_lines_ignoring_trailing_blanks() {
        let backend = MockBackend::new(|_| {
            Ok(json!({ "ok": true, "data": { "text": "l1\nl2\nl3\n\n  \n" } }))
        });
        let (mut server, _) = make_server(backend, true);
        let resp = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_screen","arguments":{"surface":1,"lines":2}}}"#)
            .unwrap();
        assert_eq!(resp["result"]["content"][0]["text"], json!("l2\nl3"));
    }
}
