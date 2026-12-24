//! Golden wire-shape contract tests (issue: top-4 queue, D1).
//!
//! These pin the RESPONSE SHAPE — envelope plus the key names and JSON
//! types of each read-only verb family — so the socket contract cannot
//! drift silently. Values are deliberately not asserted (a session name,
//! version string, or screen text is expected to vary); only the shape
//! is. The source of truth is the handlers in `mux-core/src/server.rs`;
//! every assertion below was read off the handler, not invented.
//!
//! Deliberately deterministic: a stub PTY (`/bin/cat`) and no screen
//! timing, so a green run means the wire shape held, not that a race
//! happened to resolve.

#![cfg(unix)] // exercises unix PTY and AF_UNIX machinery

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use mux_core::platform::transport;
use mux_core::{Mux, MuxEvent, PipeTransport, SurfaceOptions, SUBSCRIBER_QUEUE_CAPACITY};
use serde_json::{json, Value};

fn wait_for<T>(mut f: impl FnMut() -> Option<T>, timeout: Duration) -> Option<T> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some(v) = f() {
            return Some(v);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

fn unique_session(prefix: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("{prefix}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Point `XDG_RUNTIME_DIR` at a throwaway dir before any `serve(.., None)`:
/// the default (`platform::runtime_dir()`) is the operator's real
/// `/run/user/<uid>/mtyx-<uid>/` on a dev box, and tests must never touch it.
/// One dir per test binary; `serve()` re-reads the env on every call.
fn isolate_runtime_dir() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("mtyx-core-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
    });
}

fn connect(path: &Path) -> Box<dyn transport::Stream> {
    transport::connect(path).unwrap()
}

/// One request → one response on a fresh connection (the `mtyx` CLI shape).
fn rpc(socket: &Path, request: Value) -> Value {
    let stream = connect(socket);
    let mut writer = stream.try_clone_box().unwrap();
    let mut reader = BufReader::new(stream);
    let _ = reader.get_ref().set_read_timeout(Some(Duration::from_secs(20)));
    writeln!(writer, "{}", serde_json::to_string(&request).unwrap()).unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

/// Every response must carry `ok: true` and echo the request id.
fn assert_envelope(resp: &Value, id: u64) {
    assert_eq!(resp["id"], json!(id), "id must echo the request id: {resp}");
    assert_eq!(resp["ok"], json!(true), "expected ok:true: {resp}");
    assert!(resp.get("error").is_none(), "unexpected error field: {resp}");
}

/// A live PTY-free mux (issue #215) with one default workspace, plus its
/// control socket: the wire-shape tests need surfaces in the tree and
/// nothing from a child process, so none is spawned. RAII guard: dropping
/// it removes the session's `.sock`/`.pid` pair (issue #136 — this suite
/// used to leak one session per test).
struct WireServer {
    mux: std::sync::Arc<Mux>,
    sock: std::path::PathBuf,
    surface: u64,
}

impl Drop for WireServer {
    fn drop(&mut self) {
        mux_core::server::cleanup(&self.sock);
    }
}

fn mux_with_workspace(prefix: &str) -> WireServer {
    isolate_runtime_dir();
    serve_with_workspace(Mux::new(
        unique_session(prefix),
        PipeTransport::new().options(SurfaceOptions::default()),
    ))
}

/// Same isolated runtime + RAII session as [`mux_with_workspace`], but the
/// seeded workspace runs an arbitrary command — used to drive real PTY
/// output (e.g. the OSC 7501 fixture) through the reader/watcher path.
fn mux_with_command(prefix: &str, command: Vec<String>) -> WireServer {
    isolate_runtime_dir();
    serve_with_workspace(Mux::new(
        unique_session(prefix),
        SurfaceOptions {
            // A stub child so nothing depends on the user's login shell.
            command: Some(command),
            ..Default::default()
        },
    ))
}

/// Shared tail of both fixtures: seed one workspace, bind the socket.
fn serve_with_workspace(mux: std::sync::Arc<Mux>) -> WireServer {
    let surface = mux.new_workspace(None, None).unwrap();
    let sock = mux_core::server::serve(mux.clone(), None).unwrap();
    WireServer { mux, sock, surface: surface.id }
}

/// First pane id from the live tree, for verbs that target a pane.
fn first_pane(sock: &Path) -> u64 {
    let tree = rpc(sock, json!({"id": 1, "cmd": "list-workspaces"}));
    tree["data"]["workspaces"][0]["screens"][0]["panes"][0]["id"]
        .as_u64()
        .expect("workspace must expose a pane id")
}

#[test]
fn identify_envelope_and_data_shape() {
    let server = mux_with_workspace("wire-identify");
    let resp = rpc(&server.sock, json!({"id": 7, "cmd": "identify"}));
    assert_envelope(&resp, 7);

    let data = &resp["data"];
    assert!(data.is_object(), "identify data must be an object: {resp}");
    assert!(data["app"].is_string(), "app must be a string: {data}");
    assert!(data["version"].is_string(), "version must be a string: {data}");
    assert!(data["protocol"].is_number(), "protocol must be a number: {data}");
    assert_eq!(
        data["protocol"].as_u64(),
        Some(u64::from(mux_core::server::PROTOCOL_VERSION)),
        "identify protocol must match PROTOCOL_VERSION: {data}"
    );
    assert!(data["session"].is_string(), "session must be a string: {data}");
    assert!(data["pid"].is_number(), "pid must be a number: {data}");
    let capabilities = &data["capabilities"];
    assert!(capabilities.is_object(), "capabilities must be an object: {data}");
    assert!(
        capabilities["input-ack"].is_boolean(),
        "capabilities.input-ack must be a bool: {capabilities}"
    );
    // Issue #176: additive boolean capability for in-band OSC 7501 agent
    // status (no `PROTOCOL_VERSION` bump; peers discover support here).
    assert!(
        capabilities["osc7501"].is_boolean(),
        "capabilities.osc7501 must be a bool: {capabilities}"
    );
    // Issue #213: additive control-verb capabilities (no `PROTOCOL_VERSION`
    // bump; peers discover the verbs here).
    for key in ["reload-config", "window-title", "scroll-changed"] {
        assert!(
            capabilities[key].is_boolean(),
            "capabilities.{key} must be a bool (issue #213): {capabilities}"
        );
    }
    // Issue #214 additive: the `respawn` verb rides its own capability
    // key exactly like #213's verbs (no `PROTOCOL_VERSION` bump).
    assert!(
        capabilities["respawn"].is_boolean(),
        "capabilities.respawn must be a bool (issue #214): {capabilities}"
    );
    // Additive capabilities for `list-notifications` and filtered `subscribe`.
    assert_eq!(
        capabilities["list-notifications"],
        json!(true),
        "capabilities.list-notifications must be true: {capabilities}"
    );
    assert_eq!(
        capabilities["filtered-subscribe"],
        json!(true),
        "capabilities.filtered-subscribe must be true: {capabilities}"
    );
    // Issue #195 additive reply key (no protocol bump, no capability: the
    // stalled stream is told with the existing `status` event).
    assert!(
        data["dropped_events"].is_u64(),
        "dropped_events must be a non-negative integer (issue #195): {data}"
    );
}

/// Issue #213: open a dedicated `subscribe` stream. The `{}` reply may be
/// preceded by replayed/live event lines on the same connection, so skip
/// every line carrying `event` until the reply whose `id` matches.
fn subscribe_events(socket: &Path, id: u64) -> BufReader<Box<dyn transport::Stream>> {
    let stream = connect(socket);
    let mut writer = stream.try_clone_box().unwrap();
    let mut reader = BufReader::new(stream);
    let _ = reader.get_ref().set_read_timeout(Some(Duration::from_secs(10)));
    writeln!(
        writer,
        "{}",
        serde_json::to_string(&json!({"id": id, "cmd": "subscribe"})).unwrap()
    )
    .unwrap();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("subscribe reply must arrive");
        assert!(n > 0, "subscribe stream closed before its reply");
        let value: Value = serde_json::from_str(&line).unwrap();
        if value.get("event").is_none() {
            assert_envelope(&value, id);
            return reader;
        }
    }
}

/// Read event lines until `pred` matches, returning the matched event.
fn read_event_until(
    reader: &mut BufReader<Box<dyn transport::Stream>>,
    mut pred: impl FnMut(&Value) -> bool,
) -> Value {
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("event line must arrive");
        assert!(n > 0, "event stream closed before the expected event");
        let value: Value = serde_json::from_str(&line).unwrap();
        if value.get("event").is_some() && pred(&value) {
            return value;
        }
    }
}

/// Assert a JSON object's exact key set (order-insensitive).
fn assert_key_set(value: &Value, expected: &[&str]) {
    let object = value.as_object().unwrap_or_else(|| panic!("expected an object: {value}"));
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut expected = expected.to_vec();
    expected.sort_unstable();
    assert_eq!(keys, expected, "unexpected key set: {value}");
}

