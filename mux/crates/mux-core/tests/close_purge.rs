//! Issue #217: closing a surface purges its named-agent registration and
//! its durable notification rows — over the control socket, through the
//! verbs a client actually uses.
//!
//! Before the fix only the PTY reader's exit path dropped a surface's rows,
//! so an explicitly closed pane kept its notification ring (and every
//! client's read mark for it) until — and unless — its child's EOF was
//! observed, and a handle on the surface kept its agent report. Here each
//! close path is driven the way a client drives it (`close-pane`,
//! `close-workspace`; session shutdown for the gc path) and the client's
//! view is checked afterwards: `list-agents` shows no ghost row, a
//! `subscribe` replay carries no notification for the dead surface,
//! `notify-ack` has nothing outstanding, and — the user-visible point —
//! `agent-register` accepts the freed name again instead of
//! `agent_name_taken`.

#![cfg(unix)] // exercises unix PTY and AF_UNIX machinery

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use mux_core::platform::transport;
use mux_core::{Mux, SurfaceOptions};
use serde_json::{json, Value};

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

/// Read one JSON line, returning `None` on EOF or a read timeout.
fn read_line(reader: &mut impl BufRead) -> Option<Value> {
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => None,
        Ok(_) => serde_json::from_str(&line).ok(),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            None
        }
        Err(e) => panic!("socket read failed: {e}"),
    }
}

/// A live session with two `/bin/cat` workspaces plus its control socket:
/// `doomed` carries the named agent `worker` and two durable notifications,
/// `keeper` one notification. Client `marked` has acked the doomed pane's
/// rows, so it holds a read mark for it. RAII: dropping removes the
/// session's `.sock`/`.pid` pair.
struct PurgeServer {
    mux: Arc<Mux>,
    sock: PathBuf,
    doomed: u64,
    doomed_workspace: u64,
    keeper: u64,
}

impl Drop for PurgeServer {
    fn drop(&mut self) {
        mux_core::server::cleanup(&self.sock);
    }
}

fn purge_server(prefix: &str) -> PurgeServer {
    isolate_runtime_dir();
    let mux = Mux::new(
        unique_session(prefix),
        SurfaceOptions {
            // A stub child so nothing depends on the user's login shell.
            command: Some(vec!["/bin/cat".to_string()]),
            ..Default::default()
        },
    );
    let doomed = mux.new_workspace(Some("doomed".into()), None).unwrap();
    let keeper = mux.new_workspace(Some("keeper".into()), None).unwrap();
    let doomed_workspace =
        mux.with_state(|s| s.workspaces.iter().find(|ws| ws.name == "doomed").unwrap().id);
    let sock = mux_core::server::serve(mux.clone(), None).unwrap();

    // The registration `mtyx agent start` performs, at hook authority.
    let register = rpc(
        &sock,
        json!({"id": 1, "cmd": "agent-register", "surface": doomed.id, "agent": "worker"}),
    );
    assert_eq!(register["ok"], json!(true), "register failed: {register}");
    // The duplicate-name scan sees it while the pane is open.
    let dup = rpc(
        &sock,
        json!({"id": 2, "cmd": "agent-register", "surface": keeper.id, "agent": "worker"}),
    );
    assert_eq!(dup["code"], json!("agent_name_taken"), "expected the name to be held: {dup}");

    mux.record_notification(doomed.id, String::new(), "doomed-1".into());
    mux.record_notification(doomed.id, String::new(), "doomed-2".into());
    mux.record_notification(keeper.id, String::new(), "keeper-1".into());
    let ack =
        rpc(&sock, json!({"id": 3, "cmd": "notify-ack", "client": "marked", "surface": doomed.id}));
    assert_eq!(ack["data"]["acked"].as_array().unwrap().len(), 1, "ack before close: {ack}");
    assert!(mux.client_read_mark("marked", doomed.id).is_some());

    PurgeServer { mux, sock, doomed: doomed.id, doomed_workspace, keeper: keeper.id }
}

/// The client's view after the doomed pane closed: no ghost `list-agents`
/// row, a fresh client's `subscribe` replays only the keeper's row,
/// `notify-ack` has nothing outstanding for anyone, the acking client's
/// read mark for the dead surface is gone, and the name is free again.
fn assert_purged_over_the_socket(server: &PurgeServer) {
    let list = rpc(&server.sock, json!({"id": 10, "cmd": "list-agents"}));
    assert_eq!(list["ok"], json!(true), "{list}");
    let agents = list["data"]["agents"].as_array().unwrap();
    assert!(
        agents.iter().all(|a| a["surface"].as_u64() != Some(server.doomed)),
        "ghost agent row for the closed pane: {list}"
    );
    assert!(
        agents.iter().all(|a| a["agent"].as_str() != Some("worker")),
        "the closed pane still holds its name: {list}"
    );

    // A client that never acked: subscribe replays its unread records
    // before the reply line — only the keeper's may appear.
    let stream = connect(&server.sock);
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut writer = stream.try_clone_box().unwrap();
    let mut reader = BufReader::new(stream);
    writeln!(writer, "{}", json!({"id": 11, "cmd": "subscribe", "client": "late"})).unwrap();
    let mut replayed = Vec::new();
    let mut replied = false;
    while let Some(value) = read_line(&mut reader) {
        if value.get("ok").is_some() {
            replied = true;
            break;
        }
        replayed.push(value);
    }
    assert!(replied, "subscribe never replied");
    let surfaces: Vec<u64> = replayed
        .iter()
        .filter(|v| v["event"] == json!("notification"))
        .filter_map(|v| v["surface"].as_u64())
        .collect();
    assert_eq!(surfaces, vec![server.keeper], "replay carried a ghost row: {replayed:?}");
    drop(writer);
    drop(reader);

    // Nothing is outstanding for a client that acks everything now ...
    let ack = rpc(&server.sock, json!({"id": 12, "cmd": "notify-ack", "client": "sweeper"}));
    let acked: Vec<u64> = ack["data"]["acked"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["surface"].as_u64())
        .collect();
    assert_eq!(acked, vec![server.keeper], "only the keeper's row is left to ack: {ack}");
    // ... and the pre-close ack's read mark did not outlive its pane.
    assert_eq!(
        server.mux.client_read_mark("marked", server.doomed),
        None,
        "read mark for the closed pane survived"
    );
    assert!(
        server.mux.notifications_for(server.doomed).is_empty(),
        "the closed pane's ring survived"
    );
    assert_eq!(server.mux.notifications_for(server.keeper).len(), 1, "other panes are untouched");
}

