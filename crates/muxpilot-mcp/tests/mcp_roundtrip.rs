//! End-to-end tests for the compact MCP tool surface over live `tmux`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use muxpilot_core::{EngineConfig, MuxPilotEngine, TmuxSocket};
use muxpilot_mcp::{dispatch_tool, tool_definitions};
use serde_json::json;
use std::process::Stdio;
use tokio::process::Command;

#[tokio::test]
async fn mcp_default_surface_and_roundtrip() {
    let tools = tool_definitions(false);
    assert_eq!(tools.len(), 14, "default MCP surface should be compact (14 tools)");
    let adv_tools = tool_definitions(true);
    assert_eq!(adv_tools.len(), 16);

    let dir = tempfile::tempdir().expect("tempdir");
    let sock = dir.path().join("mcp.sock");
    let engine = MuxPilotEngine::start(EngineConfig {
        socket: TmuxSocket {
            socket_path: Some(sock.clone()),
            socket_name: None,
            ssh: None,
        },
        session: "it-mcp".to_owned(),
        ..EngineConfig::default()
    })
    .await
    .expect("start engine");

    let info = dispatch_tool(&engine, "server_info", &json!({}), false)
        .await
        .expect("server_info");
    assert_eq!(info["session"], "it-mcp");

    let open = dispatch_tool(&engine, "pane_open", &json!({ "slot": 1, "label": "mcp" }), false)
        .await
        .expect("pane_open");
    assert_eq!(open["created"], true);

    let exec = dispatch_tool(
        &engine,
        "pane_exec",
        &json!({ "slot": 1, "command": "echo mcp-roundtrip-ok", "timeout_ms": 15000 }),
        false,
    )
    .await
    .expect("pane_exec");
    assert!(
        exec["read"]["text"].as_str().unwrap_or("").contains("mcp-roundtrip-ok"),
        "exec output: {exec}"
    );

    // Advanced tool must be rejected when not opted in.
    assert!(dispatch_tool(&engine, "tmux_raw", &json!({ "command": "list-panes" }), false).await.is_err());

    // Even with --advanced, control-mode newline injection and unsafe plugin identifiers are rejected.
    assert!(
        dispatch_tool(&engine, "tmux_raw", &json!({ "command": "list-panes\nkill-server" }), true)
            .await
            .is_err()
    );
    assert!(
        dispatch_tool(
            &engine,
            "plugin_call",
            &json!({ "plugin": "../evil", "method": "ping" }),
            true
        )
        .await
        .is_err()
    );
    let raw_ok = dispatch_tool(&engine, "tmux_raw", &json!({ "command": "list-panes" }), true)
        .await
        .expect("safe tmux_raw");
    assert!(raw_ok.get("output").is_some() && raw_ok.get("redacted_count").is_some());

    // MP-003: invalid slot values must error instead of falling back to closing all slots.
    assert!(dispatch_tool(&engine, "pane_close", &json!({ "slot": "1" }), false).await.is_err());
    assert!(dispatch_tool(&engine, "pane_close", &json!({ "slot": -1 }), false).await.is_err());
    assert!(dispatch_tool(&engine, "pane_close", &json!({ "slot": 0 }), false).await.is_err());

    let closed = dispatch_tool(&engine, "pane_close", &json!({ "slot": "all" }), false)
        .await
        .expect("pane_close");
    assert_eq!(closed["results"][0]["action"], "killed");

    engine.shutdown().await;
    let _ = Command::new("tmux")
        .arg("-S")
        .arg(&sock)
        .arg("kill-server")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
}