/// Issue #176: the OSC 7501 tier is a real wire value. A pane emitting the
/// sequence through its own PTY reports at `source: "osc7501"` in both the
/// `list-agents` record and the `list-workspaces` per-tab `agent_source`
/// snapshot. A direct `report-agent` is deliberately NOT used: the value
/// under test is the one parsed out of raw PTY bytes.
#[test]
fn osc7501_source_value_is_pinned_in_agent_and_workspace_payloads() {
    let server = mux_with_command(
        "wire-osc7501",
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            // Alternate working/waiting so the record exists for the whole
            // 10s polling budget regardless of when the RPC lands.
            "while true; do printf '\\033]7501;state=working:app=wire-agent\\033\\\\'; \
             sleep 1; printf '\\033]7501;state=waiting\\033\\\\'; sleep 1; done"
                .to_string(),
        ],
    );

    let agent = wait_for(
        || {
            let resp = rpc(&server.sock, json!({"id": 20, "cmd": "list-agents"}));
            resp["data"]["agents"].as_array()?.iter().find_map(|agent| {
                (agent["surface"].as_u64() == Some(server.surface)
                    && agent["source"].as_str() == Some("osc7501"))
                .then(|| agent.clone())
            })
        },
        Duration::from_secs(10),
    )
    .expect("list-agents record must carry source osc7501");
    assert_eq!(agent["source"], json!("osc7501"));
    assert!(agent["state"].is_string(), "state must be a string: {agent}");
    assert_eq!(agent["agent"], json!("wire-agent"), "app= populates the record name");
    assert!(agent["updated_at_ms"].is_number(), "updated_at_ms must be a number: {agent}");
    assert!(agent["state_seq"].is_number(), "state_seq must be a number: {agent}");

    let source = wait_for(
        || {
            let resp = rpc(&server.sock, json!({"id": 21, "cmd": "list-workspaces"}));
            for workspace in resp["data"]["workspaces"].as_array()? {
                for screen in workspace["screens"].as_array()? {
                    for pane in screen["panes"].as_array()? {
                        for tab in pane["tabs"].as_array()? {
                            if tab["surface"].as_u64() == Some(server.surface) {
                                return tab["agent_source"].as_str().map(str::to_string);
                            }
                        }
                    }
                }
            }
            None
        },
        Duration::from_secs(10),
    )
    .expect("list-workspaces agent_source must be osc7501");
    assert_eq!(source, "osc7501");
}

#[test]
fn list_workspaces_shape() {
    let server = mux_with_workspace("wire-list-ws");
    let resp = rpc(&server.sock, json!({"id": 2, "cmd": "list-workspaces"}));
    assert_envelope(&resp, 2);

    let workspaces = &resp["data"]["workspaces"];
    let workspaces = workspaces.as_array().expect("data.workspaces must be an array");
    assert!(!workspaces.is_empty(), "expected the seeded workspace: {resp}");

    let ws = &workspaces[0];
    assert!(ws["id"].is_number(), "workspace id must be a number: {ws}");
    assert!(ws["name"].is_string(), "workspace name must be a string: {ws}");
    let screens = ws["screens"].as_array().expect("workspace screens must be an array");
    assert!(!screens.is_empty(), "expected a screen: {ws}");
    assert!(screens[0]["panes"].is_array(), "screen panes must be an array: {ws}");
    assert!(screens[0]["panes"][0]["id"].is_number(), "pane id must be a number: {ws}");
}

#[test]
fn get_resolved_config_shape() {
    let server = mux_with_workspace("wire-chrome");

    // No chrome registered yet: the handler substitutes an empty object.
    let resp = rpc(&server.sock, json!({"id": 3, "cmd": "get-resolved-config"}));
    assert_envelope(&resp, 3);
    assert!(resp["data"].is_object(), "get-resolved-config data must be an object: {resp}");

    // Registered chrome is passed through verbatim (the TUI owns the keys;
    // the wire contract is "an opaque object", so we pin round-tripping
    // rather than inventing a schema the server does not enforce).
    let chrome = json!({"theme": "dark", "tabs": {}, "sidebar": {}, "keys": []});
    server.mux.set_resolved_chrome(chrome.clone());
    let resp = rpc(&server.sock, json!({"id": 4, "cmd": "get-resolved-config"}));
    assert_envelope(&resp, 4);
    assert_eq!(resp["data"], chrome, "resolved chrome must round-trip verbatim");
}

#[test]
fn list_agents_shape() {
    let server = mux_with_workspace("wire-list-agents");
    let resp = rpc(&server.sock, json!({"id": 5, "cmd": "list-agents"}));
    assert_envelope(&resp, 5);
    assert!(resp["data"]["agents"].is_array(), "data.agents must be an array: {resp}");
}

#[test]
fn agent_pattern_list_shape() {
    let server = mux_with_workspace("wire-patterns");
    let resp = rpc(&server.sock, json!({"id": 6, "cmd": "agent-pattern-list"}));
    assert_envelope(&resp, 6);
    let patterns = resp["data"]["patterns"].as_array().expect("data.patterns must be an array");
    if let Some(pattern) = patterns.first() {
        assert!(pattern["name"].is_string(), "pattern name must be a string: {pattern}");
        assert!(pattern["kind"].is_string(), "pattern kind must be a string: {pattern}");
        assert!(pattern["pattern"].is_string(), "pattern pattern must be a string: {pattern}");
        assert!(pattern["confidence"].is_string(), "pattern confidence: {pattern}");
        assert!(pattern["case_insensitive"].is_boolean(), "pattern case_insensitive: {pattern}");
    }
}

#[test]
fn pane_worktree_list_shape() {
    let server = mux_with_workspace("wire-worktrees");
    let pane = first_pane(&server.sock);
    let resp = rpc(&server.sock, json!({"id": 8, "cmd": "pane-worktree-list", "pane": pane}));
    assert_envelope(&resp, 8);
    assert!(resp["data"]["worktrees"].is_array(), "data.worktrees must be an array: {resp}");
}

#[test]
fn layout_export_shape() {
    let server = mux_with_workspace("wire-layout");
    let resp = rpc(&server.sock, json!({"id": 9, "cmd": "layout-export"}));
    assert_envelope(&resp, 9);

    // The response `data` IS the LayoutDocument (no wrapper key).
    let doc = &resp["data"];
    assert!(doc.is_object(), "layout-export data must be an object: {resp}");
    assert!(doc["schema_version"].is_number(), "schema_version must be a number: {doc}");
    assert!(doc["mtyx_version"].is_string(), "mtyx_version must be a string: {doc}");
    let workspace = &doc["workspace"];
    assert!(workspace.is_object(), "workspace must be an object: {doc}");
    assert!(workspace["name"].is_string(), "workspace.name must be a string: {workspace}");
    assert!(workspace["active_screen"].is_number(), "workspace.active_screen: {workspace}");
    let screens = workspace["screens"].as_array().expect("workspace.screens must be an array");
    assert!(!screens.is_empty(), "expected a screen in the export: {workspace}");
    let screen = &screens[0];
    assert!(screen["layout"].is_object(), "screen.layout must be an object: {screen}");
    assert!(screen["panes"].is_array(), "screen.panes must be an array: {screen}");
    assert!(screen["panes"][0]["tabs"].is_array(), "pane.tabs must be an array: {screen}");
}

#[test]
fn read_screen_shape() {
    let server = mux_with_workspace("wire-read-screen");
    let resp =
        rpc(&server.sock, json!({"id": 10, "cmd": "read-screen", "surface": server.surface}));
    assert_envelope(&resp, 10);

    // server.rs:2117 — ReadScreen returns ONLY `{"text": <string>}`; there
    // is no `surface` key (agent-read is the verb that adds one).
    let data = resp["data"].as_object().expect("read-screen data must be an object");
    assert_eq!(data.len(), 1, "read-screen data must be exactly {{text}}: {resp}");
    assert!(data["text"].is_string(), "data.text must be a string: {resp}");
}

#[test]
fn notify_ack_shape() {
    let server = mux_with_workspace("wire-notify-ack");
    let resp = rpc(&server.sock, json!({"id": 11, "cmd": "notify-ack", "client": "golden"}));
    assert_envelope(&resp, 11);

    let data = &resp["data"];
    assert_eq!(data["client"], json!("golden"), "client must echo the request: {data}");
    assert!(data["acked"].is_array(), "data.acked must be an array: {data}");
    assert!(data["unread"].is_number(), "data.unread must be a number: {data}");
}

