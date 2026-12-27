//! Lightweight, zero-extra-dependency HTTP/1.1 tablet companion bridge.
//!
//! Binds `127.0.0.1` by default (optional bearer token auth for LAN/Tailscale
//! access) and exposes both a responsive tablet HTML interface and clean JSON
//! endpoints backed directly by [`MuxPilotEngine`].

use crate::engine::{ApprovalDecision, ExecRequest, MuxPilotEngine, OpenSlotRequest};
use crate::error::CoreError;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{info, warn};

/// Configuration for the tablet companion HTTP bridge.
#[derive(Debug, Clone)]
pub struct WebConfig {
    /// Listen address (default `127.0.0.1:7878`).
    pub bind: SocketAddr,
    /// Optional shared bearer token required on `/api/*` requests.
    pub token: Option<String>,
}

/// Start the companion HTTP server until `shutdown` resolves or the listener fails.
///
/// Fails closed if bound to a non-loopback address without a non-empty bearer token.
pub async fn serve_web(engine: MuxPilotEngine, cfg: WebConfig) -> Result<(), CoreError> {
    let cleaned_token = cfg
        .token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    if !cfg.bind.ip().is_loopback() && cleaned_token.is_none() {
        return Err(CoreError::PolicyRefused(format!(
            "refusing to bind muxpilot web to non-loopback address {} without a non-empty bearer token (--token or MUXPILOT_WEB_TOKEN)",
            cfg.bind
        )));
    }
    if let Some(ref t) = cleaned_token
        && t.len() < 16
    {
        warn!(
            bind = %cfg.bind,
            "muxpilot web bearer token is shorter than 16 characters; consider using a stronger random secret"
        );
    }

    let listener = TcpListener::bind(cfg.bind).await?;
    let local_addr = listener.local_addr()?;
    info!(addr = %local_addr, "muxpilot tablet companion bridge listening");

    let token = Arc::new(cleaned_token);
    let conn_limit = Arc::new(tokio::sync::Semaphore::new(64));
    let sse_limit = Arc::new(tokio::sync::Semaphore::new(MAX_SSE_STREAMS));

    loop {
        let (stream, _peer) = listener.accept().await?;
        let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
            warn!("muxpilot web max concurrent connections reached; dropping connection");
            drop(stream);
            continue;
        };
        let eng = engine.clone();
        let tok = Arc::clone(&token);
        let sse = Arc::clone(&sse_limit);
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = handle_connection(stream, eng, tok, sse).await {
                warn!(error = %e, "web connection error");
            }
        });
    }
}

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_REQUEST_BYTES: usize = 256 * 1024;
const MAX_SSE_STREAMS: usize = 16;
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Extract the bare host (without optional `:port`) from an authority string like
/// `127.0.0.1:7878`, `localhost`, or `[::1]:7878`.
fn extract_host(authority: &str) -> &str {
    let trimmed = authority.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return trimmed.get(..end.saturating_add(2)).unwrap_or(trimmed);
        }
        return trimmed;
    }
    trimmed.rsplit_once(':').map_or(trimmed, |(h, _)| h)
}

fn is_loopback_host(authority: &str) -> bool {
    let host = extract_host(authority);
    host.eq_ignore_ascii_case("127.0.0.1")
        || host.eq_ignore_ascii_case("localhost")
        || host.eq_ignore_ascii_case("[::1]")
}

fn is_allowed_origin(origin: &str, host_header: Option<&str>) -> bool {
    let trimmed = origin.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.eq_ignore_ascii_case("null") {
        return false;
    }
    let Some(stripped) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    else {
        return false;
    };
    let origin_authority = stripped.split('/').next().unwrap_or("");
    if origin_authority.is_empty() {
        return false;
    }
    if let Some(h) = host_header
        && origin_authority.eq_ignore_ascii_case(h.trim())
    {
        return true;
    }
    is_loopback_host(origin_authority)
}

