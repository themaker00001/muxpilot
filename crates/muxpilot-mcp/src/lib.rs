//! Compact stdio MCP (Model Context Protocol) adapter for `muxpilot-core`.
//!
//! Exposes a lean 14-tool default surface (keeping LLM context overhead minimal)
//! plus opt-in `advanced` tools (`tmux_raw`, `plugin_call`).

use muxpilot_core::{
    ApprovalDecision, ExecRequest, MuxPilotEngine, OpenSlotRequest,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// MCP server options.
#[derive(Debug, Clone, Default)]
pub struct McpOptions {
    /// Include opt-in advanced tools (`tmux_raw`, `plugin_call`).
    pub enable_advanced: bool,
}

/// Run the stdio MCP JSON-RPC 2.0 loop until stdin closes.
pub async fn serve_stdio(engine: MuxPilotEngine, opts: McpOptions) -> std::io::Result<()> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin);
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                write_json_line(&mut stdout, &err_resp).await?;
                continue;
            }
        };

        // Notifications have no `id` and expect no reply.
        let Some(id) = req.get("id").cloned() else {
            continue;
        };
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let resp = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "muxpilot",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }
            }),
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tool_definitions(opts.enable_advanced) }
            }),
            "tools/call" => {
                let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let call_res = dispatch_tool(&engine, tool_name, &args, opts.enable_advanced).await;
                match call_res {
                    Ok(structured) => {
                        let text = serde_json::to_string_pretty(&structured)
                            .unwrap_or_else(|_| structured.to_string());
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": text }],
                                "structuredContent": structured,
                                "isError": false
                            }
                        })
                    }
                    Err(msg) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": msg }],
                            "isError": true
                        }
                    }),
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("method not found: {method}") }
            }),
        };

        write_json_line(&mut stdout, &resp).await?;
    }

    Ok(())
}

async fn write_json_line(stdout: &mut tokio::io::Stdout, value: &Value) -> std::io::Result<()> {
    let mut s = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    s.push('\n');
    stdout.write_all(s.as_bytes()).await?;
    stdout.flush().await
}

fn parse_slot_arg(args: &Value) -> Result<Option<u32>, String> {
    match args.get("slot") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| if n >= 1 { u32::try_from(n).ok() } else { None })
            .map(Some)
            .ok_or_else(|| format!("invalid slot argument: {v} (expected integer >= 1)")),
    }
}

fn parse_close_slot_arg(args: &Value) -> Result<Option<u32>, String> {
    match args.get("slot") {
        None => Ok(None),
        Some(Value::String(s)) if s == "all" => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| if n >= 1 { u32::try_from(n).ok() } else { None })
            .map(Some)
            .ok_or_else(|| {
                format!("invalid slot argument for pane_close: {v} (expected integer >= 1 or \"all\")")
            }),
    }
}