/// D1: `agent-register` reply is the agent-report record (same shape as
/// `report-agent`/`list-agents` entries). The registration runs at hook
/// authority so a fast-starting agent's first hook report cannot reject
/// it; the pinned part here is the KEY SET, not the values.
#[test]
fn agent_register_shape() {
    let server = mux_with_workspace("wire-agent-register");
    let resp = rpc(
        &server.sock,
        json!({"id": 12, "cmd": "agent-register", "surface": server.surface, "agent": "demo"}),
    );
    assert_envelope(&resp, 12);

    let data = &resp["data"];
    assert!(data["surface"].is_number(), "surface must be a number: {data}");
    assert!(data["state"].is_string(), "state must be a string: {data}");
    assert!(data["source"].is_string(), "source must be a string: {data}");
    assert!(data["agent"].is_string(), "agent must be a string: {data}");
    assert!(data["updated_at_ms"].is_number(), "updated_at_ms must be a number: {data}");
    assert!(data["state_seq"].is_number(), "state_seq must be a number: {data}");
}

/// D1: a duplicate name on another surface is rejected with the stable
/// `agent_name_taken` code (`mtyx agent start` maps it to exit 1).
#[test]
fn agent_register_rejects_duplicate_names_with_stable_code() {
    let server = mux_with_workspace("wire-agent-dup");
    let first = rpc(
        &server.sock,
        json!({"id": 13, "cmd": "agent-register", "surface": server.surface, "agent": "dup"}),
    );
    assert_envelope(&first, 13);

    let second_surface = server.mux.new_workspace(None, None).unwrap();
    let resp = rpc(
        &server.sock,
        json!({"id": 14, "cmd": "agent-register", "surface": second_surface.id, "agent": "dup"}),
    );
    assert_eq!(resp["ok"], json!(false), "duplicate register must fail: {resp}");
    assert_eq!(resp["code"], json!("agent_name_taken"), "stable error code: {resp}");
}

/// D1: `agent-prompt` reply, plus the `send` blocked gate contract —
/// ungated write, `agent_blocked` refusal (with the stable `code`
/// field) while blocked, and `force` bypassing it. The writes land in
/// the stub `/bin/cat` PTY, so this is shape-only.
#[test]
fn agent_prompt_shape_and_blocked_gate() {
    let server = mux_with_workspace("wire-agent-prompt");
    let reg = rpc(
        &server.sock,
        json!({"id": 15, "cmd": "agent-register", "surface": server.surface, "agent": "demo"}),
    );
    assert_envelope(&reg, 15);

    // Ungated (fresh registration reports `unknown`): text + CR write.
    let resp =
        rpc(&server.sock, json!({"id": 16, "cmd": "agent-prompt", "target": "demo", "text": "hi"}));
    assert_envelope(&resp, 16);
    assert!(resp["data"]["surface"].is_number(), "data.surface must be a number: {resp}");

    // A hook report AFTER the registration keeps the name (hooks never
    // carry `agent`; the ladder preserves it) — the factory race the
    // hook-authority registration exists to close.
    let blocked = rpc(
        &server.sock,
        json!({"id": 17, "cmd": "report-agent", "surface": server.surface, "state": "blocked", "source": "hook"}),
    );
    assert_envelope(&blocked, 17);
    assert_eq!(
        blocked["data"]["agent"],
        json!("demo"),
        "a hook report must not drop the registered name: {blocked}"
    );

    let refused =
        rpc(&server.sock, json!({"id": 18, "cmd": "agent-prompt", "target": "demo", "text": "hi"}));
    assert_eq!(refused["ok"], json!(false), "blocked prompt must fail: {refused}");
    assert_eq!(refused["code"], json!("agent_blocked"), "stable error code: {refused}");

    let forced = rpc(
        &server.sock,
        json!({"id": 19, "cmd": "agent-prompt", "target": "demo", "text": "hi", "force": true}),
    );
    assert_envelope(&forced, 19);
    assert!(forced["data"]["surface"].is_number(), "data.surface must be a number: {forced}");
}

/// Issue #211: `run` accepts an optional `env` object and the injection is
/// NOT echoed — the reply keeps its pre-#211 key set and never carries a
/// value. The value reaching the child is proven through the PTY itself.
#[test]
fn run_env_shape_and_values_are_not_echoed() {
    let server = mux_with_command("wire-run-env-echo", vec!["/bin/cat".to_string()]);
    let resp = rpc(
        &server.sock,
        json!({
            "id": 20,
            "cmd": "run",
            "argv": ["/bin/sh", "-c", "echo FOO=$FOO; sleep 60"],
            // `MTYX211_PROBE` is the probe var for the daemon-environ and
            // no-echo assertions; `FOO` is what the pinned child argv echoes.
            "env": {"MTYX211_PROBE": "secretval-211", "FOO": "secretval-211"},
            "new_workspace": true,
        }),
    );
    assert_envelope(&resp, 20);

    // Reply shape is unchanged by the request's additive field.
    let data = resp["data"].as_object().expect("run data must be an object");
    let mut keys: Vec<&str> = data.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["pane", "screen", "surface", "workspace"],
        "run reply key set must stay exactly the pre-#211 set: {resp}"
    );
    assert!(
        !serde_json::to_string(&resp).unwrap().contains("secretval-211"),
        "the env VALUE must never be echoed in the reply: {resp}"
    );

    // ...but it did reach the child: the pane prints it.
    let surface = data["surface"].as_u64().expect("data.surface must be a number");
    let seen = wait_for(
        || {
            let screen = rpc(
                &server.sock,
                json!({"id": 21, "cmd": "read-screen", "surface": surface}),
            );
            let text = screen["data"]["text"].as_str().unwrap_or("");
            text.contains("secretval-211").then(|| text.to_string())
        },
        Duration::from_secs(10),
    );
    if seen.is_none() {
        let screen = rpc(
            &server.sock,
            json!({"id": 22, "cmd": "read-screen", "surface": surface}),
        );
        panic!("the injected env must reach the child's PTY: {screen}");
    }
}

/// Issue #211: the injected env reaches the TARGET child only. A second
/// `run` into the same pane without `env` sees nothing, the seeded sibling
/// surface never sees it, and the test process (which hosts the daemon
/// in-process) never has the variable in its own environment.
#[test]
fn run_env_reaches_target_child_only() {
    let server = mux_with_command("wire-run-env-scope", vec!["/bin/cat".to_string()]);
    let first = rpc(
        &server.sock,
        json!({
            "id": 30,
            "cmd": "run",
            "argv": ["/bin/sh", "-c", "echo FOO=[$FOO]; sleep 60"],
            "env": {"MTYX211_PROBE": "secretval-211"},
            "new_workspace": true,
        }),
    );
    assert_envelope(&first, 30);
    let pane = first["data"]["pane"].as_u64().expect("data.pane must be a number");

    let second = rpc(
        &server.sock,
        json!({
            "id": 31,
            "cmd": "run",
            "argv": ["/bin/sh", "-c", "echo FOO=[$FOO]; sleep 60"],
            "pane": pane,
        }),
    );
    assert_envelope(&second, 31);
    let second_surface = second["data"]["surface"].as_u64().expect("data.surface");

    // The second child (no env) prints an empty FOO=[] and never the value.
    let seen = wait_for(
        || {
            let screen = rpc(
                &server.sock,
                json!({"id": 32, "cmd": "read-screen", "surface": second_surface}),
            );
            let text = screen["data"]["text"].as_str().unwrap_or("");
            (text.contains("FOO=[]")).then(|| text.to_string())
        },
        Duration::from_secs(10),
    );
    let text = seen.expect("the env-less child must print FOO=[]");
    assert!(
        !text.contains("secretval-211"),
        "a sibling spawn must not inherit the injection: {text:?}"
    );

    // The pre-seeded /bin/cat sibling never receives it either.
    let sibling = rpc(
        &server.sock,
        json!({"id": 33, "cmd": "read-screen", "surface": server.surface}),
    );
    let sibling_text = sibling["data"]["text"].as_str().unwrap_or("");
    assert!(
        !sibling_text.contains("secretval-211"),
        "an unrelated sibling surface must never see the value: {sibling_text:?}"
    );

    // Nor did the daemon process take it into its own environment.
    assert!(
        std::env::var_os("MTYX211_PROBE").is_none(),
        "the daemon must not inject env into its own process"
    );
}

/// Issue #211: without `env` the request/reply contract is byte-identical
/// to pre-#211 (default behaviour unchanged; additive only).
#[test]
fn run_without_env_reply_shape_is_unchanged() {
    let server = mux_with_workspace("wire-run-no-env");
    let resp = rpc(
        &server.sock,
        json!({
            "id": 40,
            "cmd": "run",
            "argv": ["/bin/sh", "-c", "sleep 60"],
            "new_workspace": true,
        }),
    );
    assert_envelope(&resp, 40);

    let data = resp["data"].as_object().expect("run data must be an object");
    let mut keys: Vec<&str> = data.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["pane", "screen", "surface", "workspace"],
        "env-less run reply key set must be unchanged: {resp}"
    );
    assert!(resp.get("env").is_none(), "the reply must never carry env: {resp}");
    assert!(data.get("env").is_none(), "the reply data must never carry env: {resp}");
}