/// Issue #217: the name is reusable — `agent-register` accepts it on a
/// live pane instead of `agent_name_taken`, and it addresses that pane.
fn assert_name_reusable_over_the_socket(server: &PurgeServer) {
    let register = rpc(
        &server.sock,
        json!({"id": 20, "cmd": "agent-register", "surface": server.keeper, "agent": "worker"}),
    );
    assert_eq!(register["ok"], json!(true), "the closed pane must not hold its name: {register}");
    assert_eq!(register["data"]["surface"], json!(server.keeper));
    let list = rpc(&server.sock, json!({"id": 21, "cmd": "list-agents"}));
    let workers: Vec<u64> = list["data"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["agent"].as_str() == Some("worker"))
        .filter_map(|a| a["surface"].as_u64())
        .collect();
    assert_eq!(workers, vec![server.keeper], "exactly one registration after reuse: {list}");
}

/// AC1/AC2/AC3/AC4, pane close: `close-pane` purges the pane's rows and
/// frees the name.
#[test]
fn close_pane_purges_agent_and_notification_rows() {
    let server = purge_server("issue217-close-pane");
    let pane = server.mux.with_state(|s| s.pane_of(server.doomed).unwrap());
    let close = rpc(&server.sock, json!({"id": 5, "cmd": "close-pane", "pane": pane}));
    assert_eq!(close["ok"], json!(true), "close-pane failed: {close}");
    server.mux.with_state(|s| assert!(!s.panes.contains_key(&pane)));

    assert_purged_over_the_socket(&server);
    assert_name_reusable_over_the_socket(&server);
}

/// AC1/AC2/AC3/AC4, workspace close: `close-workspace` purges every
/// pane's rows in it and frees the name.
#[test]
fn close_workspace_purges_agent_and_notification_rows() {
    let server = purge_server("issue217-close-workspace");
    // A second pane in the doomed workspace, so the close spans a batch.
    let extra = server.mux.new_screen(Some(server.doomed_workspace), None).unwrap();
    server.mux.record_notification(extra.id, String::new(), "extra".into());
    let close = rpc(
        &server.sock,
        json!({"id": 5, "cmd": "close-workspace", "workspace": server.doomed_workspace}),
    );
    assert_eq!(close["ok"], json!(true), "close-workspace failed: {close}");
    assert_eq!(close["data"]["closed"].as_array().unwrap().len(), 1, "{close}");
    server.mux.with_state(|s| {
        assert!(s.workspaces.iter().all(|ws| ws.id != server.doomed_workspace));
        assert!(s.surfaces.contains_key(&server.keeper), "the keeper survives");
    });
    assert!(
        server.mux.notifications_for(extra.id).is_empty(),
        "the batch's other pane kept its ring"
    );

    assert_purged_over_the_socket(&server);
    assert_name_reusable_over_the_socket(&server);
}

/// AC1/AC3, session gc: tearing the session down leaves a client nothing
/// to observe — no agent row, no notification replay, nothing to ack.
#[test]
fn shutdown_purges_agent_and_notification_rows() {
    let server = purge_server("issue217-shutdown");
    // A second named agent on the keeper, so both panes own rows.
    let register = rpc(
        &server.sock,
        json!({"id": 4, "cmd": "agent-register", "surface": server.keeper, "agent": "keeper-agent"}),
    );
    assert_eq!(register["ok"], json!(true), "{register}");

    server.mux.shutdown();

    let list = rpc(&server.sock, json!({"id": 10, "cmd": "list-agents"}));
    assert_eq!(list["ok"], json!(true), "{list}");
    assert_eq!(
        list["data"]["agents"].as_array().unwrap().len(),
        0,
        "no agent registration may outlive the session: {list}"
    );
    let ack = rpc(&server.sock, json!({"id": 11, "cmd": "notify-ack", "client": "sweeper"}));
    assert_eq!(
        ack["data"]["acked"].as_array().unwrap().len(),
        0,
        "rows outlived the session: {ack}"
    );
    assert_eq!(ack["data"]["unread"], json!(0), "{ack}");
    assert_eq!(
        server.mux.client_read_mark("marked", server.doomed),
        None,
        "read mark outlived the session"
    );
}