async fn handle_connection(
    mut stream: TcpStream,
    engine: MuxPilotEngine,
    token: Arc<Option<String>>,
    sse_limit: Arc<tokio::sync::Semaphore>,
) -> Result<(), CoreError> {
    let mut buf = vec![0u8; 8192];
    let mut total = Vec::new();
    let header_end;

    loop {
        let n = match tokio::time::timeout(READ_TIMEOUT, stream.read(&mut buf)).await {
            Ok(res) => res?,
            Err(_) => {
                let _ = write_response(
                    &mut stream,
                    "408 Request Timeout",
                    "application/json",
                    r#"{"error":"request timed out"}"#,
                )
                .await;
                return Ok(());
            }
        };
        if n == 0 {
            return Ok(());
        }
        let chunk = buf.get(..n).unwrap_or(&[]);
        total.extend_from_slice(chunk);
        if let Some(pos) = find_double_crlf(&total) {
            if pos > MAX_HEADER_BYTES {
                write_response(
                    &mut stream,
                    "431 Request Header Fields Too Large",
                    "application/json",
                    r#"{"error":"headers too large"}"#,
                )
                .await?;
                return Ok(());
            }
            header_end = pos;
            break;
        }
        if total.len() > MAX_HEADER_BYTES {
            write_response(
                &mut stream,
                "431 Request Header Fields Too Large",
                "application/json",
                r#"{"error":"headers too large"}"#,
            )
            .await?;
            return Ok(());
        }
    }

    let header_bytes = total.get(..header_end).unwrap_or(&[]);
    let header_text = String::from_utf8_lossy(header_bytes).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut req_parts = request_line.split_whitespace();
    let method = req_parts.next().unwrap_or("");
    let raw_target = req_parts.next().unwrap_or("/");

    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        write_response(
            &mut stream,
            "501 Not Implemented",
            "application/json",
            r#"{"error":"chunked transfer encoding not supported"}"#,
        )
        .await?;
        return Ok(());
    }

    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if content_len > MAX_REQUEST_BYTES {
        write_response(&mut stream, "413 Payload Too Large", "application/json", r#"{"error":"body too large"}"#).await?;
        return Ok(());
    }

    let body_start = header_end.saturating_add(4);
    while total.len().saturating_sub(body_start) < content_len {
        let n = match tokio::time::timeout(READ_TIMEOUT, stream.read(&mut buf)).await {
            Ok(res) => res?,
            Err(_) => {
                let _ = write_response(
                    &mut stream,
                    "408 Request Timeout",
                    "application/json",
                    r#"{"error":"body read timed out"}"#,
                )
                .await;
                return Ok(());
            }
        };
        if n == 0 {
            break;
        }
        let chunk = buf.get(..n).unwrap_or(&[]);
        total.extend_from_slice(chunk);
        if total.len().saturating_sub(body_start) > MAX_REQUEST_BYTES {
            write_response(&mut stream, "413 Payload Too Large", "application/json", r#"{"error":"body too large"}"#).await?;
            return Ok(());
        }
    }
    let body_slice = total.get(body_start..body_start.saturating_add(content_len)).unwrap_or(&[]);
    let body_str = String::from_utf8_lossy(body_slice);

    let (path, query) = split_path_query(raw_target);
    let qparams = parse_query(query);

    // Public tablet UI shell.
    if method == "GET" && (path == "/" || path == "/index.html") {
        write_response(&mut stream, "200 OK", "text/html; charset=utf-8", TABLET_UI_HTML).await?;
        return Ok(());
    }

    // Reject cross-origin requests across all /api/* routes when an Origin header is present.
    if path.starts_with("/api/")
        && let Some(origin) = headers.get("origin")
        && !is_allowed_origin(origin, headers.get("host").map(String::as_str))
    {
        write_response(&mut stream, "403 Forbidden", "application/json", r#"{"error":"cross-origin request blocked"}"#).await?;
        return Ok(());
    }

    // Bearer auth for all /api/* endpoints.
    // Query-string `?token=` is permitted ONLY on GET /api/stream because browser
    // `EventSource` cannot attach custom `Authorization` headers.
    if path.starts_with("/api/")
        && let Some(expected) = token.as_deref()
    {
        let header_ok = headers
            .get("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|got| constant_time_eq(got.as_bytes(), expected.as_bytes()));
        let sse_query_ok = method == "GET"
            && path == "/api/stream"
            && qparams
                .get("token")
                .is_some_and(|got| constant_time_eq(got.as_bytes(), expected.as_bytes()));
        if !(header_ok || sse_query_ok) {
            write_response(&mut stream, "401 Unauthorized", "application/json", r#"{"error":"unauthorized"}"#).await?;
            return Ok(());
        }
    }

    let slot = qparams.get("slot").and_then(|s| s.parse::<u32>().ok());
    if method == "GET" && path == "/api/stream" {
        let Ok(_sse_permit) = sse_limit.try_acquire_owned() else {
            write_response(
                &mut stream,
                "429 Too Many Requests",
                "application/json",
                r#"{"error":"max concurrent SSE streams reached"}"#,
            )
            .await?;
            return Ok(());
        };
        let fold = qparams.get("fold").map(|s| s != "false");
        let redact = qparams.get("redact").map(|s| s != "false");
        stream_sse(&mut stream, &engine, slot, fold, redact).await?;
        return Ok(());
    }

    let (status, payload): (&str, Result<Value, CoreError>) = match (method, path) {
        ("GET", "/api/info") => ("200 OK", Ok(json!(engine.server_info().await))),
        ("GET", "/api/panes") => ("200 OK", engine.list_panes().await.map(|v| json!(v))),
        ("GET", "/api/slots") => ("200 OK", Ok(json!(engine.list_slots().await))),
        ("GET", "/api/trace") => {
            let limit = qparams
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(50)
                .min(500);
            ("200 OK", Ok(json!(engine.trace_tail(limit))))
        }
        ("GET", "/api/state") => (
            "200 OK",
            engine.pane_state(slot, None).await.map(|v| json!(v)),
        ),
        ("GET", "/api/read") => {
            let since_seq = qparams.get("since_seq").and_then(|s| s.parse::<u64>().ok());
            let fold = qparams.get("fold").map(|s| s != "false");
            let redact = qparams.get("redact").map(|s| s != "false");
            (
                "200 OK",
                engine
                    .read_pane(slot, None, since_seq, None, None, fold, redact)
                    .await
                    .map(|v| json!(v)),
            )
        }
        ("GET", "/api/approval/inspect") => (
            "200 OK",
            engine.approval_inspect(slot, None).await.map(|v| json!(v)),
        ),
        ("POST", "/api/open") => {
            let body: Value = serde_json::from_str(&body_str).unwrap_or_else(|_| json!({}));
            let req = OpenSlotRequest {
                slot: body.get("slot").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok()),
                window: body.get("window").and_then(Value::as_bool).unwrap_or(false),
                label: body.get("label").and_then(Value::as_str).map(str::to_owned),
                borrow_pane_id: body.get("borrow").and_then(Value::as_str).map(str::to_owned),
            };
            ("200 OK", engine.open_slot(req).await.map(|v| json!(v)))
        }
        ("POST", "/api/exec") => match serde_json::from_str::<Value>(&body_str) {
            Ok(body) => {
                let command = body
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if command.is_empty() {
                    ("400 Bad Request", Err(CoreError::InvalidArgument("command is required".to_owned())))
                } else {
                    let req = ExecRequest {
                        slot: body.get("slot").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok()),
                        pane_id: None,
                        command,
                        timeout_ms: body.get("timeout_ms").and_then(Value::as_u64),
                        until_pattern: body.get("until_pattern").and_then(Value::as_str).map(str::to_owned),
                        quiescence_ms: body.get("quiescence_ms").and_then(Value::as_u64),
                        fold: body.get("fold").and_then(Value::as_bool),
                        redact: body.get("redact").and_then(Value::as_bool),
                    };
                    ("200 OK", engine.exec(req).await.map(|v| json!(v)))
                }
            }
            Err(e) => ("400 Bad Request", Err(CoreError::Json(e))),
        },
        ("POST", "/api/send") => match serde_json::from_str::<Value>(&body_str) {
            Ok(body) => {
                let keys = body.get("keys").and_then(Value::as_str).unwrap_or("");
                let literal = body.get("literal").and_then(Value::as_bool).unwrap_or(true);
                let enter = body.get("enter").and_then(Value::as_bool).unwrap_or(false);
                let s = body.get("slot").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
                (
                    "200 OK",
                    engine
                        .send_keys(s, None, keys, literal, enter)
                        .await
                        .map(|pid| json!({ "pane_id": pid, "sent": true })),
                )
            }
            Err(e) => ("400 Bad Request", Err(CoreError::Json(e))),
        },
        ("POST", "/api/approval/respond") => match serde_json::from_str::<Value>(&body_str) {
            Ok(body) => {
                let digest = body.get("digest").and_then(Value::as_str).unwrap_or("");
                let s = body.get("slot").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
                let decision = match body.get("decision").and_then(Value::as_str) {
                    Some("approve_once") => Some(ApprovalDecision::ApproveOnce),
                    Some("deny") => Some(ApprovalDecision::Deny),
                    _ => None,
                };
                match decision {
                    Some(d) => (
                        "200 OK",
                        engine
                            .approval_respond(s, None, digest, d)
                            .await
                            .map(|pid| json!({ "pane_id": pid, "applied": true })),
                    ),
                    None => (
                        "400 Bad Request",
                        Err(CoreError::InvalidArgument("decision must be approve_once or deny".to_owned())),
                    ),
                }
            }
            Err(e) => ("400 Bad Request", Err(CoreError::Json(e))),
        },
        _ => ("404 Not Found", Err(CoreError::NotFound(path.to_owned()))),
    };

    match payload {
        Ok(val) => {
            let text = serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_owned());
            write_response(&mut stream, status, "application/json", &text).await?;
        }
        Err(err) => {
            let err_status = if status == "200 OK" {
                match err {
                    CoreError::ApprovalDigestMismatch { .. } => "409 Conflict",
                    CoreError::NotFound(_) => "404 Not Found",
                    CoreError::PolicyRefused(_) => "403 Forbidden",
                    CoreError::InvalidArgument(_) => "400 Bad Request",
                    _ => "500 Internal Server Error",
                }
            } else {
                status
            };
            let text = serde_json::to_string(&json!({ "error": err.to_string() }))
                .unwrap_or_else(|_| r#"{"error":"internal"}"#.to_owned());
            write_response(&mut stream, err_status, "application/json", &text).await?;
        }
    }

    Ok(())
}

async fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'\r\nConnection: close\r\n\r\n",
        body.len()
    );
    match tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body.as_bytes()).await?;
        stream.flush().await
    })
    .await
    {
        Ok(res) => res,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "response write timed out",
        )),
    }
}