/// Issue #144: CI drift check that `mux/docs/protocol.md`'s compatibility
/// matrix stays synchronized with `mux_core::PROTOCOL_VERSION` and names the
/// golden wire-contract tests that pin it.
#[test]
fn protocol_compat_matrix_in_docs_matches_protocol_version() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let protocol_md_path = manifest_dir.join("../../docs/protocol.md");
    let doc = std::fs::read_to_string(&protocol_md_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", protocol_md_path.display()));

    let ver = mux_core::server::PROTOCOL_VERSION;
    let expected_heading = format!("### Protocol Compatibility Matrix (`PROTOCOL_VERSION = {ver}`)");
    assert!(
        doc.contains(&expected_heading),
        "mux/docs/protocol.md is out of sync with mux_core::PROTOCOL_VERSION ({ver}); expected heading {expected_heading:?}"
    );
    assert!(
        doc.contains("<!-- PROTOCOL_COMPAT_MATRIX_START -->")
            && doc.contains("<!-- PROTOCOL_COMPAT_MATRIX_END -->"),
        "mux/docs/protocol.md must retain the PROTOCOL_COMPAT_MATRIX markers"
    );
    for required_token in [
        &format!("Protocol {ver} (Current)"),
        // The legacy-boundary column must move with PROTOCOL_VERSION too:
        // without this assert, a future bump would fix the heading but
        // leave a stale `Protocol <= <old-1>` column unnoticed.
        &format!("Protocol <= {}", ver - 1),
        &format!("Protocol {ver}+ (1.x Additive)"),
        "legacy_host_receipt_rejected",
        "wire_contract.rs",
        "agent_register_shape",
        "agent_prompt_shape_and_blocked_gate",
    ] {
        assert!(
            doc.contains(required_token),
            "protocol compat matrix in mux/docs/protocol.md is missing {required_token:?}"
        );
    }
}

/// Issue #213: `ping` is a cheap liveness probe — reply keys exactly
/// `{ok, version, protocol}`, with `version` a string (not pinned: it is
/// `mux_core::VERSION`, issue #71) and `protocol` the wire version.
#[test]
fn ping_envelope_and_data_shape() {
    let server = mux_with_workspace("wire-ping");
    let resp = rpc(&server.sock, json!({"id": 50, "cmd": "ping"}));
    assert_envelope(&resp, 50);

    let data = &resp["data"];
    assert_key_set(data, &["ok", "version", "protocol"]);
    assert_eq!(data["ok"], json!(true), "ping ok must be true: {data}");
    assert!(data["version"].is_string(), "ping version must be a string: {data}");
    assert_eq!(
        data["protocol"].as_u64(),
        Some(u64::from(mux_core::server::PROTOCOL_VERSION)),
        "ping protocol must be the wire version: {data}"
    );
}

/// Issue #213: `reload-config` replies `{reloaded, path}` (path is a
/// string or null) and never touches panes or agents.
#[test]
fn reload_config_envelope_and_data_shape() {
    let server = mux_with_workspace("wire-reload-config");
    let resp = rpc(&server.sock, json!({"id": 51, "cmd": "reload-config"}));
    assert_envelope(&resp, 51);

    let data = &resp["data"];
    assert_key_set(data, &["reloaded", "path"]);
    assert_eq!(data["reloaded"], json!(true), "reload-config reloaded must be true: {data}");
    assert!(data["path"].is_string() || data["path"].is_null(), "path must be string|null: {data}");
}

/// Issue #213: both title verbs reply `{}` and emit a
/// `window-title-requested` event carrying the title verbatim
/// (`clear-window-title` sends the empty string).
#[test]
fn window_title_commands_return_empty_and_emit_requests() {
    let server = mux_with_workspace("wire-window-title");
    let mut events = subscribe_events(&server.sock, 52);

    let set = rpc(
        &server.sock,
        json!({"id": 53, "cmd": "set-window-title", "title": "hello"}),
    );
    assert_envelope(&set, 53);
    assert_eq!(set["data"], json!({}), "set-window-title data must be empty: {set}");
    let event = read_event_until(&mut events, |value| {
        value["event"].as_str() == Some("window-title-requested")
    });
    assert_key_set(&event, &["event", "title"]);
    assert_eq!(event["title"], json!("hello"), "title must round-trip: {event}");

    let clear = rpc(&server.sock, json!({"id": 54, "cmd": "clear-window-title"}));
    assert_envelope(&clear, 54);
    assert_eq!(clear["data"], json!({}), "clear-window-title data must be empty: {clear}");
    let cleared = read_event_until(&mut events, |value| {
        value["event"].as_str() == Some("window-title-requested")
    });
    assert_key_set(&cleared, &["event", "title"]);
    assert_eq!(cleared["title"], json!(""), "clear must emit an empty title: {cleared}");
}

/// Issue #213 AC3: `reload-config` is safe mid-session. The subscribe
/// stream sees `config-reload-requested` (exactly `{event}`), while the
/// seeded pane, its registered agent, and the live PTY all survive.
#[test]
fn reload_config_emits_reload_and_keeps_panes_and_agents_mid_session() {
    // An explicit echo-capable stub child: under the PipeTransport harness
    // there is no kernel line discipline to echo writes back (the old
    // default-PTY harness relied on it), so liveness is proven by `cat`
    // round-tripping the marker.
    let server = mux_with_command("wire-reload-mid-session", vec!["/bin/cat".to_string()]);
    let surface = server.surface;
    let register = rpc(
        &server.sock,
        json!({"id": 60, "cmd": "agent-register", "surface": surface, "agent": "reload-proof"}),
    );
    assert_envelope(&register, 60);
    let state_seq = register["data"]["state_seq"].as_u64().expect("state_seq must be a number");

    let mut events = subscribe_events(&server.sock, 61);
    let resp = rpc(&server.sock, json!({"id": 62, "cmd": "reload-config"}));
    assert_envelope(&resp, 62);

    let event = read_event_until(&mut events, |value| {
        value["event"].as_str() == Some("config-reload-requested")
    });
    assert_key_set(&event, &["event"]);

    // The tree still lists the SAME seeded surface.
    let tree = rpc(&server.sock, json!({"id": 63, "cmd": "list-workspaces"}));
    assert_envelope(&tree, 63);
    let surfaces = tree["data"]["workspaces"][0]["screens"][0]["panes"][0]["tabs"]
        .as_array()
        .expect("workspace tabs must be an array")
        .iter()
        .filter_map(|tab| tab["surface"].as_u64())
        .collect::<Vec<_>>();
    assert!(
        surfaces.contains(&surface),
        "reload-config must not drop the seeded surface {surface}: {tree}"
    );

    // The registered agent record is untouched (same name, same seq).
    let agents = rpc(&server.sock, json!({"id": 64, "cmd": "list-agents"}));
    assert_envelope(&agents, 64);
    let record = agents["data"]["agents"]
        .as_array()
        .expect("data.agents must be an array")
        .iter()
        .find(|agent| agent["surface"].as_u64() == Some(surface))
        .unwrap_or_else(|| panic!("agent record dropped by reload-config: {agents}"));
    assert_eq!(record["agent"], json!("reload-proof"), "agent name changed: {record}");
    assert_eq!(
        record["state_seq"].as_u64(),
        Some(state_seq),
        "reload-config must not reset agent state: {record}"
    );

    // The PTY is still live: /bin/cat echoes what we send.
    let marker = format!("after-reload-{}", std::process::id());
    let send =
        rpc(&server.sock, json!({"id": 65, "cmd": "send", "surface": surface, "text": marker}));
    assert_envelope(&send, 65);
    let seen = wait_for(
        || {
            let screen =
                rpc(&server.sock, json!({"id": 66, "cmd": "read-screen", "surface": surface}));
            let text = screen["data"]["text"].as_str().unwrap_or("");
            text.contains(&marker).then(|| text.to_string())
        },
        Duration::from_secs(10),
    );
    assert!(seen.is_some(), "the PTY must still be live after reload-config");
}

