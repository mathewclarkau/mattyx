#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mtyx")
}

fn unique_temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    std::env::temp_dir().join(format!("mtyx-mcp-test-{name}-{}-{nanos}", std::process::id()))
}

struct HeadlessServer {
    child: Child,
    socket: PathBuf,
    dir: PathBuf,
}

impl HeadlessServer {
    fn start(name: &str) -> Self {
        let dir = unique_temp_dir(name);
        fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("mux.sock");
        let config = dir.join("mux.toml");
        fs::write(&config, "[[agent_detection]]\npoll_interval_ms = 0\n").unwrap();
        let child = Command::new(bin())
            .args(["--headless", "--session", name, "--socket"])
            .arg(&socket)
            .env("MTYX_MUX_CONFIG", &config)
            .env("XDG_STATE_HOME", &dir)
            .env("XDG_RUNTIME_DIR", &dir)
            .env("SHELL", "/bin/sh")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let server = Self { child, socket, dir };
        server.wait_for_socket();
        server
    }

    fn wait_for_socket(&self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if self.socket.exists()
                && std::os::unix::net::UnixStream::connect(&self.socket).is_ok()
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("headless server did not create socket at {}", self.socket.display());
    }
}

impl Drop for HeadlessServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.socket);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct McpClient {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<Value>,
}

impl McpClient {
    fn spawn(socket: &Path, extra_args: &[&str]) -> Self {
        let mut cmd = Command::new(bin());
        cmd.arg("mcp").arg("--socket").arg(socket);
        for arg in extra_args {
            cmd.arg(arg);
        }
        let mut child = cmd
            .env_remove("MTYX_MUX_SOCKET")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                let val: Value = serde_json::from_str(&line)
                    .unwrap_or_else(|e| panic!("non-JSON line on MCP stdout: {line:?} ({e})"));
                if tx.send(val).is_err() {
                    break;
                }
            }
        });
        Self { child, stdin: Some(stdin), rx }
    }

    fn send(&mut self, msg: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin already closed");
        let mut line = serde_json::to_string(msg).unwrap();
        line.push('\n');
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    fn recv_timeout(&self, timeout: Duration) -> Option<Value> {
        self.rx.recv_timeout(timeout).ok()
    }

    /// Send a request and wait for the matching JSON-RPC response by `id`,
    /// collecting any interleaved server notifications.
    fn request(&mut self, id: u64, method: &str, params: Value) -> (Value, Vec<Value>) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut notifications = Vec::new();
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(remaining) {
                Ok(msg) => {
                    if msg.get("id") == Some(&json!(id)) {
                        return (msg, notifications);
                    }
                    notifications.push(msg);
                }
                Err(_) => break,
            }
        }
        panic!("timed out waiting for MCP response id={id} method={method}");
    }

    fn close_and_wait(mut self) -> std::process::ExitStatus {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        panic!("mtyx mcp did not exit cleanly after stdin EOF");
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_cli(socket: &Path, args: &[&str]) -> std::process::Output {
    Command::new(bin())
        .arg("--socket")
        .arg(socket)
        .args(args)
        .env_remove("MTYX_MUX_SOCKET")
        .output()
        .unwrap()
}

#[test]
fn mcp_initialize_ping_and_tools_list_rw_vs_read_only() {
    let server = HeadlessServer::start("mcp-init");

    // 1. Read-write mode
    let mut rw = McpClient::spawn(&server.socket, &[]);
    let (init, _) = rw.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "0.1" }
        }),
    );
    assert_eq!(init["jsonrpc"], json!("2.0"));
    assert_eq!(init["result"]["protocolVersion"], json!("2024-11-05"));
    assert_eq!(init["result"]["serverInfo"]["name"], json!("mtyx"));
    assert_eq!(init["result"]["serverInfo"]["version"], json!(mux_core::VERSION));
    assert_eq!(init["result"]["capabilities"]["resources"]["subscribe"], json!(true));

    // Notification must not emit a response.
    rw.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let (pong, notifs) = rw.request(2, "ping", json!({}));
    assert!(notifs.is_empty(), "notifications/initialized must not emit output: {notifs:?}");
    assert_eq!(pong["result"], json!({}));

    let (tools_resp, _) = rw.request(3, "tools/list", json!({}));
    let rw_names: Vec<&str> = tools_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(rw_names.len(), 9);
    for expected in [
        "list_workspaces",
        "read_screen",
        "read_agent",
        "wait_agent_status",
        "wait_for",
        "list_notifications",
        "spawn_agent",
        "prompt_agent",
        "send_input",
    ] {
        assert!(rw_names.contains(&expected), "missing tool {expected}: {rw_names:?}");
    }
    let status = rw.close_and_wait();
    assert!(status.success(), "rw mtyx mcp should exit 0 on stdin EOF: {status}");

    // 2. --read-only mode
    let mut ro = McpClient::spawn(&server.socket, &["--read-only"]);
    let (ro_tools, _) = ro.request(1, "tools/list", json!({}));
    let ro_names: Vec<&str> = ro_tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(ro_names.len(), 6);
    for write_tool in ["spawn_agent", "prompt_agent", "send_input"] {
        assert!(!ro_names.contains(&write_tool), "{write_tool} must be omitted in --read-only");
        let (call_resp, _) = ro.request(
            10,
            "tools/call",
            json!({ "name": write_tool, "arguments": { "surface": 1, "text": "nope" } }),
        );
        assert!(
            call_resp.get("error").is_some(),
            "{write_tool} must be rejected with JSON-RPC error in --read-only: {call_resp}"
        );
        assert!(
            call_resp["error"]["message"].as_str().unwrap().contains("--read-only"),
            "unexpected error: {call_resp}"
        );
    }
    let status = ro.close_and_wait();
    assert!(status.success(), "ro mtyx mcp should exit 0 on stdin EOF: {status}");
}

