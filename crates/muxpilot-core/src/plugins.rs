//! Out-of-process plugin supervisor over Unix-domain NDJSON.
//!
//! Python (or any language) plugins run in isolated OS processes managed by a
//! watchdog task. A crashing or hanging plugin is restarted cleanly without
//! ever affecting the Rust `tmux -C` control loop.

use crate::error::CoreError;
use crate::trace::FlightRecorder;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot};
use tracing::{info, warn};

/// Maximum allowed NDJSON frame size (1 MiB) for both inbound and outbound plugin messages.
pub const MAX_PLUGIN_FRAME_BYTES: usize = 1024 * 1024;
/// Maximum serialized byte size of a plugin-emitted event stored in the flight recorder.
const MAX_PLUGIN_EVENT_BYTES: usize = 16 * 1024;
/// Maximum concurrent Unix-socket connections accepted by the plugin host.
const MAX_PLUGIN_CONNECTIONS: usize = 32;
/// Maximum concurrent in-flight RPC requests per connected plugin.
const MAX_PENDING_RPCS: usize = 64;
/// Maximum time a newly connected socket has to send a valid `hello` frame.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Per-plugin outbound queue capacity before backpressure drops events or rejects RPCs.
const PLUGIN_QUEUE_CAPACITY: usize = 128;

/// Specification for launching an out-of-process plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginSpec {
    /// Human-readable plugin name (e.g. `"smart_reducer"`).
    pub name: String,
    /// Executable path or command (e.g. `"python3"`).
    pub command: String,
    /// Arguments passed to the executable (e.g. `["plugins/examples/smart_reducer.py"]`).
    pub args: Vec<String>,
    /// Maximum automatic restarts before marking the plugin stopped.
    #[serde(default = "default_max_restarts")]
    pub max_restarts: u32,
}

const fn default_max_restarts() -> u32 {
    3
}

/// Snapshot of a supervised plugin's live status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginStatus {
    /// Plugin name.
    pub name: String,
    /// True if currently connected over the Unix socket.
    pub connected: bool,
    /// Number of times the supervisor restarted this plugin.
    pub restarts: u32,
    /// Number of fire-and-forget events dropped due to outbound backpressure.
    #[serde(default)]
    pub dropped_events: u64,
    /// Last error or exit summary, if any.
    pub last_error: Option<String>,
}

struct LivePlugin {
    conn_id: u64,
    tx: mpsc::Sender<String>,
    pending: HashMap<u64, oneshot::Sender<Result<serde_json::Value, CoreError>>>,
}

struct SupervisedEntry {
    spec: PluginSpec,
    restarts: u32,
    dropped_events: u64,
    last_error: Option<String>,
    live: Option<LivePlugin>,
}

/// Supervisor hosting out-of-process plugins via a Unix-domain NDJSON socket.
#[derive(Clone)]
pub struct PluginHost {
    socket_path: PathBuf,
    auth_token: Arc<String>,
    entries: Arc<Mutex<HashMap<String, SupervisedEntry>>>,
    next_id: Arc<Mutex<u64>>,
    trace: FlightRecorder,
    shutdown: Arc<Mutex<Vec<mpsc::Sender<()>>>>,
}

impl std::fmt::Debug for PluginHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginHost")
            .field("socket_path", &self.socket_path)
            .finish_non_exhaustive()
    }
}

impl PluginHost {
    /// Start listening on a Unix domain socket (`0600`) for authenticated plugin connections.
    pub async fn start(socket_path: PathBuf, trace: FlightRecorder) -> Result<Self, CoreError> {
        if socket_path.exists() {
            let _ = std::fs::remove_file(&socket_path);
        }
        if let Some(parent) = socket_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let listener = UnixListener::bind(&socket_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o600);
            std::fs::set_permissions(&socket_path, perms)?;
        }