/// Issue #213: scrolling a surface emits one `scroll-changed` on the
/// subscribe stream (keys exactly `{event,surface,offset,at_bottom}`); a
/// no-op scroll emits nothing.
#[test]
fn scroll_surface_emits_scroll_changed_on_subscribe_stream() {
    let server = mux_with_command(
        "wire-scroll-changed",
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "i=0; while [ $i -lt 120 ]; do echo line$i; i=$((i+1)); done; exec cat".to_string(),
        ],
    );
    let surface = server.surface;
    let ready = wait_for(
        || {
            let screen =
                rpc(&server.sock, json!({"id": 70, "cmd": "read-screen", "surface": surface}));
            let text = screen["data"]["text"].as_str().unwrap_or("");
            text.contains("line119").then(|| text.to_string())
        },
        Duration::from_secs(10),
    );
    assert!(ready.is_some(), "the 120-line fixture must fill the scrollback first");
    // Let the reader thread drain the remaining output chunks before we
    // subscribe, so only the scroll-surface below can move the viewport.
    std::thread::sleep(Duration::from_millis(200));

    let mut events = subscribe_events(&server.sock, 71);
    let resp = rpc(
        &server.sock,
        json!({"id": 72, "cmd": "scroll-surface", "surface": surface, "delta": -5}),
    );
    assert_envelope(&resp, 72);

    let event = read_event_until(&mut events, |value| {
        value["event"].as_str() == Some("scroll-changed")
            && value["surface"].as_u64() == Some(surface)
            && value["at_bottom"].as_bool() == Some(false)
    });
    assert_key_set(&event, &["event", "surface", "offset", "at_bottom"]);
    assert!(
        event["offset"].as_u64().unwrap_or(0) > 0,
        "a scrolled-back viewport has a positive offset: {event}"
    );
    assert_eq!(event["at_bottom"], json!(false), "must be off the live bottom: {event}");

    // delta 0 moves nothing -> no further scroll-changed within 300 ms.
    let noop = rpc(
        &server.sock,
        json!({"id": 73, "cmd": "scroll-surface", "surface": surface, "delta": 0}),
    );
    assert_envelope(&noop, 73);
    events.get_ref().set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    loop {
        let mut line = String::new();
        match events.read_line(&mut line) {
            Ok(0) => panic!("subscribe stream closed while waiting for silence"),
            Ok(_) => {
                let value: Value = serde_json::from_str(&line).unwrap();
                if value.get("event").is_some() {
                    assert_ne!(
                        value["event"].as_str(),
                        Some("scroll-changed"),
                        "a delta-0 scroll must not emit scroll-changed: {value}"
                    );
                }
            }
            Err(err) => {
                assert!(
                    matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut),
                    "unexpected read error while waiting for silence: {err}"
                );
                break;
            }
        }
    }
}

/// The recorded command of the dead-pane fixture: install a SIGHUP ignore
/// in the shell BEFORE forking, then echo a marker and hand the pty slave
/// to a backgrounded `sleep`. A bare `sleep 60 &` shares the shell's
/// process group and is killed by the kernel's SIGHUP when the session
/// leader (`sh`) exits, closing the pty; because SIG_IGN dispositions are
/// inherited across fork+exec, the `sleep` survives the shell's exit and
/// keeps the slave open until the 60 s elapse. Setting the trap first (not
/// in the already-forked subshell) removes the scheduler race where the
/// child is HUP'd before it can install its own handler.
#[cfg(target_os = "linux")] // used only by the linux-only dead-replay helpers
fn dead_pane_command(marker: &str) -> String {
    format!("trap \"\" HUP; echo {marker}; sleep 60 &")
}

/// Issue #214: a pane whose recorded command exits immediately while a
/// backgrounded child keeps the pty slave open. `sh` exits (so
/// `is_alive(child_pid)` is false — the zombie-aware probe reaps it), but
/// no EOF reaches the reader thread until the 60 s `sleep` releases the
/// slave, so the pane stays in the tree: the respawnable dead pane.
///
/// Linux-only scenario: macOS CI cannot observe the seeded shell's exit
/// within any poll window (its bash 3.2 does not exit promptly under a
/// held-open pty with a backgrounded child, so the pid probe stays
/// "alive" and the pane genuinely is alive by the product's definition —
/// verified across two independent harnesses, PR #228 rounds 2–3). The
/// respawn refusal, force-kill, usage, and JSON contract paths these
/// tests share run on every platform; only the dead-replay premise is
/// platform-bound.
#[cfg(target_os = "linux")]
fn mux_with_dead_pane(prefix: &str, marker: &str) -> WireServer {
    mux_with_command(
        prefix,
        vec!["/bin/sh".to_string(), "-c".to_string(), dead_pane_command(marker)],
    )
}

/// Respawn a dead pane, tolerating the transient `pane_alive` refusal:
/// the test-side pid probe can see the zombie in /proc before the
/// daemon's reaper thread has reaped it (`child_exited` flips only at
/// `wait()`-return), so the gate may briefly and CORRECTLY refuse on a
/// loaded runner. Retry until the product's own authority accepts —
/// up to 10 s, like every other liveness wait in this suite.
fn wait_for_respawn_ok(server: &WireServer, pane: u64, id: u64) -> serde_json::Value {
    wait_for(
        || {
            let r = rpc(&server.sock, json!({"id": id, "cmd": "respawn", "pane": pane}));
            if r["ok"].as_bool() == Some(true) {
                return Some(r);
            }
            assert_eq!(
                r["code"].as_str(),
                Some("pane_alive"),
                "respawn failed with an unexpected error: {r}"
            );
            None
        },
        Duration::from_secs(10),
    )
    .expect("respawn of the dead pane must succeed within 10s")
}

/// Issue #214 AC1/AC4/AC5: respawning a dead pane re-runs its recorded
/// argv in place — the same pane id gets a fresh surface, and the fresh
/// child re-runs the marker command.
#[test]
#[cfg(target_os = "linux")] // dead-replay premise; see mux_with_dead_pane
fn respawn_dead_pane_reruns_recorded_command_in_place() {
    let server = mux_with_dead_pane("wire-respawn-in-place", "RESPAWN_MARK");
    let old = server.surface;
    let pane = first_pane(&server.sock);
    let respawn = wait_for_respawn_ok(&server, pane, 80);
    assert_envelope(&respawn, 80);
    let new = respawn["data"]["surface"].as_u64().expect("respawn must return a surface id");
    assert_ne!(new, old, "respawn must spawn a fresh surface: {respawn}");
    assert_eq!(respawn["data"]["pane"], json!(pane), "respawn must keep the pane id: {respawn}");

    // Criterion 4: the recorded argv is replayed on the fresh surface.
    let surface = server.mux.surface(new).expect("fresh surface must exist");
    assert_eq!(
        surface.spawn_command(),
        Some(vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            dead_pane_command("RESPAWN_MARK"),
        ]),
        "the recorded argv must be replayed"
    );

    // Criterion 1: the SAME pane id now holds only the fresh surface, in
    // the same tab slot.
    let tree = rpc(&server.sock, json!({"id": 81, "cmd": "list-workspaces"}));
    assert_envelope(&tree, 81);
    let pane_node = tree["data"]["workspaces"][0]["screens"][0]["panes"]
        .as_array()
        .expect("panes")
        .iter()
        .find(|p| p["id"].as_u64() == Some(pane))
        .unwrap_or_else(|| panic!("respawn must keep pane {pane}: {tree}"));
    let ids: Vec<u64> = pane_node["tabs"]
        .as_array()
        .expect("tabs")
        .iter()
        .filter_map(|tab| tab["surface"].as_u64())
        .collect();
    assert_eq!(ids, vec![new], "the pane must hold only the fresh surface in place: {tree}");

    // The fresh child re-runs the command: the marker is on screen again.
    let seen = wait_for(
        || {
            let screen =
                rpc(&server.sock, json!({"id": 82, "cmd": "read-screen", "surface": new}));
            let text = screen["data"]["text"].as_str().unwrap_or("");
            text.contains("RESPAWN_MARK").then(|| text.to_string())
        },
        Duration::from_secs(10),
    );
    assert!(seen.is_some(), "the fresh child must re-run the recorded command");
}

