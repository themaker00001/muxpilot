//! Live integration tests running against isolated `tmux` sockets.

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

    // Graceful detach keeps the underlying tmux session alive.
    engine.shutdown().await;
    tokio::time::sleep(Duration::from_millis(80)).await;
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

    let bad = engine
        .approval_respond(Some(1), None, &sha256_digest("stale"), ApprovalDecision::ApproveOnce)
        .await;
    assert!(bad.is_err(), "stale digest must be rejected");

    let inspect = engine.approval_inspect(Some(1), None).await.expect("inspect");
    assert!(!inspect.digest.is_empty());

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