        let auth_token = Arc::new(generate_plugin_token());
        let entries = Arc::new(Mutex::new(HashMap::new()));
        let entries_accept = Arc::clone(&entries);
        let trace_accept = trace.clone();
        let token_accept = Arc::clone(&auth_token);
        let next_conn_id = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let conn_limit = Arc::new(Semaphore::new(MAX_PLUGIN_CONNECTIONS));

        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
                            warn!("plugin socket max concurrent connections reached; dropping");
                            drop(stream);
                            continue;
                        };
                        let ent = Arc::clone(&entries_accept);
                        let tr = trace_accept.clone();
                        let tok = Arc::clone(&token_accept);
                        let conn_id =
                            next_conn_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(e) =
                                handle_plugin_conn(stream, conn_id, ent, tok, tr.clone()).await
                            {
                                tr.record(
                                    "plugin_conn_error",
                                    None,
                                    serde_json::json!({ "error": e.to_string() }),
                                );
                            }
                        });
                    }
                    Err(e) => {
                        warn!(error = %e, "plugin socket accept failed");
                        break;
                    }
                }
            }
        });

        Ok(Self {
            socket_path,
            auth_token,
            entries,
            next_id: Arc::new(Mutex::new(1)),
            trace,
            shutdown: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// Unix socket path advertised to plugins via `MUXPILOT_PLUGIN_SOCKET`.
    #[must_use]
    pub fn socket_path(&self) -> &PathBuf {
        &self.socket_path
    }

    /// Register and spawn a plugin with automatic crash restart watchdog.
    pub async fn spawn_plugin(&self, spec: PluginSpec) -> Result<(), CoreError> {
        let name = spec.name.clone();
        if !is_safe_plugin_ident(&name) {
            return Err(CoreError::InvalidArgument(
                "plugin name must be 1..=64 ASCII chars from [A-Za-z0-9_.-]".to_owned(),
            ));
        }
        {
            let mut g = self.entries.lock().await;
            g.insert(
                name.clone(),
                SupervisedEntry {
                    spec: spec.clone(),
                    restarts: 0,
                    dropped_events: 0,
                    last_error: None,
                    live: None,
                },
            );
        }

        let (stop_tx, mut stop_rx) = mpsc::channel::<()>(1);
        {
            let mut s = self.shutdown.lock().await;
            s.push(stop_tx);
        }

        let socket_path = self.socket_path.clone();
        let auth_token = Arc::clone(&self.auth_token);
        let entries = Arc::clone(&self.entries);
        let trace = self.trace.clone();

        tokio::spawn(async move {
            let mut attempt = 0u32;
            loop {
                let mut cmd = Command::new(&spec.command);
                // Redirect stdio to null so a chatty plugin cannot deadlock on a full 64 KiB pipe.
                cmd.args(&spec.args)
                    .env("MUXPILOT_PLUGIN_SOCKET", &socket_path)
                    .env("MUXPILOT_PLUGIN_NAME", &spec.name)
                    .env("MUXPILOT_PLUGIN_TOKEN", auth_token.as_str())
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true);

                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        let mut g = entries.lock().await;
                        if let Some(ent) = g.get_mut(&name) {
                            ent.last_error = Some(format!("spawn failed: {e}"));
                        }
                        break;
                    }
                };

                trace.record(
                    "plugin_spawned",
                    None,
                    serde_json::json!({ "name": name, "attempt": attempt }),
                );

                let exit_status = tokio::select! {
                    st = child.wait() => Some(st),
                    _ = stop_rx.recv() => {
                        let _ = child.kill().await;
                        None
                    }
                };

                let Some(st_res) = exit_status else {
                    break;
                };

                let err_msg = match st_res {
                    Ok(st) => format!("exited with {st}"),
                    Err(e) => format!("wait error: {e}"),
                };

                {
                    let mut g = entries.lock().await;
                    if let Some(ent) = g.get_mut(&name) {
                        ent.live = None;
                        ent.last_error = Some(err_msg.clone());
                    }
                }
                trace.record(
                    "plugin_exited",
                    None,
                    serde_json::json!({ "name": name, "detail": err_msg }),
                );

                if attempt >= spec.max_restarts {
                    warn!(plugin = %name, max = spec.max_restarts, "plugin reached max restarts");
                    break;
                }
                attempt = attempt.saturating_add(1);
                {
                    let mut g = entries.lock().await;
                    if let Some(ent) = g.get_mut(&name) {
                        ent.restarts = attempt;
                    }
                }
                let backoff_ms = 150u64.saturating_mul(u64::from(attempt));
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            }
        });

        Ok(())
    }

    /// Invoke an RPC method on a connected plugin with framing, backpressure, and timeout limits.
    pub async fn call(
        &self,
        plugin_name: &str,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, CoreError> {
        let id = {
            let mut n = self.next_id.lock().await;
            let cur = *n;
            *n = n.saturating_add(1);
            cur
        };

        let payload = serde_json::json!({
            "id": id,
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&payload)?;
        if line.len() > MAX_PLUGIN_FRAME_BYTES {
            return Err(CoreError::InvalidArgument(format!(
                "plugin RPC payload exceeds {MAX_PLUGIN_FRAME_BYTES} byte frame limit"
            )));
        }

        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut g = self.entries.lock().await;
            let entry = g
                .get_mut(plugin_name)
                .ok_or_else(|| CoreError::Plugin(format!("unknown plugin: {plugin_name}")))?;
            let live = entry
                .live
                .as_mut()
                .ok_or_else(|| CoreError::Plugin(format!("plugin not connected: {plugin_name}")))?;
            if live.pending.len() >= MAX_PENDING_RPCS {
                return Err(CoreError::Plugin(format!(
                    "plugin backpressure: {plugin_name} reached {MAX_PENDING_RPCS} pending RPCs"
                )));
            }
            // Use try_send so a stalled plugin writer fails fast instead of pinning callers.
            match live.tx.try_send(line) {
                Ok(()) => {
                    live.pending.insert(id, resp_tx);
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    return Err(CoreError::Plugin(format!(
                        "plugin backpressure: outbound queue full for {plugin_name}"
                    )));
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    return Err(CoreError::Plugin(format!(
                        "plugin channel closed: {plugin_name}"
                    )));
                }
            }
        }

        match tokio::time::timeout(timeout, resp_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(CoreError::Plugin(format!(
                "plugin dropped response for {method}: {plugin_name}"
            ))),
            Err(_) => {
                let mut g = self.entries.lock().await;
                if let Some(ent) = g.get_mut(plugin_name)
                    && let Some(live) = ent.live.as_mut()
                {
                    live.pending.remove(&id);
                }
                Err(CoreError::Timeout {
                    timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                    detail: format!("plugin RPC {plugin_name}.{method}"),
                })
            }
        }
    }

    /// Broadcast a fire-and-forget event to all connected plugins without blocking the core loop.
    pub async fn broadcast_event(&self, event: &str, data: serde_json::Value) {
        let Ok(line) = serde_json::to_string(&serde_json::json!({
            "event": event,
            "data": data,
        })) else {
            return;
        };
        if line.len() > MAX_PLUGIN_FRAME_BYTES {
            return;
        }

        let mut g = self.entries.lock().await;
        for entry in g.values_mut() {
            if let Some(live) = entry.live.as_ref()
                && live.tx.try_send(line.clone()).is_err()
            {
                entry.dropped_events = entry.dropped_events.saturating_add(1);
            }
        }
    }

    /// List status of all registered plugins.
    pub async fn status(&self) -> Vec<PluginStatus> {
        let g = self.entries.lock().await;
        g.values()
            .map(|e| PluginStatus {
                name: e.spec.name.clone(),
                connected: e.live.is_some(),
                restarts: e.restarts,
                dropped_events: e.dropped_events,
                last_error: e.last_error.clone(),
            })
            .collect()
    }

    /// Stop all supervised plugins and remove the Unix socket.
    pub async fn shutdown(&self) {
        let stops = {
            let mut s = self.shutdown.lock().await;
            std::mem::take(&mut *s)
        };
        for tx in stops {
            let _ = tx.send(()).await;
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

fn is_safe_plugin_ident(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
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

fn generate_plugin_token() -> String {
    let mut bytes = [0u8; 32];
    #[cfg(unix)]
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .is_ok();
    #[cfg(not(unix))]
    let filled = false;

    if !filled {
        use std::hash::{BuildHasher, Hasher};
        let state = std::collections::hash_map::RandomState::new();
        for (i, chunk) in bytes.chunks_mut(8).enumerate() {
            let mut h = state.build_hasher();
            h.write_u32(std::process::id());
            h.write_usize(i);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            h.write_u128(now);
            let out = h.finish().to_le_bytes();
            chunk.copy_from_slice(&out);
        }
    }

    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Read a single LF-terminated line bounded strictly to `max_bytes`.
///
/// Returns `Ok(None)` on EOF, `Err(CoreError::Plugin(_))` if the frame exceeds `max_bytes`.
async fn read_bounded_line<R>(reader: &mut R, max_bytes: usize) -> Result<Option<String>, CoreError>
where
    R: AsyncBufReadExt + Unpin,
{
    let mut out = Vec::new();
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            if out.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos.saturating_add(1);
            if out.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                return Err(CoreError::Plugin(format!(
                    "plugin NDJSON frame exceeded {max_bytes} byte limit"
                )));
            }
            if let Some(slice) = buf.get(..pos) {
                out.extend_from_slice(slice);
            }
            reader.consume(take);
            break;
        }
        let len = buf.len();
        if out.len().saturating_add(len) > max_bytes {
            reader.consume(len);
            return Err(CoreError::Plugin(format!(
                "plugin NDJSON frame exceeded {max_bytes} byte limit"
            )));
        }
        out.extend_from_slice(buf);
        reader.consume(len);
    }
    let text = String::from_utf8(out)
        .map_err(|_| CoreError::Plugin("plugin NDJSON frame contained invalid UTF-8".to_owned()))?;
    Ok(Some(text))
}

async fn handle_plugin_conn(
    stream: UnixStream,
    conn_id: u64,
    entries: Arc<Mutex<HashMap<String, SupervisedEntry>>>,
    expected_token: Arc<String>,
    trace: FlightRecorder,
) -> Result<(), CoreError> {
    let (rd, mut wr) = stream.into_split();
    let mut reader = BufReader::new(rd);

    // First line must arrive within HELLO_TIMEOUT and present a valid registered name + token.
    let hello_line = match tokio::time::timeout(
        HELLO_TIMEOUT,
        read_bounded_line(&mut reader, MAX_PLUGIN_FRAME_BYTES),
    )
    .await
    {
        Ok(Ok(Some(l))) => l,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            return Err(CoreError::Plugin(
                "plugin hello handshake timed out".to_owned(),
            ));
        }
    };

    let hello: serde_json::Value = serde_json::from_str(hello_line.trim())?;
    let plugin_name = hello
        .get("hello")
        .and_then(|v| v.as_str())
        .ok_or_else(|| CoreError::Plugin("missing hello plugin name".to_owned()))?
        .to_owned();
    let got_token = hello
        .get("token")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !constant_time_eq(got_token.as_bytes(), expected_token.as_bytes()) {
        return Err(CoreError::Plugin(format!(
            "unauthorized plugin hello for {plugin_name}"
        )));
    }

    let (tx, mut rx) = mpsc::channel::<String>(PLUGIN_QUEUE_CAPACITY);
    {
        let mut g = entries.lock().await;
        let entry = g.get_mut(&plugin_name).ok_or_else(|| {
            CoreError::Plugin(format!("unregistered plugin rejected: {plugin_name}"))
        })?;
        if entry.live.is_some() {
            return Err(CoreError::Plugin(format!(
                "plugin already connected: {plugin_name}"
            )));
        }
        entry.live = Some(LivePlugin {
            conn_id,
            tx,
            pending: HashMap::new(),
        });
    }

    info!(plugin = %plugin_name, "plugin connected");
    trace.record(
        "plugin_connected",
        None,
        serde_json::json!({ "name": plugin_name }),
    );

    let writer_handle = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if wr.write_all(msg.as_bytes()).await.is_err() {
                break;
            }
            if wr.write_all(b"\n").await.is_err() {
                break;
            }
            if wr.flush().await.is_err() {
                break;
            }
        }
    });

    loop {
        match read_bounded_line(&mut reader, MAX_PLUGIN_FRAME_BYTES).await {
            Ok(None) => break,
            Err(e) => {
                trace.record(
                    "plugin_frame_rejected",
                    None,
                    serde_json::json!({ "plugin": plugin_name, "error": e.to_string() }),
                );
                break;
            }
            Ok(Some(line)) => {
                let Ok(val) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                    continue;
                };
                if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                    let tx_opt = {
                        let mut g = entries.lock().await;
                        g.get_mut(&plugin_name)
                            .and_then(|e| e.live.as_mut())
                            .filter(|l| l.conn_id == conn_id)
                            .and_then(|l| l.pending.remove(&id))
                    };
                    if let Some(resp_tx) = tx_opt {
                        if let Some(err) = val.get("error") {
                            let _ = resp_tx.send(Err(CoreError::Plugin(err.to_string())));
                        } else {
                            let result =
                                val.get("result").cloned().unwrap_or(serde_json::Value::Null);
                            let _ = resp_tx.send(Ok(result));
                        }
                    }
                } else if let Some(ev) = val.get("event").and_then(|v| v.as_str()) {
                    let data = val.get("data").cloned().unwrap_or(serde_json::Value::Null);
                    let data_bytes = serde_json::to_vec(&data).map_or(usize::MAX, |v| v.len());
                    if data_bytes > MAX_PLUGIN_EVENT_BYTES {
                        trace.record(
                            "plugin_event_dropped",
                            None,
                            serde_json::json!({
                                "plugin": plugin_name,
                                "event": ev,
                                "reason": "event payload exceeded limit",
                            }),
                        );
                        continue;
                    }
                    trace.record(
                        "plugin_event",
                        None,
                        serde_json::json!({
                            "plugin": plugin_name,
                            "event": ev,
                            "data": data,
                        }),
                    );
                }
            }
        }
    }

    writer_handle.abort();
    {
        let mut g = entries.lock().await;
        if let Some(ent) = g.get_mut(&plugin_name)
            && ent.live.as_ref().is_some_and(|l| l.conn_id == conn_id)
        {
            ent.live = None;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[tokio::test]
    async fn read_bounded_line_enforces_frame_limit() {
        let mut ok_reader = BufReader::new(Cursor::new(b"hello\nworld\n".to_vec()));
        assert_eq!(read_bounded_line(&mut ok_reader, 16).await.unwrap().as_deref(), Some("hello"));
        assert_eq!(read_bounded_line(&mut ok_reader, 16).await.unwrap().as_deref(), Some("world"));
        assert_eq!(read_bounded_line(&mut ok_reader, 16).await.unwrap(), None);

        let oversized = vec![b'x'; 64];
        let mut bad_reader = BufReader::new(Cursor::new(oversized));
        assert!(read_bounded_line(&mut bad_reader, 32).await.is_err());
    }

    #[tokio::test]
    async fn plugin_socket_sets_0600_and_rejects_unauthenticated_hello() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("plugins.sock");
        let trace = FlightRecorder::new(32);
        let host = PluginHost::start(sock.clone(), trace).await.unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "plugin socket must be 0600, got {mode:o}");
        }

        // Unauthenticated client attempting to impersonate a plugin must be dropped.
        let mut stream = UnixStream::connect(&sock).await.unwrap();
        stream
            .write_all(br#"{"hello":"fake_plugin","token":"wrong"}"#)
            .await
            .unwrap();
        stream.write_all(b"\n").await.unwrap();
        stream.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(host.status().await.is_empty());

        host.shutdown().await;
    }
}