/// Issue #214 AC3/AC5: the registered agent name survives respawn (named
/// addressing keeps working) and its semantic state resets to `unknown`
/// at Hook authority until hooks re-report.
#[test]
#[cfg(target_os = "linux")] // dead-replay premise; see mux_with_dead_pane
fn respawn_dead_pane_keeps_agent_name_and_resets_state() {
    let server = mux_with_dead_pane("wire-respawn-agent", "AGENT_MARK");
    let old = server.surface;
    let pane = first_pane(&server.sock);

    // Drive a non-unknown state via socket, then register the name at Hook
    // authority (preserving that state) — the shape `agent start` produces.
    let working = rpc(
        &server.sock,
        json!({"id": 90, "cmd": "report-agent", "surface": old, "state": "working", "source": "socket"}),
    );
    assert_envelope(&working, 90);
    let register = rpc(
        &server.sock,
        json!({"id": 91, "cmd": "agent-register", "surface": old, "agent": "phoenix"}),
    );
    assert_envelope(&register, 91);
    assert_eq!(
        register["data"]["state"],
        json!("working"),
        "hook registration preserves the pre-existing state: {register}"
    );

    let respawn = wait_for_respawn_ok(&server, pane, 92);
    assert_envelope(&respawn, 92);
    let new = respawn["data"]["surface"].as_u64().unwrap();
    assert_ne!(new, old);

    // Criterion 3: the name maps to the NEW surface at `unknown`/Hook.
    let agents = rpc(&server.sock, json!({"id": 93, "cmd": "list-agents"}));
    assert_envelope(&agents, 93);
    let record = agents["data"]["agents"]
        .as_array()
        .expect("agents")
        .iter()
        .find(|a| a["agent"] == json!("phoenix"))
        .unwrap_or_else(|| panic!("agent name must survive respawn: {agents}"));
    assert_eq!(record["surface"], json!(new), "name must map to the fresh surface: {record}");
    assert_eq!(record["state"], json!("unknown"), "state must reset to unknown: {record}");
    assert_eq!(record["source"], json!("hook"), "the re-seed is at Hook authority: {record}");

    // Named addressing keeps working: `agent-read` resolves the name and
    // reports the fresh surface id.
    let read = rpc(
        &server.sock,
        json!({"id": 94, "cmd": "agent-read", "target": "phoenix", "source": "visible"}),
    );
    assert_envelope(&read, 94);
    assert_eq!(
        read["data"]["surface"],
        json!(new),
        "name-addressed read must land on the fresh surface: {read}"
    );

    // A name-addressed write is accepted (state `unknown` clears the
    // blocked gate); the pty line discipline echoes it onto the screen.
    let prompt = rpc(
        &server.sock,
        json!({"id": 95, "cmd": "agent-prompt", "target": "phoenix", "text": "ping-after-respawn"}),
    );
    assert_envelope(&prompt, 95);
    let echoed = wait_for(
        || {
            let screen =
                rpc(&server.sock, json!({"id": 96, "cmd": "read-screen", "surface": new}));
            let text = screen["data"]["text"].as_str().unwrap_or("");
            text.contains("ping-after-respawn").then(|| text.to_string())
        },
        Duration::from_secs(5),
    );
    assert!(echoed.is_some(), "the name-addressed prompt must reach the fresh pane");
}

/// Issue #214 AC2/AC5: a live pane is refused without `force` with the
/// structured `pane_alive` code and an unchanged tree; `force` replaces
/// it in place. An unknown pane is a plain error.
#[test]
fn respawn_refuses_live_pane_without_force() {
    let server = mux_with_workspace("wire-respawn-live");
    let old = server.surface;
    let pane = first_pane(&server.sock);

    let refused = rpc(&server.sock, json!({"id": 100, "cmd": "respawn", "pane": pane}));
    assert_eq!(refused["ok"], json!(false), "a live pane must be refused: {refused}");
    assert_eq!(
        refused["code"],
        json!("pane_alive"),
        "the refusal must carry the stable code: {refused}"
    );

    // The failed request mutated nothing.
    let tree = rpc(&server.sock, json!({"id": 101, "cmd": "list-workspaces"}));
    assert_envelope(&tree, 101);
    let pane_node = &tree["data"]["workspaces"][0]["screens"][0]["panes"][0];
    assert_eq!(pane_node["id"].as_u64(), Some(pane));
    let ids: Vec<u64> = pane_node["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["surface"].as_u64())
        .collect();
    assert_eq!(ids, vec![old], "a refused respawn must not touch the tree: {tree}");

    // `force` kills the live child and re-runs it in place.
    let forced = rpc(&server.sock, json!({"id": 102, "cmd": "respawn", "pane": pane, "force": true}));
    assert_envelope(&forced, 102);
    let new = forced["data"]["surface"].as_u64().unwrap();
    assert_ne!(new, old);
    assert_eq!(forced["data"]["pane"], json!(pane));

    let tree = rpc(&server.sock, json!({"id": 103, "cmd": "list-workspaces"}));
    assert_envelope(&tree, 103);
    let pane_node = &tree["data"]["workspaces"][0]["screens"][0]["panes"][0];
    let ids: Vec<u64> = pane_node["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["surface"].as_u64())
        .collect();
    assert_eq!(ids, vec![new], "a forced respawn replaces the tab in place: {tree}");

    // An unknown pane is a plain (codeless) error.
    let unknown = rpc(&server.sock, json!({"id": 104, "cmd": "respawn", "pane": 999999u64}));
    assert_eq!(unknown["ok"], json!(false));
    assert!(unknown.get("code").is_none(), "unknown pane is a plain error without a code: {unknown}");
    assert!(
        unknown["error"].as_str().unwrap_or("").contains("unknown pane"),
        "error names the pane: {unknown}"
    );
}

fn identify_dropped_events(sock: &Path, id: u64) -> u64 {
    let resp = rpc(sock, json!({"id": id, "cmd": "identify"}));
    assert_envelope(&resp, id);
    resp["data"]["dropped_events"].as_u64().expect("identify.dropped_events must be a u64")
}

/// Issue #195 AC2: a subscriber-queue overflow is visible on the wire. The
/// counter is mux-wide and monotonic — a stalled subscriber that has since
/// disconnected still counts — and reads `0` on a daemon where nothing has
/// overflowed.
#[test]
fn identify_reports_dropped_events_even_after_the_subscriber_is_gone() {
    let server = mux_with_workspace("wire-dropped-events");
    let sock = &server.sock;
    assert_eq!(identify_dropped_events(sock, 1), 0, "nothing overflowed yet");

    // A subscriber that never reads: the surplus is dropped, counted.
    let (stalled, stalled_drops) = server.mux.subscribe_counted();
    for i in 0..(SUBSCRIBER_QUEUE_CAPACITY + 32) {
        server.mux.emit(MuxEvent::Status(format!("wire-drop-{i}")));
    }
    assert_eq!(stalled_drops.get(), 32);
    assert_eq!(identify_dropped_events(sock, 2), 32, "identify surfaces the drop count");

    drop(stalled);
    server.mux.emit(MuxEvent::TreeChanged);
    assert_eq!(
        identify_dropped_events(sock, 3),
        32,
        "a disconnected subscriber's drops are not forgotten"
    );
}

/// Issue #195 AC3 over the wire: a `subscribe` stream whose client stops
/// reading is the stalled frontend from the issue. Once it reads again, the
/// stream itself is told what it missed — the existing `status` event, with
/// exactly `{event,message}` — so a client that tracks state knows to
/// re-sync. Exact counts are not asserted: how many lines the kernel socket
/// buffer absorbs before the forwarder blocks is not ours to pin.
#[test]
fn stalled_subscribe_stream_is_told_what_it_missed() {
    let server = mux_with_workspace("wire-stalled-subscriber");
    let sock = &server.sock;
    let mut events = subscribe_events(sock, 5);

    // Fill the socket buffer, then the forwarder's queue, until the mux
    // records drops for this stream.
    let mut emitted = 0usize;
    for _ in 0..64 {
        for _ in 0..512 {
            server.mux.emit(MuxEvent::Status(format!("wire-stall-{emitted}")));
            emitted += 1;
        }
        if identify_dropped_events(sock, 6) > 0 {
            break;
        }
    }
    let dropped = identify_dropped_events(sock, 7);
    assert!(dropped > 0, "stream never overflowed after {emitted} events");

    // Read again, nudging the mux so the owed warning gets its slot.
    let mut read = 0usize;
    let mut until_nudge = 512usize;
    let warning = loop {
        let mut line = String::new();
        let n = events.read_line(&mut line).expect("event line must arrive");
        assert!(n > 0, "subscribe stream closed before the drop warning");
        let value: Value = serde_json::from_str(&line).unwrap();
        read += 1;
        until_nudge -= 1;
        if until_nudge == 0 {
            until_nudge = 512;
            server.mux.emit(MuxEvent::Empty);
        }
        let is_warning = value["event"] == "status"
            && value["message"].as_str().is_some_and(|m| m.contains("events dropped"));
        if is_warning {
            break value;
        }
        assert!(read < emitted * 2, "no drop warning after {read} lines");
    };
    assert_key_set(&warning, &["event", "message"]);
    let message = warning["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("{dropped} events dropped")),
        "the warning carries this stream's drop count: {message}"
    );
    // The warning is one-shot: the total does not move while we drain.
    assert_eq!(identify_dropped_events(sock, 8), dropped);
}

/// Issue #242: wire-level coverage of `vt-state` and `attach-surface` VT
/// replay frames, decoding the base64 payload and replaying it into a fresh
/// `mux_vt::Terminal` to verify plain-text parity with `read-screen`.
#[test]
fn attach_surface_and_vt_state_replay_match_read_screen() {
    let server = mux_with_command(
        "wire-vt-replay",
        vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf '\\033[1;31mWIRE_REPLAY_OK\\033[0m\\r\\nline2\\n'; exec cat".into(),
        ],
    );

    let expected_text = wait_for(
        || {
            let screen =
                rpc(&server.sock, json!({"id": 109, "cmd": "read-screen", "surface": server.surface}));
            let text = screen["data"]["text"].as_str()?;
            (text.contains("WIRE_REPLAY_OK") && text.contains("line2")).then(|| text.to_string())
        },
        Duration::from_secs(10),
    )
    .expect("read-screen must show WIRE_REPLAY_OK and line2");

    let vt_resp =
        rpc(&server.sock, json!({"id": 110, "cmd": "vt-state", "surface": server.surface}));
    assert_envelope(&vt_resp, 110);
    let vt_data = &vt_resp["data"];
    assert_key_set(vt_data, &["cols", "rows", "data"]);
    let cols = u16::try_from(vt_data["cols"].as_u64().expect("vt-state cols must be u64")).unwrap();
    let rows = u16::try_from(vt_data["rows"].as_u64().expect("vt-state rows must be u64")).unwrap();
    assert!(cols >= 1 && rows >= 1, "vt-state dimensions must be positive: {vt_data}");
    let vt_bytes = base64::engine::general_purpose::STANDARD
        .decode(vt_data["data"].as_str().expect("vt-state data must be a base64 string"))
        .expect("vt-state data must decode as base64");
    let mut vt_term =
        mux_vt::Terminal::new(cols, rows, 10_000, mux_vt::Callbacks::default()).unwrap();
    vt_term.vt_write(&vt_bytes);
    assert_eq!(
        vt_term.plain_text().unwrap(),
        expected_text,
        "vt-state replay must match read-screen"
    );

    let stream = connect(&server.sock);
    let mut writer = stream.try_clone_box().unwrap();
    let mut reader = BufReader::new(stream);
    let _ = reader.get_ref().set_read_timeout(Some(Duration::from_secs(10)));
    writeln!(
        writer,
        "{}",
        serde_json::to_string(
            &json!({"id": 111, "cmd": "attach-surface", "surface": server.surface})
        )
        .unwrap()
    )
    .unwrap();

    let mut vt_event: Option<Value> = None;
    let mut attach_reply: Option<Value> = None;
    while vt_event.is_none() || attach_reply.is_none() {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("attach-surface line must arrive");
        assert!(n > 0, "attach-surface stream closed before reply and vt-state event");
        let value: Value = serde_json::from_str(&line).unwrap();
        if value.get("id").is_some() {
            assert_envelope(&value, 111);
            attach_reply = Some(value);
        } else if value["event"].as_str() == Some("vt-state") {
            vt_event = Some(value);
        }
    }

    let vt_event = vt_event.unwrap();
    assert_key_set(&vt_event, &["event", "surface", "cols", "rows", "data"]);
    assert_eq!(
        vt_event["surface"],
        json!(server.surface),
        "vt-state event surface must match requested surface: {vt_event}"
    );
    let attach_cols =
        u16::try_from(vt_event["cols"].as_u64().expect("attach vt-state cols must be u64"))
            .unwrap();
    let attach_rows =
        u16::try_from(vt_event["rows"].as_u64().expect("attach vt-state rows must be u64"))
            .unwrap();
    assert!(
        attach_cols >= 1 && attach_rows >= 1,
        "attach vt-state dimensions must be positive: {vt_event}"
    );
    let attach_bytes = base64::engine::general_purpose::STANDARD
        .decode(vt_event["data"].as_str().expect("attach vt-state data must be a base64 string"))
        .expect("attach vt-state data must decode as base64");
    let mut attach_term =
        mux_vt::Terminal::new(attach_cols, attach_rows, 10_000, mux_vt::Callbacks::default())
            .unwrap();
    attach_term.vt_write(&attach_bytes);
    assert_eq!(
        attach_term.plain_text().unwrap(),
        expected_text,
        "attach-surface vt-state replay must match read-screen"
    );
}

/// Open a `subscribe` stream with arbitrary request parameters, returning
/// any events emitted before the command reply alongside the open reader.
fn subscribe_with_request(
    socket: &Path,
    request: Value,
    expected_id: u64,
) -> (Vec<Value>, BufReader<Box<dyn transport::Stream>>) {
    let stream = connect(socket);
    let mut writer = stream.try_clone_box().unwrap();
    let mut reader = BufReader::new(stream);
    let _ = reader.get_ref().set_read_timeout(Some(Duration::from_secs(10)));
    writeln!(writer, "{}", serde_json::to_string(&request).unwrap()).unwrap();
    let mut pre_reply = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("subscribe reply must arrive");
        assert!(n > 0, "subscribe stream closed before its reply");
        let value: Value = serde_json::from_str(&line).unwrap();
        if value.get("event").is_none() {
            assert_envelope(&value, expected_id);
            return (pre_reply, reader);
        }
        pre_reply.push(value);
    }
}

