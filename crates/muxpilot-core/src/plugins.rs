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
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::{info, warn};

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
    /// Last error or exit summary, if any.
    pub last_error: Option<String>,
}

struct LivePlugin {
    tx: mpsc::Sender<String>,
    pending: HashMap<u64, oneshot::Sender<Result<serde_json::Value, CoreError>>>,
}

struct SupervisedEntry {
    spec: PluginSpec,
    restarts: u32,
    last_error: Option<String>,
    live: Option<LivePlugin>,
}

/// Supervisor hosting out-of-process plugins via a Unix-domain NDJSON socket.
#[derive(Clone)]
pub struct PluginHost {
    socket_path: PathBuf,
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
    /// Start listening on a Unix domain socket for plugin connections.
    pub async fn start(socket_path: PathBuf, trace: FlightRecorder) -> Result<Self, CoreError> {
        if socket_path.exists() {
            let _ = std::fs::remove_file(&socket_path);
        }
        if let Some(parent) = socket_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let listener = UnixListener::bind(&socket_path)?;
        let entries = Arc::new(Mutex::new(HashMap::new()));
        let entries_accept = Arc::clone(&entries);
        let trace_accept = trace.clone();

        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let ent = Arc::clone(&entries_accept);
                        let tr = trace_accept.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_plugin_conn(stream, ent, tr.clone()).await {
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
        {
            let mut g = self.entries.lock().await;
            g.insert(
                name.clone(),
                SupervisedEntry {
                    spec: spec.clone(),
                    restarts: 0,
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
        let entries = Arc::clone(&self.entries);
        let trace = self.trace.clone();

        tokio::spawn(async move {
            let mut attempt = 0u32;
            loop {
                let mut cmd = Command::new(&spec.command);
                cmd.args(&spec.args)
                    .env("MUXPILOT_PLUGIN_SOCKET", &socket_path)
                    .env("MUXPILOT_PLUGIN_NAME", &spec.name)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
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

    /// Invoke an RPC method on a connected plugin with an isolation timeout.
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

        let (resp_tx, resp_rx) = oneshot::channel();
        let send_tx = {
            let mut g = self.entries.lock().await;
            let entry = g
                .get_mut(plugin_name)
                .ok_or_else(|| CoreError::Plugin(format!("unknown plugin: {plugin_name}")))?;
            let live = entry
                .live
                .as_mut()
                .ok_or_else(|| CoreError::Plugin(format!("plugin not connected: {plugin_name}")))?;
            live.pending.insert(id, resp_tx);
            live.tx.clone()
        };

        let payload = serde_json::json!({
            "id": id,
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&payload)?;
        send_tx
            .send(line)
            .await
            .map_err(|_| CoreError::Plugin(format!("plugin channel closed: {plugin_name}")))?;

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

    /// Broadcast a fire-and-forget event to all connected plugins.
    pub async fn broadcast_event(&self, event: &str, data: serde_json::Value) {
        let Ok(line) = serde_json::to_string(&serde_json::json!({
            "event": event,
            "data": data,
        })) else {
            return;
        };

        let txs: Vec<mpsc::Sender<String>> = {
            let g = self.entries.lock().await;
            g.values()
                .filter_map(|e| e.live.as_ref().map(|l| l.tx.clone()))
                .collect()
        };

        for tx in txs {
            let _ = tx.try_send(line.clone());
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

async fn handle_plugin_conn(
    stream: UnixStream,
    entries: Arc<Mutex<HashMap<String, SupervisedEntry>>>,
    trace: FlightRecorder,
) -> Result<(), CoreError> {
    let (rd, mut wr) = stream.into_split();
    let mut reader = BufReader::new(rd);
    let mut line = String::new();

    // First line must be hello: {"hello":"<plugin_name>"}
    if reader.read_line(&mut line).await? == 0 {
        return Ok(());
    }
    let hello: serde_json::Value = serde_json::from_str(line.trim())?;
    let plugin_name = hello
        .get("hello")
        .and_then(|v| v.as_str())
        .ok_or_else(|| CoreError::Plugin("missing hello plugin name".to_owned()))?
        .to_owned();

    let (tx, mut rx) = mpsc::channel::<String>(128);
    {
        let mut g = entries.lock().await;
        let entry = g.entry(plugin_name.clone()).or_insert_with(|| SupervisedEntry {
            spec: PluginSpec {
                name: plugin_name.clone(),
                command: "external".to_owned(),
                args: Vec::new(),
                max_restarts: 0,
            },
            restarts: 0,
            last_error: None,
            live: None,
        });
        entry.live = Some(LivePlugin {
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
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let Ok(val) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                    continue;
                };
                if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                    let tx_opt = {
                        let mut g = entries.lock().await;
                        g.get_mut(&plugin_name)
                            .and_then(|e| e.live.as_mut())
                            .and_then(|l| l.pending.remove(&id))
                    };
                    if let Some(resp_tx) = tx_opt {
                        if let Some(err) = val.get("error") {
                            let _ = resp_tx.send(Err(CoreError::Plugin(err.to_string())));
                        } else {
                            let result = val.get("result").cloned().unwrap_or(serde_json::Value::Null);
                            let _ = resp_tx.send(Ok(result));
                        }
                    }
                } else if let Some(ev) = val.get("event").and_then(|v| v.as_str()) {
                    trace.record(
                        "plugin_event",
                        None,
                        serde_json::json!({
                            "plugin": plugin_name,
                            "event": ev,
                            "data": val.get("data").cloned().unwrap_or(serde_json::Value::Null),
                        }),
                    );
                }
            }
        }
    }

    writer_handle.abort();
    {
        let mut g = entries.lock().await;
        if let Some(ent) = g.get_mut(&plugin_name) {
            ent.live = None;
        }
    }
    Ok(())
}
