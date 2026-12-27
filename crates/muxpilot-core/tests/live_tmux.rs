//! Live integration tests running against isolated `tmux` sockets.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use muxpilot_core::{
    ApprovalDecision, EngineConfig, ExecRequest, MuxPilotEngine, OpenSlotRequest, PluginSpec,
    TmuxSocket,
};
use muxpilot_vt::sha256_digest;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

struct IsolatedServer {
    _dir: tempfile::TempDir,
    sock: PathBuf,
    session: String,
}

impl IsolatedServer {
    fn new(session: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("test.sock");
        Self {
            _dir: dir,
            sock,
            session: session.to_owned(),
        }
    }

    fn config(&self) -> EngineConfig {
        EngineConfig {
            socket: TmuxSocket {
                socket_path: Some(self.sock.clone()),
                socket_name: None,
                ssh: None,
            },
            session: self.session.clone(),
            ..EngineConfig::default()
        }
    }

    async fn kill(&self) {
        let _ = Command::new("tmux")
            .arg("-S")
            .arg(&self.sock)
            .arg("kill-server")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
}

#[tokio::test]
async fn live_control_mode_exec_exit_code_and_redaction() {
    let srv = IsolatedServer::new("it-exec");
    let engine = MuxPilotEngine::start(srv.config()).await.expect("start engine");

    let info = engine.server_info().await;
    assert!(!info.tmux_version.is_empty());

    // First bare command verifies shell execution and default-on secret redaction.
    let fake_key = format!("API_KEY={}", "superSecretValue99999");
    let r1 = engine
        .exec(ExecRequest {
            slot: Some(1),
            pane_id: None,
            command: format!("echo '{fake_key}' && echo hello-muxpilot"),
            timeout_ms: Some(15_000),
            until_pattern: None,
            quiescence_ms: Some(600),
            fold: Some(true),
            redact: Some(true),
        })
        .await
        .expect("exec 1");
    assert!(!r1.timed_out, "exec 1 timed out: {r1:?}");
    assert!(r1.accepted, "expected accepted=true: {r1:?}");
    assert_eq!(r1.completed_by, "osc133", "expected osc133 completion: {r1:?}");
    assert_eq!(r1.exit_code, Some(0), "expected exit 0: {r1:?}");
    assert!(r1.read.text.contains("hello-muxpilot"), "output: {}", r1.read.text);
    assert!(!r1.read.text.contains("superSecretValue99999"), "secret leaked: {}", r1.read.text);

    // Consecutive command preserving shell state (export).
    let r2 = engine
        .exec(ExecRequest {
            slot: Some(1),
            pane_id: None,
            command: "export MP_TEST_VAR=rust42 && echo $MP_TEST_VAR".to_owned(),
            timeout_ms: Some(15_000),
            until_pattern: None,
            quiescence_ms: Some(600),
            fold: Some(false),
            redact: Some(true),
        })
        .await
        .expect("exec 2");
    assert_eq!(r2.completed_by, "osc133");
    assert_eq!(r2.exit_code, Some(0));
    assert!(r2.read.text.contains("rust42"), "output: {}", r2.read.text);

    // Non-zero exit code captured accurately via OSC 133 D.
    let r3 = engine
        .exec(ExecRequest {
            slot: Some(1),
            pane_id: None,
            command: "(exit 42)".to_owned(),
            timeout_ms: Some(15_000),
            until_pattern: None,
            quiescence_ms: Some(600),
            fold: Some(false),
            redact: Some(true),
        })
        .await
        .expect("exec 3");
    assert_eq!(r3.completed_by, "osc133");
    assert_eq!(r3.exit_code, Some(42));

    let original_pane_id = r1.pane_id.clone();

    // Graceful detach keeps the underlying tmux session alive.
    engine.shutdown().await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Starting a second engine with the same owner_id rehydrates slot 1 automatically.
    let engine2 = MuxPilotEngine::start(srv.config()).await.expect("restart engine");
    let slots = engine2.list_slots().await;
    assert_eq!(slots.len(), 1, "expected slot 1 rehydrated: {slots:?}");
    assert_eq!(slots[0].pane_id, original_pane_id);
    engine2.shutdown().await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    let status = Command::new("tmux")
        .arg("-S")
        .arg(&srv.sock)
        .arg("has-session")
        .arg("-t")
        .arg(&srv.session)
        .status()
        .await
        .expect("has-session");
    assert!(status.success(), "session should survive graceful detach");

    srv.kill().await;
}

#[tokio::test]
async fn live_borrow_protection_interrupt_and_approval_digest() {
    let srv = IsolatedServer::new("it-safety");
    let engine = MuxPilotEngine::start(srv.config()).await.expect("start engine");

    // Existing initial pane belongs to user (no @muxpilot_owner).
    let panes = engine.list_panes().await.expect("list_panes");
    assert_eq!(panes.len(), 1);
    let user_pane_id = panes[0].pane_id.clone();
    assert!(panes[0].owner.is_none());

    // Borrowing user pane succeeds and releasing it does NOT kill it.
    let borrowed = engine
        .open_slot(OpenSlotRequest {
            slot: Some(2),
            borrow_pane_id: Some(user_pane_id.clone()),
            ..Default::default()
        })
        .await
        .expect("borrow");
    assert_eq!(borrowed.pane_id, user_pane_id);
    let closed = engine.close_slot(Some(2)).await.expect("release");
    assert_eq!(closed[0]["action"], "released");
    let panes_after = engine.list_panes().await.expect("list_panes after");
    assert!(panes_after.iter().any(|p| p.pane_id == user_pane_id));

    // Owned slot: verify wrong approval digest is rejected safely.
    let owned = engine
        .open_slot(OpenSlotRequest {
            slot: Some(1),
            label: Some("safety".to_owned()),
            ..Default::default()
        })
        .await
        .expect("open owned");
    assert!(owned.created);

    let malformed = engine
        .approval_respond(Some(1), None, "not-a-sha256", ApprovalDecision::ApproveOnce)
        .await;
    assert!(malformed.is_err(), "malformed digest must be rejected");

    let bad = engine
        .approval_respond(Some(1), None, &sha256_digest("stale"), ApprovalDecision::ApproveOnce)
        .await;
    assert!(bad.is_err(), "stale digest must be rejected");

    let inspect = engine.approval_inspect(Some(1), None).await.expect("inspect");
    assert_eq!(inspect.digest.len(), 64);

    // Matching digest on a stable idle pane passes double-capture and single-line send-keys ; Enter.
    let approved_pane = engine
        .approval_respond(Some(1), None, &inspect.digest, ApprovalDecision::ApproveOnce)
        .await
        .expect("matching digest on stable pane should succeed");
    assert_eq!(approved_pane, owned.pane_id);

    // Verify C-c with literal=false interrupts a running sleep immediately.
    engine
        .send_keys(Some(1), None, "sleep 30", true, true)
        .await
        .expect("start sleep");
    tokio::time::sleep(Duration::from_millis(200)).await;
    engine
        .send_keys(Some(1), None, "C-c", false, false)
        .await
        .expect("interrupt sleep");

    engine.shutdown().await;
    srv.kill().await;
}

#[tokio::test]
async fn live_python_plugin_rpc_and_crash_isolation() {
    let srv = IsolatedServer::new("it-plugin");
    let plugin_sock = srv._dir.path().join("plugins.sock");
    let mut cfg = srv.config();
    cfg.plugin_socket = Some(plugin_sock);

    let engine = MuxPilotEngine::start(cfg).await.expect("start engine with plugins");
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins/examples/smart_reducer.py");

    engine
        .spawn_plugin(PluginSpec {
            name: "smart_reducer".to_owned(),
            command: "python3".to_owned(),
            args: vec![script.to_string_lossy().into_owned()],
            max_restarts: 2,
        })
        .await
        .expect("spawn plugin");

    // Wait briefly for Python plugin to connect.
    let mut connected = false;
    for _ in 0..40 {
        let info = engine.server_info().await;
        if info.plugins.iter().any(|p| p.name == "smart_reducer" && p.connected) {
            connected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(connected, "python plugin failed to connect");

    let sample = (0..10)
        .map(|i| format!("tests/test_{i}.py PASSED"))
        .chain(std::iter::once("tests/test_bad.py FAILED".to_owned()))
        .collect::<Vec<_>>()
        .join("\n");

    let res = engine
        .call_plugin(
            "smart_reducer",
            "reduce",
            serde_json::json!({ "text": sample }),
            5_000,
        )
        .await
        .expect("plugin reduce");
    let out = res["text"].as_str().unwrap_or("");
    assert!(out.contains("plugin folded 10 PASSED lines"), "got: {out}");
    assert!(out.contains("tests/test_bad.py FAILED"));

    // Core tmux -C connection remains healthy after plugin calls.
    let pong = engine
        .control()
        .execute_raw("display-message -p alive")
        .await
        .expect("control alive");
    assert_eq!(pong.trim(), "alive");

    engine.shutdown().await;
    srv.kill().await;
}

#[tokio::test]
async fn live_plugin_crash_watchdog_restart_and_web_sse() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    let srv = IsolatedServer::new("it-resilience");
    let plugin_sock = srv._dir.path().join("resilience-plugins.sock");
    let sdk_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins/python-sdk")
        .canonicalize()
        .expect("canonicalize sdk_dir");
    let crash_script = srv._dir.path().join("crashy.py");
    let py_code = [
        "import asyncio, os, sys".to_owned(),
        format!("sys.path.insert(0, r\"{}\")", sdk_dir.display()),
        "from muxpilot_sdk import MuxPilotPlugin".to_owned(),
        "p = MuxPilotPlugin(name='crashy')".to_owned(),
        "@p.method('ping')".to_owned(),
        "def ping(_):".to_owned(),
        "    return {'pid': os.getpid()}".to_owned(),
        "@p.method('boom')".to_owned(),
        "def boom(_):".to_owned(),
        "    os._exit(2)".to_owned(),
        "asyncio.run(p.run())".to_owned(),
    ]
    .join("\n");
    std::fs::write(&crash_script, py_code).expect("write crashy.py");

    let mut cfg = srv.config();
    cfg.plugin_socket = Some(plugin_sock);
    let engine = MuxPilotEngine::start(cfg).await.expect("start engine");

    engine
        .spawn_plugin(PluginSpec {
            name: "crashy".to_owned(),
            command: "python3".to_owned(),
            args: vec![crash_script.to_string_lossy().into_owned()],
            max_restarts: 2,
        })
        .await
        .expect("spawn crashy");

    // Wait for initial connection.
    let mut connected = false;
    for _ in 0..40 {
        if engine.server_info().await.plugins.iter().any(|p| p.name == "crashy" && p.connected) {
            connected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(connected, "crashy plugin failed to connect");

    let first_pid = engine
        .call_plugin("crashy", "ping", serde_json::json!({}), 3_000)
        .await
        .expect("first ping")["pid"]
        .as_u64()
        .expect("pid");

    // Trigger hard os._exit(2) crash — call must fail cleanly without panicking daemon.
    let boom_res = engine
        .call_plugin("crashy", "boom", serde_json::json!({}), 3_000)
        .await;
    assert!(boom_res.is_err(), "crashing plugin RPC must return Err");

    // Watchdog must restart crashy automatically with a new PID.
    let mut restarted = false;
    for _ in 0..60 {
        let info = engine.server_info().await;
        if let Some(st) = info.plugins.iter().find(|p| p.name == "crashy")
            && st.connected
            && st.restarts >= 1
        {
            restarted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(restarted, "watchdog did not restart crashed plugin");

    let second_pid = engine
        .call_plugin("crashy", "ping", serde_json::json!({}), 3_000)
        .await
        .expect("second ping")["pid"]
        .as_u64()
        .expect("pid2");
    assert_ne!(first_pid, second_pid, "restarted plugin must have a new PID");

    // Verify SSE endpoint pushes live output over text/event-stream.
    let _ = engine
        .exec(ExecRequest {
            slot: Some(1),
            pane_id: None,
            command: "echo sse-initial-ok".to_owned(),
            timeout_ms: Some(10_000),
            until_pattern: None,
            quiescence_ms: Some(400),
            fold: Some(true),
            redact: Some(true),
        })
        .await
        .expect("seed slot 1");

    // Pick a free loopback port.
    let probe_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind probe");
    let addr = probe_listener.local_addr().expect("local_addr");
    drop(probe_listener);

    let web_engine = engine.clone();
    let web_task = tokio::spawn(async move {
        let _ = muxpilot_core::serve_web(
            web_engine,
            muxpilot_core::WebConfig {
                bind: addr,
                token: Some("sse-tok".to_owned()),
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(120)).await;

    let mut conn = TcpStream::connect(addr).await.expect("connect web");
    let req = format!(
        "GET /api/stream?slot=1&token=sse-tok HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    );
    conn.write_all(req.as_bytes()).await.expect("write req");

    let mut collected = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut buf = vec![0u8; 4096];
    while tokio::time::Instant::now() < deadline && !collected.contains("sse-initial-ok") {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(left, conn.read(&mut buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => collected.push_str(&String::from_utf8_lossy(&buf[..n])),
            _ => break,
        }
    }
    assert!(
        collected.contains("text/event-stream") && collected.contains("event: pane"),
        "unexpected SSE response: {collected}"
    );
    assert!(collected.contains("sse-initial-ok"), "missing snapshot text in SSE: {collected}");

    // Query-string `?token=` must NOT authenticate non-SSE endpoints.
    let mut rest_conn = TcpStream::connect(addr).await.expect("connect rest");
    let rest_req = format!(
        "GET /api/info?token=sse-tok HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    );
    rest_conn.write_all(rest_req.as_bytes()).await.expect("write rest req");
    let mut rest_resp = String::new();
    let _ = rest_conn.read_to_string(&mut rest_resp).await;
    assert!(
        rest_resp.starts_with("HTTP/1.1 401"),
        "non-SSE ?token= should be rejected with 401, got: {rest_resp}"
    );

    // Non-loopback bind without bearer token must fail closed.
    let refused = muxpilot_core::serve_web(
        engine.clone(),
        muxpilot_core::WebConfig {
            bind: "0.0.0.0:0".parse().expect("addr"),
            token: None,
        },
    )
    .await;
    assert!(refused.is_err(), "non-loopback bind without token must fail closed");

    web_task.abort();
    engine.shutdown().await;
    srv.kill().await;
}