/// Read event lines until `stop` returns true, returning all received events
/// including the stopping sentinel.
fn collect_events_until(
    reader: &mut BufReader<Box<dyn transport::Stream>>,
    mut stop: impl FnMut(&Value) -> bool,
) -> Vec<Value> {
    let mut collected = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("event line must arrive");
        assert!(n > 0, "event stream closed before sentinel event");
        let value: Value = serde_json::from_str(&line).unwrap();
        if value.get("event").is_some() {
            let done = stop(&value);
            collected.push(value);
            if done {
                return collected;
            }
        }
    }
}

#[test]
fn list_notifications_shape_and_filtering() {
    let server = mux_with_workspace("wire-list-notifications");
    let sock = &server.sock;
    let s1 = server.surface;
    let s2 = server.mux.new_workspace(Some("second".into()), None).unwrap().id;

    // Empty state returns an empty array.
    let empty = rpc(sock, json!({"id": 200, "cmd": "list-notifications"}));
    assert_envelope(&empty, 200);
    assert_key_set(&empty["data"], &["notifications"]);
    assert_eq!(empty["data"]["notifications"], json!([]));

    let n1 = server.mux.record_notification(s1, "Build".into(), "first".into());
    let n2 = server.mux.record_notification(s2, "".into(), "second".into());
    let n3 = server.mux.record_notification(s1, "Tests".into(), "third".into());

    // Default (omitted client => "", unread_only => false, surface => None):
    // returns all notifications across surfaces ordered by id ascending.
    let all = rpc(sock, json!({"id": 201, "cmd": "list-notifications"}));
    assert_envelope(&all, 201);
    let items = all["data"]["notifications"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    for item in items {
        assert_key_set(item, &["id", "surface", "title", "body", "timestamp_ms", "unread"]);
    }
    assert_eq!(
        items.iter().map(|i| (i["id"].as_u64(), i["surface"].as_u64(), i["unread"].as_bool())).collect::<Vec<_>>(),
        vec![
            (Some(n1.id), Some(s1), Some(true)),
            (Some(n2.id), Some(s2), Some(true)),
            (Some(n3.id), Some(s1), Some(true)),
        ]
    );
    assert_eq!(items[0]["title"], json!("Build"));
    assert_eq!(items[0]["body"], json!("first"));
    assert!(items[0]["timestamp_ms"].is_u64());

    // Partial ack for client "alice" on s1 up to n1.id.
    let ack_alice = rpc(
        sock,
        json!({"id": 202, "cmd": "notify-ack", "client": "alice", "surface": s1, "notification_id": n1.id}),
    );
    assert_envelope(&ack_alice, 202);

    // Ack all on default client "" for s2.
    let ack_default = rpc(sock, json!({"id": 203, "cmd": "notify-ack", "surface": s2}));
    assert_envelope(&ack_default, 203);

    // Client "alice", all notifications: n1 read, n2 & n3 unread.
    let alice_all = rpc(sock, json!({"id": 204, "cmd": "list-notifications", "client": "alice"}));
    assert_envelope(&alice_all, 204);
    assert_eq!(
        alice_all["data"]["notifications"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| (i["id"].as_u64(), i["unread"].as_bool()))
            .collect::<Vec<_>>(),
        vec![(Some(n1.id), Some(false)), (Some(n2.id), Some(true)), (Some(n3.id), Some(true))]
    );

    // Client "alice", unread_only: only n2 and n3.
    let alice_unread = rpc(
        sock,
        json!({"id": 205, "cmd": "list-notifications", "client": "alice", "unread_only": true}),
    );
    assert_envelope(&alice_unread, 205);
    assert_eq!(
        alice_unread["data"]["notifications"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| (i["id"].as_u64(), i["unread"].as_bool()))
            .collect::<Vec<_>>(),
        vec![(Some(n2.id), Some(true)), (Some(n3.id), Some(true))]
    );

    // Surface filter + client "alice" (both unread_only false and true).
    let alice_s1_all = rpc(
        sock,
        json!({"id": 206, "cmd": "list-notifications", "client": "alice", "surface": s1}),
    );
    assert_envelope(&alice_s1_all, 206);
    assert_eq!(
        alice_s1_all["data"]["notifications"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| (i["id"].as_u64(), i["unread"].as_bool()))
            .collect::<Vec<_>>(),
        vec![(Some(n1.id), Some(false)), (Some(n3.id), Some(true))]
    );

    let alice_s1_unread = rpc(
        sock,
        json!({"id": 207, "cmd": "list-notifications", "client": "alice", "surface": s1, "unread_only": true}),
    );
    assert_envelope(&alice_s1_unread, 207);
    assert_eq!(
        alice_s1_unread["data"]["notifications"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_u64())
            .collect::<Vec<_>>(),
        vec![Some(n3.id)]
    );

    // Default client (omitted): s2 was acked, so n2 is read while n1 & n3 stay unread.
    let default_unread =
        rpc(sock, json!({"id": 208, "cmd": "list-notifications", "unread_only": true}));
    assert_envelope(&default_unread, 208);
    assert_eq!(
        default_unread["data"]["notifications"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_u64())
            .collect::<Vec<_>>(),
        vec![Some(n1.id), Some(n3.id)]
    );

    // Client "bob" has independent read state: all unread.
    let bob_unread = rpc(
        sock,
        json!({"id": 209, "cmd": "list-notifications", "client": "bob", "unread_only": true}),
    );
    assert_envelope(&bob_unread, 209);
    assert_eq!(bob_unread["data"]["notifications"].as_array().unwrap().len(), 3);
}

#[test]
fn filtered_subscribe_events_surfaces_combined_and_unfiltered() {
    let server = mux_with_workspace("wire-filtered-subscribe");
    let sock = &server.sock;
    let s1 = server.surface;
    let s2 = server.mux.new_workspace(Some("s2".into()), None).unwrap().id;

    // 1. Event-name filter only.
    let (_, mut ev_only) = subscribe_with_request(
        sock,
        json!({"id": 210, "cmd": "subscribe", "events": ["bell", "status"]}),
        210,
    );
    // 2. Surface filter only.
    let (_, mut surf_only) = subscribe_with_request(
        sock,
        json!({"id": 211, "cmd": "subscribe", "surfaces": [s1]}),
        211,
    );
    // 3. Combined events + surfaces filter.
    let (_, mut combined) = subscribe_with_request(
        sock,
        json!({"id": 212, "cmd": "subscribe", "events": ["bell", "title-changed"], "surfaces": [s2]}),
        212,
    );
    // 4. Unfiltered backwards-compat subscribe.
    let (_, mut unfiltered) = subscribe_with_request(
        sock,
        json!({"id": 213, "cmd": "subscribe"}),
        213,
    );

    // Emit a known sequence of events covering surface-scoped, optional-surface,
    // and non-surface events, finishing with sentinels for each stream.
    server.mux.emit(MuxEvent::TreeChanged);
    server.mux.emit(MuxEvent::TitleChanged(s1));
    server.mux.emit(MuxEvent::Bell(s1));
    server.mux.emit(MuxEvent::Flash { workspace: 1, surface: None });
    server.mux.emit(MuxEvent::Flash { workspace: 1, surface: Some(s1) });
    server.mux.emit(MuxEvent::TitleChanged(s2));
    server.mux.emit(MuxEvent::Bell(s2));
    server.mux.emit(MuxEvent::Status("sentinel".into()));

    // Event-name filter sees only bell(s1), bell(s2), status("sentinel").
    let got_ev = collect_events_until(&mut ev_only, |v| {
        v["event"] == "status" && v["message"] == "sentinel"
    });
    assert_eq!(
        got_ev.iter().map(|v| (v["event"].as_str(), v["surface"].as_u64())).collect::<Vec<_>>(),
        vec![
            (Some("bell"), Some(s1)),
            (Some("bell"), Some(s2)),
            (Some("status"), None),
        ]
    );

    // Surface filter [s1] sees only events with surface == s1 (including flash with Some(s1),
    // excluding flash with None, TreeChanged, Status, and all s2 events).
    let got_surf = collect_events_until(&mut surf_only, |v| {
        v["event"] == "flash" && v["surface"] == json!(s1)
    });
    assert_eq!(
        got_surf.iter().map(|v| (v["event"].as_str(), v["surface"].as_u64())).collect::<Vec<_>>(),
        vec![
            (Some("title-changed"), Some(s1)),
            (Some("bell"), Some(s1)),
            (Some("flash"), Some(s1)),
        ]
    );

    // Combined filter sees only title-changed(s2) and bell(s2).
    let got_combined = collect_events_until(&mut combined, |v| {
        v["event"] == "bell" && v["surface"] == json!(s2)
    });
    assert_eq!(
        got_combined.iter().map(|v| (v["event"].as_str(), v["surface"].as_u64())).collect::<Vec<_>>(),
        vec![
            (Some("title-changed"), Some(s2)),
            (Some("bell"), Some(s2)),
        ]
    );

    // Unfiltered receives every single event in order.
    let got_all = collect_events_until(&mut unfiltered, |v| {
        v["event"] == "status" && v["message"] == "sentinel"
    });
    assert_eq!(
        got_all.iter().map(|v| (v["event"].as_str(), v["surface"].as_u64())).collect::<Vec<_>>(),
        vec![
            (Some("tree-changed"), None),
            (Some("title-changed"), Some(s1)),
            (Some("bell"), Some(s1)),
            (Some("flash"), None),
            (Some("flash"), Some(s1)),
            (Some("title-changed"), Some(s2)),
            (Some("bell"), Some(s2)),
            (Some("status"), None),
        ]
    );
}

#[test]
fn filtered_subscribe_applies_to_durable_notification_replay() {
    let server = mux_with_workspace("wire-filtered-replay");
    let sock = &server.sock;
    let s1 = server.surface;
    let s2 = server.mux.new_workspace(Some("s2".into()), None).unwrap().id;

    let n1 = server.mux.record_notification(s1, "t1".into(), "from-s1".into());
    let n2 = server.mux.record_notification(s2, "t2".into(), "from-s2".into());

    // Surface filter restricts replayed durable notifications to s1.
    let (replayed_s1, _r1) = subscribe_with_request(
        sock,
        json!({"id": 220, "cmd": "subscribe", "client": "c1", "surfaces": [s1]}),
        220,
    );
    assert_eq!(replayed_s1.len(), 1);
    assert_eq!(replayed_s1[0]["event"], json!("notification"));
    assert_eq!(replayed_s1[0]["id"], json!(n1.id));
    assert_eq!(replayed_s1[0]["surface"], json!(s1));

    // Event filter excluding "notification" suppresses replay even when client is set.
    let (replayed_none, _r2) = subscribe_with_request(
        sock,
        json!({"id": 221, "cmd": "subscribe", "client": "c1", "events": ["bell"]}),
        221,
    );
    assert!(
        replayed_none.is_empty(),
        "events filter excluding notification must suppress replay: {replayed_none:?}"
    );

    // Combined events: ["notification"] + surfaces: [s2] replays only n2.
    let (replayed_s2, _r3) = subscribe_with_request(
        sock,
        json!({"id": 222, "cmd": "subscribe", "client": "c1", "events": ["notification"], "surfaces": [s2]}),
        222,
    );
    assert_eq!(replayed_s2.len(), 1);
    assert_eq!(replayed_s2[0]["event"], json!("notification"));
    assert_eq!(replayed_s2[0]["id"], json!(n2.id));
    assert_eq!(replayed_s2[0]["surface"], json!(s2));

    // Unfiltered with client replays both in id order (backwards compat).
    let (replayed_all, _r4) = subscribe_with_request(
        sock,
        json!({"id": 223, "cmd": "subscribe", "client": "c1"}),
        223,
    );
    assert_eq!(
        replayed_all.iter().map(|v| v["id"].as_u64()).collect::<Vec<_>>(),
        vec![Some(n1.id), Some(n2.id)]
    );
}

#[test]
fn osc52_clipboard_store_emits_event_on_subscribe_stream() {
    let server = mux_with_command(
        "wire-osc52",
        vec![
            "/bin/sh".into(),
            "-c".into(),
            "IFS= read -r _; printf '\\033]52;c;aGVsbG8=\\007'; exec cat".into(),
        ],
    );
    let mut events = subscribe_events(&server.sock, 112);

    let wb = rpc(
        &server.sock,
        json!({
            "id": 113,
            "cmd": "write-bytes",
            "surface": server.surface,
            "bytes": base64::engine::general_purpose::STANDARD.encode(b"\n"),
        }),
    );
    assert_envelope(&wb, 113);

    let event =
        read_event_until(&mut events, |value| value["event"].as_str() == Some("clipboard-store"));
    assert_key_set(&event, &["event", "surface", "text"]);
    assert_eq!(event["surface"], json!(server.surface));
    assert_eq!(event["text"], json!("hello"));
}

#[test]
fn unknown_command_echoes_request_id_in_error_envelope() {
    let server = mux_with_command("wire-unknown-cmd", vec!["/bin/cat".to_string()]);
    let resp = rpc(&server.sock, json!({"id": 777, "cmd": "definitely-not-a-real-command"}));
    assert_eq!(resp["id"], json!(777), "deserialization error must echo caller id: {resp}");
    assert_eq!(resp["ok"], json!(false));
    assert!(resp["error"].as_str().unwrap_or("").contains("bad request"));
}