/// Dispatch a single MCP tool call (exposed publicly for integration tests).
pub async fn dispatch_tool(
    engine: &MuxPilotEngine,
    name: &str,
    args: &Value,
    enable_advanced: bool,
) -> Result<Value, String> {
    let slot = if name == "pane_close" {
        parse_close_slot_arg(args)?
    } else {
        parse_slot_arg(args)?
    };
    let pane_id = args.get("pane_id").and_then(Value::as_str);

    match name {
        "pane_open" => {
            let res = engine
                .open_slot(OpenSlotRequest {
                    slot,
                    window: args.get("window").and_then(Value::as_bool).unwrap_or(false),
                    label: args.get("label").and_then(Value::as_str).map(str::to_owned),
                    borrow_pane_id: args.get("borrow").and_then(Value::as_str).map(str::to_owned),
                })
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "pane_exec" => {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required argument: command".to_owned())?;
            let res = engine
                .exec(ExecRequest {
                    slot,
                    pane_id: pane_id.map(str::to_owned),
                    command: command.to_owned(),
                    timeout_ms: args.get("timeout_ms").and_then(Value::as_u64),
                    until_pattern: args.get("until_pattern").and_then(Value::as_str).map(str::to_owned),
                    quiescence_ms: args.get("quiescence_ms").and_then(Value::as_u64),
                    fold: args.get("fold").and_then(Value::as_bool),
                    redact: args.get("redact").and_then(Value::as_bool),
                })
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "pane_send" => {
            let keys = args
                .get("keys")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required argument: keys".to_owned())?;
            let literal = args.get("literal").and_then(Value::as_bool).unwrap_or(true);
            let enter = args.get("enter").and_then(Value::as_bool).unwrap_or(false);
            let pid = engine
                .send_keys(slot, pane_id, keys, literal, enter)
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({ "pane_id": pid, "sent": true, "literal": literal, "enter": enter }))
        }
        "pane_repl" => {
            let input = args
                .get("input")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required argument: input".to_owned())?;
            let prompt_pattern = args
                .get("prompt_pattern")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required argument: prompt_pattern".to_owned())?;
            let timeout_ms = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(10_000);
            let (matched, read) = engine
                .repl_exec(slot, pane_id, input, prompt_pattern, timeout_ms)
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({ "matched": matched, "read": read }))
        }
        "pane_watch" => {
            let pattern = args
                .get("pattern")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required argument: pattern".to_owned())?;
            let timeout_ms = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(30_000);
            let (matched, read) = engine
                .watch_pattern(slot, pane_id, pattern, timeout_ms)
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({ "matched": matched, "read": read }))
        }
        "pane_close" => {
            let res = engine.close_slot(slot).await.map_err(|e| e.to_string())?;
            Ok(json!({ "results": res }))
        }
        "pane_read" => {
            let since_seq = args.get("since_seq").and_then(Value::as_u64);
            let offset = args
                .get("offset")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok());
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok());
            let fold = args.get("fold").and_then(Value::as_bool);
            let redact = args.get("redact").and_then(Value::as_bool);
            let res = engine
                .read_pane(slot, pane_id, since_seq, offset, limit, fold, redact)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "pane_state" => {
            let res = engine
                .pane_state(slot, pane_id)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "pane_list" => {
            let res = engine.list_panes().await.map_err(|e| e.to_string())?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "slot_list" => {
            let res = engine.list_slots().await;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "approval_inspect" => {
            let res = engine
                .approval_inspect(slot, pane_id)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "approval_respond" => {
            let digest = args
                .get("digest")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required argument: digest".to_owned())?;
            let decision = match args.get("decision").and_then(Value::as_str) {
                Some("approve_once") => ApprovalDecision::ApproveOnce,
                Some("deny") => ApprovalDecision::Deny,
                other => return Err(format!("invalid decision: {other:?} (expected approve_once|deny)")),
            };
            let pid = engine
                .approval_respond(slot, pane_id, digest, decision)
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({ "pane_id": pid, "applied": true, "decision": decision }))
        }
        "trace_tail" => {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(50);
            let res = engine.trace_tail(limit);
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "server_info" => {
            let res = engine.server_info().await;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "tmux_raw" if enable_advanced => {
            const MAX_RAW_CMD_BYTES: usize = 4096;
            let cmd = args
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required argument: command".to_owned())?;
            if cmd.trim().is_empty() {
                return Err("tmux_raw command must not be empty".to_owned());
            }
            if cmd.len() > MAX_RAW_CMD_BYTES {
                return Err(format!(
                    "tmux_raw command exceeds {MAX_RAW_CMD_BYTES} byte limit"
                ));
            }
            if cmd.contains('\n') || cmd.contains('\r') || cmd.contains('\0') {
                return Err(
                    "tmux_raw command must not contain CR, LF, or NUL bytes".to_owned(),
                );
            }
            let verb = cmd.split_whitespace().next().unwrap_or("");
            let preview = muxpilot_vt::redact_secrets(cmd).text;
            let preview_short: String = preview.chars().take(120).collect();
            engine.trace().record(
                "mcp_tmux_raw",
                None,
                json!({ "verb": verb, "preview": preview_short }),
            );
            let out = engine
                .control()
                .execute_raw(cmd)
                .await
                .map_err(|e| e.to_string())?;
            let redacted = muxpilot_vt::redact_secrets(&out);
            Ok(json!({
                "output": redacted.text,
                "redacted_count": redacted.count,
            }))
        }
        "plugin_call" if enable_advanced => {
            const MAX_PLUGIN_PARAMS_BYTES: usize = 256 * 1024;
            const MIN_PLUGIN_TIMEOUT_MS: u64 = 50;
            const MAX_PLUGIN_TIMEOUT_MS: u64 = 30_000;
            let plugin = args
                .get("plugin")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required argument: plugin".to_owned())?;
            let method = args
                .get("method")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required argument: method".to_owned())?;
            let is_safe_ident = |s: &str| {
                !s.is_empty()
                    && s.len() <= 64
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            };
            if !is_safe_ident(plugin) || !is_safe_ident(method) {
                return Err(
                    "plugin and method must be 1..=64 ASCII chars from [A-Za-z0-9_.-]"
                        .to_owned(),
                );
            }
            let params = args.get("params").cloned().unwrap_or_else(|| json!({}));
            let params_bytes = serde_json::to_vec(&params).map_or(usize::MAX, |v| v.len());
            if params_bytes > MAX_PLUGIN_PARAMS_BYTES {
                return Err(format!(
                    "plugin_call params exceed {MAX_PLUGIN_PARAMS_BYTES} byte limit"
                ));
            }
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(5_000)
                .clamp(MIN_PLUGIN_TIMEOUT_MS, MAX_PLUGIN_TIMEOUT_MS);
            engine.trace().record(
                "mcp_plugin_call",
                None,
                json!({ "plugin": plugin, "method": method, "timeout_ms": timeout_ms }),
            );
            engine
                .call_plugin(plugin, method, params, timeout_ms)
                .await
                .map_err(|e| e.to_string())
        }
        _ => Err(format!("unknown or disabled tool: {name}")),
    }
}

/// Return MCP tool schema definitions (14 default + 2 opt-in advanced).
#[must_use]
pub fn tool_definitions(enable_advanced: bool) -> Vec<Value> {
    let mut tools = vec![
        json!({
            "name": "pane_open",
            "description": "Open or reuse a managed tmux slot (split, dedicated window, or borrow an idle user pane).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "slot": { "type": "integer", "minimum": 1 },
                    "window": { "type": "boolean" },
                    "label": { "type": "string" },
                    "borrow": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "pane_exec",
            "description": "Execute a bare command over native tmux -C with kernel readiness check, 5-layer completion, folding, and secret redaction.",
            "inputSchema": {
                "type": "object",
                "required": ["command"],
                "properties": {
                    "slot": { "type": "integer" },
                    "pane_id": { "type": "string" },
                    "command": { "type": "string" },
                    "timeout_ms": { "type": "integer" },
                    "until_pattern": { "type": "string" },
                    "quiescence_ms": { "type": "integer" },
                    "fold": { "type": "boolean" },
                    "redact": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "pane_send",
            "description": "Send literal text (literal=true) or symbolic tmux key names like C-c/Enter/Escape (literal=false, bypasses readiness guards).",
            "inputSchema": {
                "type": "object",
                "required": ["keys"],
                "properties": {
                    "slot": { "type": "integer" },
                    "pane_id": { "type": "string" },
                    "keys": { "type": "string" },
                    "literal": { "type": "boolean" },
                    "enter": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "pane_repl",
            "description": "Send input to an interactive REPL and wait until prompt_pattern reappears.",
            "inputSchema": {
                "type": "object",
                "required": ["input", "prompt_pattern"],
                "properties": {
                    "slot": { "type": "integer" },
                    "pane_id": { "type": "string" },
                    "input": { "type": "string" },
                    "prompt_pattern": { "type": "string" },
                    "timeout_ms": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "pane_watch",
            "description": "Event-driven wait for a regex/literal pattern on live tmux -C %output.",
            "inputSchema": {
                "type": "object",
                "required": ["pattern"],
                "properties": {
                    "slot": { "type": "integer" },
                    "pane_id": { "type": "string" },
                    "pattern": { "type": "string" },
                    "timeout_ms": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "pane_close",
            "description": "Close an owned slot (or 'all'). Borrowed user panes are released with zero keys sent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "slot": { "oneOf": [{ "type": "integer" }, { "const": "all" }] }
                }
            }
        }),
        json!({
            "name": "pane_read",
            "description": "Read delta output (since_seq) or paged raw history (offset/limit) with optional token folding and secret redaction.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "slot": { "type": "integer" },
                    "pane_id": { "type": "string" },
                    "since_seq": { "type": "integer" },
                    "offset": { "type": "integer" },
                    "limit": { "type": "integer" },
                    "fold": { "type": "boolean" },
                    "redact": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "pane_state",
            "description": "Inspect semantic pane state (idle_shell, running, waiting_for_input, permission_prompt, alternate_screen_tui, dead) + kernel TTY flags.",
            "inputSchema": {
                "type": "object",
                "properties": { "slot": { "type": "integer" }, "pane_id": { "type": "string" } }
            }
        }),
        json!({
            "name": "pane_list",
            "description": "List all panes in the attached tmux session with ownership and slot info.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "slot_list",
            "description": "List all slots held by this muxpilot instance.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "approval_inspect",
            "description": "Inspect a pane for a permission prompt and capture its SHA-256 screen digest.",
            "inputSchema": {
                "type": "object",
                "properties": { "slot": { "type": "integer" }, "pane_id": { "type": "string" } }
            }
        }),
        json!({
            "name": "approval_respond",
            "description": "Respond (approve_once or deny) only if the visible screen SHA-256 digest matches under a send lock.",
            "inputSchema": {
                "type": "object",
                "required": ["digest", "decision"],
                "properties": {
                    "slot": { "type": "integer" },
                    "pane_id": { "type": "string" },
                    "digest": { "type": "string" },
                    "decision": { "type": "string", "enum": ["approve_once", "deny"] }
                }
            }
        }),
        json!({
            "name": "trace_tail",
            "description": "Read recent flight-recorder trace events (including latency, flow control, and contained panics).",
            "inputSchema": {
                "type": "object",
                "properties": { "limit": { "type": "integer" } }
            }
        }),
        json!({
            "name": "server_info",
            "description": "Report muxpilot version, tmux version, detected capabilities, open slots, and plugin status.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
    ];

    if enable_advanced {
        tools.push(json!({
            "name": "tmux_raw",
            "description": "Run any tmux command directly over the persistent control-mode pipe.",
            "inputSchema": {
                "type": "object",
                "required": ["command"],
                "properties": { "command": { "type": "string" } }
            }
        }));
        tools.push(json!({
            "name": "plugin_call",
            "description": "Invoke an RPC method on an out-of-process Python plugin.",
            "inputSchema": {
                "type": "object",
                "required": ["plugin", "method"],
                "properties": {
                    "plugin": { "type": "string" },
                    "method": { "type": "string" },
                    "params": { "type": "object" },
                    "timeout_ms": { "type": "integer" }
                }
            }
        }));
    }

    tools
}