#[test]
fn mcp_tools_end_to_end_workspace_screen_send_and_agent_lifecycle() {
    let server = HeadlessServer::start("mcp-tools");
    let created = run_cli(&server.socket, &["new-workspace", "--name", "dev"]);
    assert!(created.status.success(), "new-workspace failed: {created:?}");
    let mut client = McpClient::spawn(&server.socket, &[]);

    let (init, _) = client.request(1, "initialize", json!({}));
    assert_eq!(init["result"]["serverInfo"]["name"], json!("mtyx"));

    // list_workspaces
    let (ws_resp, _) = client.request(
        2,
        "tools/call",
        json!({ "name": "list_workspaces", "arguments": {} }),
    );
    assert_eq!(ws_resp["result"]["isError"], json!(false));
    let tree: Value =
        serde_json::from_str(ws_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(tree["session"], json!("mcp-tools"));
    let surface = tree["workspaces"][0]["screens"][0]["panes"][0]["tabs"][0]["surface"]
        .as_u64()
        .expect("initial surface id");

    // send_input (confirmed by default) + wait_for + read_screen
    let (send_resp, _) = client.request(
        3,
        "tools/call",
        json!({
            "name": "send_input",
            "arguments": {
                "surface": surface,
                "text": "printf 'MCP_SCREEN_TOKEN_42\\n'",
                "send_cr": true
            }
        }),
    );
    assert_eq!(send_resp["result"]["isError"], json!(false), "send_input failed: {send_resp}");

    let (wait_resp, _) = client.request(
        4,
        "tools/call",
        json!({
            "name": "wait_for",
            "arguments": {
                "surface": surface,
                "pattern": "MCP_SCREEN_TOKEN_42",
                "timeout_ms": 5000
            }
        }),
    );
    assert_eq!(wait_resp["result"]["isError"], json!(false), "wait_for failed: {wait_resp}");

    let (screen_resp, _) = client.request(
        5,
        "tools/call",
        json!({
            "name": "read_screen",
            "arguments": { "surface": surface, "lines": 20 }
        }),
    );
    assert_eq!(screen_resp["result"]["isError"], json!(false));
    let screen_text = screen_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        screen_text.contains("MCP_SCREEN_TOKEN_42"),
        "expected marker in screen: {screen_text:?}"
    );

    // spawn_agent + read_agent busy guard + prompt_agent blocked gate + wait_agent_status
    let (spawn_resp, _) = client.request(
        6,
        "tools/call",
        json!({
            "name": "spawn_agent",
            "arguments": {
                "name": "worker-alpha",
                "argv": ["/bin/sh", "-c", "printf 'ALPHA_UP\\n'; sleep 30"]
            }
        }),
    );
    assert_eq!(spawn_resp["result"]["isError"], json!(false), "spawn_agent failed: {spawn_resp}");
    let spawned: Value =
        serde_json::from_str(spawn_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let agent_surface = spawned["surface"].as_u64().unwrap();
    assert_eq!(spawned["agent"], json!("worker-alpha"));

    // Mark working via hook -> read_agent without force is refused with agent_not_idle.
    let rep = run_cli(
        &server.socket,
        &[
            "report-agent",
            "--surface",
            &agent_surface.to_string(),
            "--state",
            "working",
            "--source",
            "hook",
        ],
    );
    assert!(rep.status.success(), "report-agent working failed: {rep:?}");

    let (busy_read, _) = client.request(
        7,
        "tools/call",
        json!({ "name": "read_agent", "arguments": { "target": "worker-alpha" } }),
    );
    assert_eq!(busy_read["result"]["isError"], json!(true));
    assert!(
        busy_read["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("agent_not_idle"),
        "expected agent_not_idle: {busy_read}"
    );

    let (forced_read, _) = client.request(
        8,
        "tools/call",
        json!({ "name": "read_agent", "arguments": { "target": "worker-alpha", "force": true } }),
    );
    assert_eq!(forced_read["result"]["isError"], json!(false), "forced read failed: {forced_read}");

    // Mark blocked via hook -> prompt_agent without force is refused with agent_blocked,
    // and wait_agent_status matches immediately.
    let rep = run_cli(
        &server.socket,
        &[
            "report-agent",
            "--surface",
            &agent_surface.to_string(),
            "--state",
            "blocked",
            "--source",
            "hook",
            "--message",
            "approve tool",
        ],
    );
    assert!(rep.status.success(), "report-agent blocked failed: {rep:?}");

    let (blocked_prompt, _) = client.request(
        9,
        "tools/call",
        json!({
            "name": "prompt_agent",
            "arguments": { "target": "worker-alpha", "text": "continue" }
        }),
    );
    assert_eq!(blocked_prompt["result"]["isError"], json!(true));
    assert!(
        blocked_prompt["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("agent_blocked"),
        "expected agent_blocked: {blocked_prompt}"
    );

    let (wait_status, _) = client.request(
        10,
        "tools/call",
        json!({
            "name": "wait_agent_status",
            "arguments": {
                "target": "worker-alpha",
                "status": "blocked",
                "timeout_ms": 2000
            }
        }),
    );
    assert_eq!(wait_status["result"]["isError"], json!(false), "wait_agent_status failed: {wait_status}");
    let wait_payload: Value =
        serde_json::from_str(wait_status["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(wait_payload["matched"], json!(true));
    assert_eq!(wait_payload["state"], json!("blocked"));

    let status = client.close_and_wait();
    assert!(status.success());
}

#[test]
fn mcp_resources_list_read_and_subscribe_notifications() {
    let server = HeadlessServer::start("mcp-res");
    let created = run_cli(&server.socket, &["new-workspace", "--name", "res-ws"]);
    assert!(created.status.success(), "new-workspace failed: {created:?}");
    let mut client = McpClient::spawn(&server.socket, &[]);

    let (list_resp, _) = client.request(1, "resources/list", json!({}));
    let resources = list_resp["result"]["resources"].as_array().unwrap();
    let tree_uri = "mtyx://session/mcp-res/tree";
    assert!(
        resources.iter().any(|r| r["uri"] == json!(tree_uri)),
        "missing session tree resource: {resources:?}"
    );
    let surface_uri = resources
        .iter()
        .find_map(|r| {
            let u = r["uri"].as_str()?;
            u.starts_with("mtyx://surface/").then(|| u.to_string())
        })
        .expect("missing surface screen resource");
    let surface_id: u64 = surface_uri
        .strip_prefix("mtyx://surface/")
        .unwrap()
        .strip_suffix("/screen")
        .unwrap()
        .parse()
        .unwrap();

    // Read both resources.
    let (tree_read, _) = client.request(2, "resources/read", json!({ "uri": tree_uri }));
    assert_eq!(tree_read["result"]["contents"][0]["mimeType"], json!("application/json"));
    let tree_json: Value =
        serde_json::from_str(tree_read["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(tree_json["session"], json!("mcp-res"));

    let (surf_read, _) = client.request(3, "resources/read", json!({ "uri": surface_uri }));
    assert_eq!(surf_read["result"]["contents"][0]["mimeType"], json!("text/plain"));
    assert!(surf_read["result"]["contents"][0]["text"].is_string());

    // Subscribe to both session tree and surface screen.
    let (sub_tree, _) = client.request(4, "resources/subscribe", json!({ "uri": tree_uri }));
    assert_eq!(sub_tree["result"], json!({}));
    let (sub_surf, _) = client.request(5, "resources/subscribe", json!({ "uri": surface_uri }));
    assert_eq!(sub_surf["result"], json!({}));

    // Trigger an agent-state-changed event via CLI; both subscribed URIs should notify.
    let rep = run_cli(
        &server.socket,
        &[
            "report-agent",
            "--surface",
            &surface_id.to_string(),
            "--state",
            "done",
            "--message",
            "finished",
        ],
    );
    assert!(rep.status.success(), "report-agent failed: {rep:?}");

    let mut seen_uris = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && seen_uris.len() < 2 {
        if let Some(msg) = client.recv_timeout(Duration::from_millis(500)) {
            if msg["method"] == json!("notifications/resources/updated") {
                if let Some(u) = msg["params"]["uri"].as_str() {
                    if !seen_uris.iter().any(|x| x == u) {
                        seen_uris.push(u.to_string());
                    }
                }
            }
        }
    }
    assert!(
        seen_uris.iter().any(|u| u == tree_uri),
        "expected tree update notification, saw: {seen_uris:?}"
    );
    assert!(
        seen_uris.iter().any(|u| u == &surface_uri),
        "expected surface update notification, saw: {seen_uris:?}"
    );

    // Unsubscribe surface and verify clean shutdown on EOF.
    let (unsub, _) = client.request(6, "resources/unsubscribe", json!({ "uri": surface_uri }));
    assert_eq!(unsub["result"], json!({}));

    let status = client.close_and_wait();
    assert!(status.success(), "mtyx mcp should shut down cleanly on EOF");
}

#[test]
fn mcp_fails_cleanly_on_stderr_with_empty_stdout_when_no_session_found() {
    let dir = unique_temp_dir("missing-sock");
    fs::create_dir_all(&dir).unwrap();
    let missing = dir.join("nope.sock");

    let out = Command::new(bin())
        .args(["mcp", "--socket"])
        .arg(&missing)
        .env_remove("MTYX_MUX_SOCKET")
        .output()
        .unwrap();

    assert!(!out.status.success(), "expected non-zero exit for missing socket");
    assert!(
        out.stdout.is_empty(),
        "stdout must stay completely empty on error, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("cannot connect"), "expected clear stderr error, got: {stderr:?}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mcp_speaks_filtered_subscribe_and_list_notifications_wire_contract() {
    let dir = unique_temp_dir("mock-proto");
    fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("mock.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let (wire_tx, wire_rx) = mpsc::channel::<Value>();
    let server_thread = std::thread::spawn(move || {
        // Handle connections: 1) identify, 2) list-notifications, 3) filtered subscribe.
        for conn in listener.incoming().take(3) {
            let Ok(mut stream) = conn else { break };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let req: Value = serde_json::from_str(&line).unwrap();
            let _ = wire_tx.send(req.clone());
            match req["cmd"].as_str() {
                Some("identify") => {
                    let resp = json!({
                        "id": req["id"],
                        "ok": true,
                        "data": {
                            "app": "mtyx",
                            "version": mux_core::VERSION,
                            "protocol": 9,
                            "session": "proto-test",
                            "capabilities": {
                                "input-ack": true,
                                "filtered-subscribe": true,
                                "list-notifications": true
                            }
                        }
                    });
                    let _ = writeln!(stream, "{resp}");
                }
                Some("list-notifications") => {
                    let resp = json!({
                        "id": req["id"],
                        "ok": true,
                        "data": {
                            "notifications": [{
                                "id": 7,
                                "surface": 1,
                                "title": "Build finished",
                                "body": "0 errors",
                                "timestamp_ms": 1700000000000u64,
                                "unread": true
                            }]
                        }
                    });
                    let _ = writeln!(stream, "{resp}");
                }
                Some("subscribe") => {
                    let ack = json!({ "id": req["id"], "ok": true, "data": {} });
                    let _ = writeln!(stream, "{ack}");
                    let notif = json!({
                        "event": "notification",
                        "surface": 1,
                        "id": 8,
                        "title": "Agent ready",
                        "body": "awaiting review",
                        "timestamp_ms": 1700000001000u64
                    });
                    let _ = writeln!(stream, "{notif}");
                    let _ = stream.flush();
                    // Keep stream open briefly until client closes.
                    std::thread::sleep(Duration::from_millis(300));
                }
                _ => {
                    let _ = writeln!(stream, "{}", json!({"id": req["id"], "ok": true, "data": {}}));
                }
            }
        }
    });

    let mut client = McpClient::spawn(&sock, &["--read-only"]);

    // 1. list_notifications tool call
    let (ln_resp, _) = client.request(
        1,
        "tools/call",
        json!({
            "name": "list_notifications",
            "arguments": { "surface": 1, "unread_only": true }
        }),
    );
    assert_eq!(ln_resp["result"]["isError"], json!(false));
    let payload: Value =
        serde_json::from_str(ln_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["notifications"][0]["id"], json!(7));
    assert_eq!(payload["notifications"][0]["title"], json!("Build finished"));

    // 2. resources/subscribe sends filtered subscribe + forwards notification event
    let (sub_resp, mut early_notifs) = client.request(
        2,
        "resources/subscribe",
        json!({ "uri": "mtyx://surface/1/screen" }),
    );
    assert_eq!(sub_resp["result"], json!({}));

    if early_notifs.is_empty() {
        if let Some(n) = client.recv_timeout(Duration::from_secs(3)) {
            early_notifs.push(n);
        }
    }
    assert!(
        early_notifs.iter().any(|n| {
            n["method"] == json!("notifications/resources/updated")
                && n["params"]["uri"] == json!("mtyx://surface/1/screen")
        }),
        "expected resource updated notification, got: {early_notifs:?}"
    );

    let status = client.close_and_wait();
    assert!(status.success());
    let _ = server_thread.join();

    // Assert exact wire payloads received by mock daemon.
    let mut seen_reqs = Vec::new();
    while let Ok(r) = wire_rx.try_recv() {
        seen_reqs.push(r);
    }
    let ln_wire = seen_reqs.iter().find(|r| r["cmd"] == json!("list-notifications")).unwrap();
    assert_eq!(ln_wire["surface"], json!(1));
    assert_eq!(ln_wire["unread_only"], json!(true));

    let sub_wire = seen_reqs.iter().find(|r| r["cmd"] == json!("subscribe")).unwrap();
    assert_eq!(
        sub_wire["events"],
        json!([
            "agent-state-changed",
            "notification",
            "osc-notification",
            "surface-exited",
            "tree-changed"
        ])
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mcp_live_osc_notification_on_hook_surface_notifies_subscriber_and_lists() {
    let server = HeadlessServer::start("mcp-live-osc");
    let nw = run_cli(&server.socket, &["new-workspace", "--name", "osc-ws"]);
    assert!(nw.status.success(), "new-workspace failed: {nw:?}");

    let mut client = McpClient::spawn(&server.socket, &[]);
    let (res_list, _) = client.request(1, "resources/list", json!({}));
    let resources = res_list["result"]["resources"].as_array().unwrap();
    let surface_uri = resources
        .iter()
        .find_map(|r| {
            let u = r["uri"].as_str()?;
            u.starts_with("mtyx://surface/").then(|| u.to_string())
        })
        .expect("expected a surface screen resource");
    let surface_id: u64 = surface_uri
        .strip_prefix("mtyx://surface/")
        .unwrap()
        .strip_suffix("/screen")
        .unwrap()
        .parse()
        .unwrap();

    // Put the surface at hook authority so an OSC 9 notification's `detected`
    // agent-state report is rejected and does NOT emit `agent-state-changed`.
    // That ensures `notifications/resources/updated` must come from live
    // `osc-notification` passing through `mux-core`'s server-side filter.
    let rep = run_cli(
        &server.socket,
        &[
            "report-agent",
            "--surface",
            &surface_id.to_string(),
            "--state",
            "working",
            "--source",
            "hook",
        ],
    );
    assert!(rep.status.success(), "report-agent failed: {rep:?}");

    let (sub_resp, _) =
        client.request(2, "resources/subscribe", json!({ "uri": surface_uri }));
    assert_eq!(sub_resp["result"], json!({}));

    // Emit a live OSC 9 notification inside the PTY via `send_input`.
    let (send_resp, mut early_notifs) = client.request(
        3,
        "tools/call",
        json!({
            "name": "send_input",
            "arguments": {
                "surface": surface_id,
                "text": "printf '\\033]9;LIVE_OSC_ONLY\\007'\n",
                "confirm": true,
                "timeout_ms": 5000
            }
        }),
    );
    assert_eq!(
        send_resp["result"]["isError"],
        json!(false),
        "send_input failed: {send_resp}"
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_surface_update = early_notifs.iter().any(|n| {
        n["method"] == json!("notifications/resources/updated")
            && n["params"]["uri"] == json!(surface_uri)
    });
    while !saw_surface_update && Instant::now() < deadline {
        if let Some(msg) = client.recv_timeout(Duration::from_millis(200)) {
            if msg["method"] == json!("notifications/resources/updated")
                && msg["params"]["uri"] == json!(surface_uri)
            {
                saw_surface_update = true;
            }
            early_notifs.push(msg);
        }
    }
    assert!(
        saw_surface_update,
        "expected notifications/resources/updated for live OSC 9 on hook-controlled surface, got: {early_notifs:?}"
    );

    // Confirm the durable notification also appears in `list_notifications`.
    let (ln_resp, _) = client.request(
        4,
        "tools/call",
        json!({
            "name": "list_notifications",
            "arguments": { "surface": surface_id, "unread_only": true }
        }),
    );
    assert_eq!(ln_resp["result"]["isError"], json!(false), "list_notifications failed: {ln_resp}");
    let payload: Value =
        serde_json::from_str(ln_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let notifications = payload["notifications"].as_array().unwrap();
    assert!(
        notifications.iter().any(|n| {
            n["surface"] == json!(surface_id)
                && n["body"] == json!("LIVE_OSC_ONLY")
                && n["unread"] == json!(true)
        }),
        "expected LIVE_OSC_ONLY in list_notifications: {payload}"
    );

    let status = client.close_and_wait();
    assert!(status.success(), "mtyx mcp should shut down cleanly on EOF");
}