async fn stream_sse(
    stream: &mut TcpStream,
    engine: &MuxPilotEngine,
    slot: Option<u32>,
    fold: Option<bool>,
    redact: Option<bool>,
) -> Result<(), CoreError> {
    let head = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream; charset=utf-8\r\n",
        "Cache-Control: no-cache, no-store\r\n",
        "Connection: keep-alive\r\n",
        "X-Accel-Buffering: no\r\n",
        "X-Content-Type-Options: nosniff\r\n\r\n"
    );
    match tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(head.as_bytes()).await?;
        stream.flush().await
    })
    .await
    {
        Ok(res) => res?,
        Err(_) => return Ok(()),
    }

    let mut rx = engine.subscribe_output();
    let mut last_sig: Option<(u64, usize)> = None;
    let mut target_pane = engine
        .pane_state(slot, None)
        .await
        .ok()
        .map(|s| s.pane_id);

    // Emit initial snapshot immediately if the slot is already open.
    if let Ok(rd) = engine.read_pane(slot, None, None, None, None, fold, redact).await {
        last_sig = Some((rd.cursor, rd.text.len()));
        let st = engine.pane_state(slot, None).await.ok();
        let data = json!({ "read": rd, "state": st });
        if write_sse_event(stream, "pane", &data).await.is_err() {
            return Ok(());
        }
    } else if write_sse_event(
        stream,
        "waiting",
        &json!({ "slot": slot.unwrap_or(1), "message": "slot not open yet" }),
    )
    .await
    .is_err()
    {
        return Ok(());
    }

    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(15), rx.recv()).await {
            Ok(Ok(ev_pane_id)) => {
                // Skip unrelated pane chatter when we already know this slot's pane_id.
                if let Some(ref tp) = target_pane
                    && *tp != ev_pane_id
                {
                    continue;
                }
                // Coalesce bursty output chunks slightly so mobile browsers stay snappy.
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                while rx.try_recv().is_ok() {}
                if let Ok(rd) = engine.read_pane(slot, None, None, None, None, fold, redact).await {
                    let sig = (rd.cursor, rd.text.len());
                    if last_sig != Some(sig) {
                        last_sig = Some(sig);
                        let st = engine.pane_state(slot, None).await.ok();
                        if target_pane.is_none() {
                            target_pane = st.as_ref().map(|s| s.pane_id.clone());
                        }
                        let data = json!({ "read": rd, "state": st });
                        if write_sse_event(stream, "pane", &data).await.is_err() {
                            break;
                        }
                    }
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                if let Ok(rd) = engine.read_pane(slot, None, None, None, None, fold, redact).await {
                    last_sig = Some((rd.cursor, rd.text.len()));
                    let st = engine.pane_state(slot, None).await.ok();
                    let data = json!({ "read": rd, "state": st });
                    if write_sse_event(stream, "pane", &data).await.is_err() {
                        break;
                    }
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
            Err(_) => {
                // Heartbeat keeps proxies/tablets from closing idle SSE streams.
                let ping = tokio::time::timeout(WRITE_TIMEOUT, async {
                    stream.write_all(b": keepalive\n\n").await?;
                    stream.flush().await
                })
                .await;
                if !matches!(ping, Ok(Ok(()))) {
                    break;
                }
            }
        }
    }
    Ok(())
}

async fn write_sse_event(
    stream: &mut TcpStream,
    event: &str,
    payload: &Value,
) -> std::io::Result<()> {
    let json_text = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_owned());
    let frame = format!("event: {event}\ndata: {json_text}\n\n");
    match tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(frame.as_bytes()).await?;
        stream.flush().await
    })
    .await
    {
        Ok(res) => res,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "SSE write timed out",
        )),
    }
}

fn find_double_crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

fn split_path_query(target: &str) -> (&str, &str) {
    target.split_once('?').unwrap_or((target, ""))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while let Some(&b) = bytes.get(i) {
        if b == b'+' {
            out.push(b' ');
            i = i.saturating_add(1);
        } else if b == b'%'
            && let (Some(&hi), Some(&lo)) = (bytes.get(i.saturating_add(1)), bytes.get(i.saturating_add(2)))
            && let (Some(h), Some(l)) = (hex_val(hi), hex_val(lo))
        {
            out.push((h << 4) | l);
            i = i.saturating_add(3);
        } else {
            out.push(b);
            i = i.saturating_add(1);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

const TABLET_UI_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>muxpilot · Tablet Companion</title>
<style>
  :root{--bg:#f4f1ea;--ink:#141618;--muted:#5c6166;--line:#d8d2c7;--panel:#fffdf9;--term:#15171a;--term-ink:#e7e4dc;--accent:#c85a17;--ok:#1b6b4a;}
  *{box-sizing:border-box}
  body{margin:0;font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif;background:var(--bg);color:var(--ink);line-height:1.45}
  header{display:flex;flex-wrap:wrap;gap:12px;align-items:center;justify-content:space-between;padding:14px 20px;border-bottom:1px solid var(--line);background:var(--panel)}
  h1{margin:0;font-size:1.05rem;letter-spacing:-0.01em}
  main{max-width:980px;margin:0 auto;padding:18px;display:grid;gap:16px}
  .row{display:flex;flex-wrap:wrap;gap:8px;align-items:center}
  input,button,select{font:inherit;padding:9px 12px;border:1px solid var(--line);background:var(--panel);color:var(--ink)}
  input[type=text]{flex:1;min-width:180px}
  button{cursor:pointer;font-weight:600}
  button.primary{background:var(--ink);color:#fff;border-color:var(--ink)}
  button.danger{color:var(--accent);border-color:var(--accent)}
  pre{margin:0;padding:14px;background:var(--term);color:var(--term-ink);overflow:auto;max-height:52vh;font:13px/1.5 ui-monospace,SFMono-Regular,Menlo,monospace;white-space:pre-wrap;word-break:break-word}
  .meta{font-size:0.85rem;color:var(--muted)}
  .panel{border:1px solid var(--line);background:var(--panel);padding:14px}
  .digest{font-family:ui-monospace,Menlo,monospace;font-size:0.8rem;word-break:break-all;color:var(--ok)}
</style>
</head>
<body>
<header>
  <h1>muxpilot · Tablet Companion</h1>
  <div class="meta" id="status">connecting…</div>
</header>
<main>
  <section class="panel row">
    <label for="slot">Slot</label>
    <select id="slot"><option value="1">1</option><option value="2">2</option><option value="3">3</option></select>
    <input id="token" type="text" placeholder="Optional bearer token" style="max-width:220px">
    <button id="refresh">Refresh</button>
    <button id="interrupt" class="danger">Interrupt (C-c)</button>
  </section>
  <section class="panel">
    <div class="row" style="margin-bottom:10px">
      <input id="cmd" type="text" placeholder="Run bare command in slot… (e.g. cargo test)">
      <button id="run" class="primary">Run</button>
    </div>
    <pre id="out">Waiting for pane output…</pre>
    <div class="meta" id="stats" style="margin-top:8px"></div>
  </section>
  <section class="panel">
    <div class="row" style="justify-content:space-between">
      <strong>Approval Digest Lock</strong>
      <div class="row">
        <button id="inspect">Inspect Prompt</button>
        <button id="approve" class="primary" disabled>Approve Once</button>
        <button id="deny" class="danger" disabled>Deny</button>
      </div>
    </div>
    <div class="digest" id="digest" style="margin-top:8px">No digest inspected yet.</div>
  </section>
</main>
<script>
const $=id=>document.getElementById(id);
let lastDigest=null;
let es=null;
function hdr(){const t=$("token").value.trim();return t?{"Authorization":"Bearer "+t,"Content-Type":"application/json"}:{"Content-Type":"application/json"};}
async function api(path,opt={}){const r=await fetch(path,{...opt,headers:{...hdr(),...(opt.headers||{})}});const j=await r.json();if(!r.ok)throw new Error(j.error||r.statusText);return j;}
function renderRead(rd,st){
  $("out").textContent=rd.text||"(empty)";
  const f=rd.fold_stats;
  const sem=st&&st.semantic?` · state=${st.semantic.kind}`:"";
  $("stats").textContent=`cursor=${rd.cursor}${sem} · redacted=${rd.redacted_count}`+(f?` · fold=${f.reduction_ratio.toFixed(2)}x (${f.approx_raw_tokens}→${f.approx_folded_tokens} tok)`:"");
}
async function refresh(){
  try{
    const slot=$("slot").value;
    const info=await api("/api/info");
    $("status").textContent=`tmux ${info.tmux_version} · session ${info.session} · ${info.open_slots} open slot(s)`;
    const rd=await api(`/api/read?slot=${slot}&fold=true&redact=true`);
    renderRead(rd,null);
  }catch(e){$("status").textContent=e.message;}
}
function connectStream(){
  if(es){es.close();es=null;}
  const slot=$("slot").value;
  const tok=$("token").value.trim();
  const q=new URLSearchParams({slot,fold:"true",redact:"true"});
  if(tok)q.set("token",tok);
  es=new EventSource(`/api/stream?${q.toString()}`);
  es.addEventListener("pane",ev=>{
    try{const d=JSON.parse(ev.data);renderRead(d.read,d.state);$("status").textContent=`live SSE · slot ${slot}`+(d.state&&d.state.semantic?` · ${d.state.semantic.kind}`:"");}catch{}
  });
  es.addEventListener("waiting",ev=>{
    try{const d=JSON.parse(ev.data);$("status").textContent=`live SSE · waiting for slot ${d.slot}`;}catch{}
  });
  es.onerror=()=>{$("status").textContent="SSE reconnecting…";};
}
$("slot").onchange=()=>{refresh();connectStream();};
$("token").onchange=()=>{refresh();connectStream();};
$("refresh").onclick=()=>{refresh();connectStream();};
$("run").onclick=async()=>{const c=$("cmd").value.trim();if(!c)return;try{const r=await api("/api/exec",{method:"POST",body:JSON.stringify({slot:+$("slot").value,command:c})});renderRead(r.read,null);$("stats").textContent=`completed_by=${r.completed_by} · exit=${r.exit_code} · ${r.duration_ms}ms`;$("cmd").value="";connectStream();}catch(e){$("stats").textContent=e.message;}};
$("interrupt").onclick=async()=>{try{await api("/api/send",{method:"POST",body:JSON.stringify({slot:+$("slot").value,keys:"C-c",literal:false})});refresh();}catch(e){$("stats").textContent=e.message;}};
$("inspect").onclick=async()=>{try{const r=await api(`/api/approval/inspect?slot=${$("slot").value}`);lastDigest=r.digest;$("digest").textContent=`SHA-256: ${r.digest} (${r.semantic.kind})`;$("approve").disabled=false;$("deny").disabled=false;}catch(e){$("digest").textContent=e.message;}};
async function respond(decision){if(!lastDigest)return;try{await api("/api/approval/respond",{method:"POST",body:JSON.stringify({slot:+$("slot").value,digest:lastDigest,decision})});$("digest").textContent=`Sent ${decision} (digest matched).`;lastDigest=null;$("approve").disabled=true;$("deny").disabled=true;refresh();}catch(e){$("digest").textContent="Rejected: "+e.message;}}
$("approve").onclick=()=>respond("approve_once");
$("deny").onclick=()=>respond("deny");
refresh();
connectStream();
</script>
</body>
</html>
"#;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_query_and_compares_tokens_safely() {
        let q = parse_query("slot=2&fold=true&empty");
        assert_eq!(q.get("slot").map(String::as_str), Some("2"));
        assert_eq!(q.get("fold").map(String::as_str), Some("true"));
        assert!(constant_time_eq(b"secret123", b"secret123"));
        assert!(!constant_time_eq(b"secret123", b"secret124"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }

    #[test]
    fn origin_check_blocks_lookalike_hosts_and_null() {
        assert!(is_allowed_origin("http://127.0.0.1:7878", Some("127.0.0.1:7878")));
        assert!(is_allowed_origin("http://localhost:7878", Some("localhost:7878")));
        assert!(is_allowed_origin("http://[::1]:7878", Some("[::1]:7878")));
        assert!(is_allowed_origin("https://100.64.0.10:7878", Some("100.64.0.10:7878")));

        assert!(!is_allowed_origin("null", Some("127.0.0.1:7878")));
        assert!(!is_allowed_origin("http://localhost.attacker.example", Some("127.0.0.1:7878")));
        assert!(!is_allowed_origin("http://127.0.0.1.nip.io:7878", Some("127.0.0.1:7878")));
        assert!(!is_allowed_origin("http://evil.example", Some("100.64.0.10:7878")));
        assert!(!is_allowed_origin("file:///tmp/index.html", Some("127.0.0.1:7878")));
    }
}
