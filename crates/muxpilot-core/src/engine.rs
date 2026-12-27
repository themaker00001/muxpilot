//! Core `muxpilot` engine uniting `tmux -C`, per-pane VT buffers, kernel PTY
//! readiness probing, slot ownership, 5-layer completion, approval-digest locks,
//! flight recording, and plugin broadcasting.

use crate::control::{ControlConfig, ControlModeClient, TmuxSocket, panic_message};
use crate::error::CoreError;
use crate::hooks::osc133_setup_for_shell;
use crate::platform::{NativePlatformProbe, PlatformProbe, TtyProbe};
use crate::plugins::{PluginHost, PluginSpec, PluginStatus};
use crate::trace::{FlightRecorder, TraceEvent};
use muxpilot_proto::Notification;
use muxpilot_proto::command::{
    build_capture_pane, build_new_window, build_send_key_names, build_send_literal_bytes,
    format_command,
};
use muxpilot_vt::{
    Osc133Event, PaneBuffer, PaneSemanticState, ReadOptions, ReadResult, StateSignals,
    classify_pane, sha256_digest,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, broadcast};

/// Configuration for starting [`MuxPilotEngine`].
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Target `tmux` socket.
    pub socket: TmuxSocket,
    /// Session name attached in control mode.
    pub session: String,
    /// Read-only monitoring mode (`-f read-only`).
    pub read_only: bool,
    /// Allow direct native tmux IDs (`%pane`, `@window`, `$session`).
    pub allow_native_ids: bool,
    /// Default secret redaction on reads.
    pub redact_default: bool,
    /// Default token-budgeted folding on reads.
    pub fold_default: bool,
    /// Max lines retained per pane ring buffer.
    pub max_pane_lines: usize,
    /// Unique ownership tag written to `@muxpilot_owner`.
    pub owner_id: String,
    /// Optional Unix socket path for out-of-process plugins.
    pub plugin_socket: Option<PathBuf>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            socket: TmuxSocket::default(),
            session: "muxpilot".to_owned(),
            read_only: false,
            allow_native_ids: false,
            redact_default: true,
            fold_default: true,
            max_pane_lines: PaneBuffer::DEFAULT_MAX_LINES,
            owner_id: "muxpilot-default".to_owned(),
            plugin_socket: None,
        }
    }
}

/// Kind of managed slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotKind {
    /// Visible pane split beside the session's active pane.
    Split,
    /// Dedicated window inside the attached session.
    Window,
    /// User-owned pane lent temporarily — never killed or sent `C-c`.
    Borrowed,
}

/// Metadata stored for each open slot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlotInfo {
    /// Stable slot number (`1`, `2`, ...).
    pub slot: u32,
    /// tmux pane ID (`%0`, `%1`, ...).
    pub pane_id: String,
    /// Kind of slot (`split`, `window`, `borrowed`).
    pub kind: SlotKind,
    /// Optional user-facing label.
    pub label: Option<String>,
    /// True if this slot was created by the current call.
    pub created: bool,
}

/// Live pane metadata queried from tmux.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneInfo {
    /// tmux pane ID (`%0`, ...).
    pub pane_id: String,
    /// Pane PID.
    pub pane_pid: u32,
    /// TTY device path (e.g. `/dev/pts/3`).
    pub pane_tty: String,
    /// Current foreground command reported by tmux.
    pub foreground_cmd: String,
    /// Current working directory.
    pub cwd: String,
    /// True if pane process exited.
    pub is_dead: bool,
    /// Owner option tag (`@muxpilot_owner`), if any.
    pub owner: Option<String>,
    /// Assigned slot number if owned/borrowed by this engine.
    pub slot: Option<u32>,
}

/// Request options for opening a slot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenSlotRequest {
    /// Slot number (`None` defaults to `1`).
    pub slot: Option<u32>,
    /// Open in a dedicated tmux window instead of splitting.
    #[serde(default)]
    pub window: bool,
    /// Optional label (shown in pane title / window name).
    pub label: Option<String>,
    /// Borrow an existing idle user pane by its tmux ID (e.g. `"%3"`).
    pub borrow_pane_id: Option<String>,
}

/// Request for executing a command in a pane with 5-layer completion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecRequest {
    /// Slot number (`None` defaults to `1`).
    pub slot: Option<u32>,
    /// Optional native pane ID (`%N`) when `allow_native_ids` is enabled.
    pub pane_id: Option<String>,
    /// Bare command string to type into the shell.
    pub command: String,
    /// Maximum wait time in milliseconds (default `60_000`).
    pub timeout_ms: Option<u64>,
    /// Optional early-completion pattern (regex or literal).
    pub until_pattern: Option<String>,
    /// Idle quiescence fallback in milliseconds (when OSC 133 isn't observed).
    pub quiescence_ms: Option<u64>,
    /// Apply token folding (defaults to engine config).
    pub fold: Option<bool>,
    /// Apply secret redaction (defaults to engine config).
    pub redact: Option<bool>,
}

/// Result returned from `exec`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecResult {
    /// Slot number if addressed by slot.
    pub slot: Option<u32>,
    /// tmux pane ID (`%N`).
    pub pane_id: String,
    /// True if a new pane was opened for this call.
    pub created: bool,
    /// Which completion layer terminated the wait (`osc133`, `process_exit`, `pattern`, `quiescence`, `timeout`).
    pub completed_by: String,
    /// Exact exit code when captured by OSC 133 or `pane_dead_status`.
    pub exit_code: Option<i32>,
    /// True if execution exceeded `timeout_ms`.
    pub timed_out: bool,
    /// True if post-Enter verification confirmed the command started (OSC 133 C/D, cursor advance, or output).
    pub accepted: bool,
    /// Elapsed wall time in milliseconds.
    pub duration_ms: u64,
    /// Read result (folded/redacted according to request).
    pub read: ReadResult,
}

/// Combined state report for a pane.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneStateReport {
    /// tmux pane ID.
    pub pane_id: String,
    /// Assigned slot if any.
    pub slot: Option<u32>,
    /// Classified semantic state.
    pub semantic: PaneSemanticState,
    /// Raw kernel/TTY probe snapshot.
    pub tty: TtyProbe,
    /// Alternate-screen flag from VT parser.
    pub alternate_screen: bool,
    /// Last OSC 133 exit code if known.
    pub last_exit_code: Option<i32>,
    /// Current working directory.
    pub cwd: String,
    /// Latest delta cursor.
    pub cursor: u64,
}

/// Response from `approval_inspect`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalInspectResult {
    /// Pane ID inspected.
    pub pane_id: String,
    /// Current semantic state.
    pub semantic: PaneSemanticState,
    /// SHA-256 hex digest of the visible snapshot (required by `approval_respond`).
    pub digest: String,
    /// Redacted visible screen snapshot.
    pub screen: String,
}

/// Decision for `approval_respond`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    /// Send a single approval keystroke (`y` + Enter).
    ApproveOnce,
    /// Send a single denial keystroke (`n` + Enter).
    Deny,
}

/// Engine runtime summary reported by `server_info`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerInfo {
    /// Engine version.
    pub version: String,
    /// Connected tmux version.
    pub tmux_version: String,
    /// Attached session name.
    pub session: String,
    /// Read-only attach mode flag.
    pub read_only: bool,
    /// Native IDs opt-in flag.
    pub allow_native_ids: bool,
    /// Detected tmux capabilities.
    pub capabilities: muxpilot_proto::Capabilities,
    /// Number of open slots.
    pub open_slots: usize,
    /// Active plugin status list.
    pub plugins: Vec<PluginStatus>,
}

#[derive(Debug)]
struct SlotRecord {
    pane_id: String,
    kind: SlotKind,
    label: Option<String>,
    hooked: bool,
}

/// Primary handle to a running `muxpilot` engine instance.
#[derive(Debug, Clone)]
pub struct MuxPilotEngine {
    cfg: EngineConfig,
    client: ControlModeClient,
    buffers: Arc<Mutex<HashMap<String, PaneBuffer>>>,
    slots: Arc<Mutex<HashMap<u32, SlotRecord>>>,
    send_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    probe: Arc<dyn PlatformProbe>,
    trace: FlightRecorder,
    plugin_host: Option<PluginHost>,
    output_notify: broadcast::Sender<String>,
}

impl MuxPilotEngine {
    /// Connect to `tmux -C`, start background VT ingestion, and optionally start the plugin host.
    pub async fn start(cfg: EngineConfig) -> Result<Self, CoreError> {
        let trace = FlightRecorder::default();
        let client = ControlModeClient::connect(
            ControlConfig {
                socket: cfg.socket.clone(),
                session: cfg.session.clone(),
                read_only: cfg.read_only,
                pause_after_ms: 1000,
                event_buffer: 2048,
            },
            trace.clone(),
        )
        .await?;

        let plugin_host = if let Some(ref sock) = cfg.plugin_socket {
            Some(PluginHost::start(sock.clone(), trace.clone()).await?)
        } else {
            None
        };

        let buffers: Arc<Mutex<HashMap<String, PaneBuffer>>> = Arc::new(Mutex::new(HashMap::new()));
        let (output_notify, _) = broadcast::channel::<String>(512);

        // Background task feeding raw `%output` / `%extended-output` bytes into
        // bounded per-pane VT ring buffers with panic containment and flow-control resync.
        let mut rx = client.subscribe();
        let bufs_bg = Arc::clone(&buffers);
        let client_bg = client.clone();
        let trace_bg = trace.clone();
        let notify_bg = output_notify.clone();
        let max_lines = cfg.max_pane_lines;
        let plugin_bg = plugin_host.clone();

        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(Notification::Output { pane_id, data })
                    | Ok(Notification::ExtendedOutput { pane_id, data, .. }) => {
                        let osc_events: Vec<Osc133Event> = {
                            let mut g = bufs_bg.lock().await;
                            let entry = g
                                .entry(pane_id.clone())
                                .or_insert_with(|| PaneBuffer::new(max_lines));
                            let res = catch_unwind(AssertUnwindSafe(|| {
                                entry.feed(&data);
                                entry.drain_osc133_events()
                            }));
                            match res {
                                Ok(ev) => ev,
                                Err(payload) => {
                                    let msg = panic_message(payload);
                                    trace_bg.record_panic("vt_feed", &msg);
                                    // Reset corrupted buffer cleanly — never crash the daemon.
                                    *entry = PaneBuffer::new(max_lines);
                                    Vec::new()
                                }
                            }
                        };
                        let _ = notify_bg.send(pane_id.clone());
                        if let Some(ref host) = plugin_bg
                            && !osc_events.is_empty()
                        {
                            for ev in osc_events {
                                host.broadcast_event(
                                    "osc133",
                                    serde_json::json!({ "pane_id": pane_id, "event": ev }),
                                )
                                .await;
                            }
                        }
                    }
                    Ok(Notification::Pause { pane_id }) => {
                        let client_resync = client_bg.clone();
                        let bufs_resync = Arc::clone(&bufs_bg);
                        let notify_resync = notify_bg.clone();
                        tokio::spawn(async move {
                            if let Ok(snap) = client_resync.resync_and_continue(&pane_id).await {
                                let mut g = bufs_resync.lock().await;
                                let entry = g
                                    .entry(pane_id.clone())
                                    .or_insert_with(|| PaneBuffer::new(max_lines));
                                entry.resync_snapshot(&snap);
                            }
                            let _ = notify_resync.send(pane_id);
                        });
                    }
                    Ok(Notification::Exit { .. }) => break,
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        trace_bg.record(
                            "event_bus_lagged",
                            None,
                            serde_json::json!({ "dropped": n }),
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let engine = Self {
            cfg,
            client,
            buffers,
            slots: Arc::new(Mutex::new(HashMap::new())),
            send_locks: Arc::new(Mutex::new(HashMap::new())),
            probe: Arc::new(NativePlatformProbe),
            trace,
            plugin_host,
            output_notify,
        };
        let _ = engine.rehydrate_slots().await;
        Ok(engine)
    }

    /// Borrow a reference to the underlying control-mode client (e.g. for benchmarks).
    #[must_use]
    pub const fn control(&self) -> &ControlModeClient {
        &self.client
    }

    /// Access the flight recorder.
    #[must_use]
    pub const fn trace(&self) -> &FlightRecorder {
        &self.trace
    }

    /// Subscribe to pane output notifications (emits `pane_id` whenever `%output` arrives).
    #[must_use]
    pub fn subscribe_output(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.output_notify.subscribe()
    }

    /// Register and spawn an out-of-process plugin.
    pub async fn spawn_plugin(&self, spec: PluginSpec) -> Result<(), CoreError> {
        let host = self
            .plugin_host
            .as_ref()
            .ok_or_else(|| CoreError::Plugin("plugin host not enabled".to_owned()))?;
        host.spawn_plugin(spec).await
    }

    /// Call an RPC method on a connected plugin.
    pub async fn call_plugin(
        &self,
        plugin_name: &str,
        method: &str,
        params: serde_json::Value,
        timeout_ms: u64,
    ) -> Result<serde_json::Value, CoreError> {
        let host = self
            .plugin_host
            .as_ref()
            .ok_or_else(|| CoreError::Plugin("plugin host not enabled".to_owned()))?;
        host.call(plugin_name, method, params, Duration::from_millis(timeout_ms))
            .await
    }

    /// Return structured engine info and capabilities.
    pub async fn server_info(&self) -> ServerInfo {
        let open_slots = self.slots.lock().await.len();
        let plugins = match &self.plugin_host {
            Some(h) => h.status().await,
            None => Vec::new(),
        };
        ServerInfo {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            tmux_version: self.client.version().to_string(),
            session: self.cfg.session.clone(),
            read_only: self.cfg.read_only,
            allow_native_ids: self.cfg.allow_native_ids,
            capabilities: self.client.capabilities(),
            open_slots,
            plugins,
        }
    }

    /// List all panes inside the attached session.
    pub async fn list_panes(&self) -> Result<Vec<PaneInfo>, CoreError> {
        let fmt = "#{pane_id}\t#{pane_pid}\t#{pane_tty}\t#{pane_current_command}\t#{pane_current_path}\t#{pane_dead}\t#{@muxpilot_owner}";
        let cmd = format_command(&[
            "list-panes",
            "-s",
            "-t",
            &self.cfg.session,
            "-F",
            fmt,
        ]);
        let raw = self.client.execute_raw(&cmd).await?;
        let slots_guard = self.slots.lock().await;
        let mut out = Vec::new();
        for line in raw.lines() {
            let mut parts = line.split('\t');
            let Some(pane_id) = parts.next() else {
                continue;
            };
            if pane_id.is_empty() {
                continue;
            }
            let pane_pid = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
            let pane_tty = parts.next().unwrap_or_default().to_owned();
            let foreground_cmd = parts.next().unwrap_or_default().to_owned();
            let cwd = parts.next().unwrap_or_default().to_owned();
            let is_dead = parts.next().unwrap_or("0") == "1";
            let owner = parts.next().filter(|s| !s.is_empty()).map(str::to_owned);
            let slot = slots_guard
                .iter()
                .find(|(_, r)| r.pane_id == pane_id)
                .map(|(s, _)| *s);
            out.push(PaneInfo {
                pane_id: pane_id.to_owned(),
                pane_pid,
                pane_tty,
                foreground_cmd,
                cwd,
                is_dead,
                owner,
                slot,
            });
        }
        Ok(out)
    }

    /// List all slots currently held by this engine.
    pub async fn list_slots(&self) -> Vec<SlotInfo> {
        let g = self.slots.lock().await;
        let mut items: Vec<SlotInfo> = g
            .iter()
            .map(|(&slot, rec)| SlotInfo {
                slot,
                pane_id: rec.pane_id.clone(),
                kind: rec.kind,
                label: rec.label.clone(),
                created: false,
            })
            .collect();
        items.sort_by_key(|i| i.slot);
        items
    }

    /// Open (or reuse) a managed slot, or borrow an idle user pane.
    pub async fn open_slot(&self, req: OpenSlotRequest) -> Result<SlotInfo, CoreError> {
        let slot_num = req.slot.unwrap_or(1);

        // Reuse existing live slot if still present in tmux.
        if let Some(existing) = self.slots.lock().await.get(&slot_num).map(|r| (r.pane_id.clone(), r.kind, r.label.clone())) {
            if self.pane_exists(&existing.0).await {
                if req.borrow_pane_id.is_some() {
                    return Err(CoreError::InvalidArgument(format!(
                        "slot {slot_num} is already open ({})",
                        existing.0
                    )));
                }
                return Ok(SlotInfo {
                    slot: slot_num,
                    pane_id: existing.0,
                    kind: existing.1,
                    label: existing.2,
                    created: false,
                });
            }
            self.slots.lock().await.remove(&slot_num);
        }

        // Borrow an existing idle user pane (never killed or interrupted).
        if let Some(borrow_id) = req.borrow_pane_id {
            let panes = self.list_panes().await?;
            let target = panes
                .into_iter()
                .find(|p| p.pane_id == borrow_id)
                .ok_or_else(|| CoreError::NotFound(borrow_id.clone()))?;
            if target.is_dead {
                return Err(CoreError::PolicyRefused(format!("pane {borrow_id} is dead")));
            }
            let tty = self
                .probe
                .probe_pane(target.pane_pid, Some(&target.pane_tty), Some(&target.foreground_cmd));
            if !tty.foreground_is_shell {
                return Err(CoreError::PolicyRefused(format!(
                    "pane {borrow_id} is running '{}'; only idle shell panes can be borrowed",
                    target.foreground_cmd
                )));
            }
            self.ensure_buffer_seeded(&borrow_id).await?;
            self.slots.lock().await.insert(
                slot_num,
                SlotRecord {
                    pane_id: borrow_id.clone(),
                    kind: SlotKind::Borrowed,
                    label: req.label.clone(),
                    hooked: false,
                },
            );
            return Ok(SlotInfo {
                slot: slot_num,
                pane_id: borrow_id,
                kind: SlotKind::Borrowed,
                label: req.label,
                created: false,
            });
        }

        // Create a new pane (either dedicated window or detached split beside active pane).
        let pane_id = if req.window {
            let win_name = req
                .label
                .as_deref()
                .map_or_else(|| format!("agent:{slot_num}"), |l| format!("agent:{slot_num} · {l}"));
            let caps = self.client.capabilities();
            if caps.rewrite_neww_as_split_break {
                // Create detached pane explicitly and break THAT pane ID so user focus is untouched.
                let new_pane = self
                    .client
                    .execute_raw(&format_command(&[
                        "split-window",
                        "-d",
                        "-t",
                        &self.cfg.session,
                        "-P",
                        "-F",
                        "#{pane_id}",
                    ]))
                    .await?
                    .trim()
                    .to_owned();
                self.client
                    .execute_raw(&format_command(&[
                        "break-pane",
                        "-d",
                        "-s",
                        &new_pane,
                        "-n",
                        &win_name,
                        "-P",
                        "-F",
                        "#{pane_id}",
                    ]))
                    .await?
                    .trim()
                    .to_owned()
            } else {
                let cmd = build_new_window(
                    &caps,
                    Some(&self.cfg.session),
                    Some(&win_name),
                    true,
                    Some("#{pane_id}"),
                );
                self.client.execute_raw(&cmd).await?.trim().to_owned()
            }
        } else {
            let cmd = format_command(&[
                "split-window",
                "-d",
                "-t",
                &self.cfg.session,
                "-P",
                "-F",
                "#{pane_id}",
            ]);
            self.client.execute_raw(&cmd).await?.trim().to_owned()
        };

        // Stamp session ownership + slot metadata so reconnects rehydrate the exact same slots.
        let kind = if req.window {
            SlotKind::Window
        } else {
            SlotKind::Split
        };
        let kind_str = match kind {
            SlotKind::Split => "split",
            SlotKind::Window => "window",
            SlotKind::Borrowed => "borrowed",
        };
        let slot_str = slot_num.to_string();
        for (opt, val) in [
            ("@muxpilot_owner", self.cfg.owner_id.as_str()),
            ("@muxpilot_slot", slot_str.as_str()),
            ("@muxpilot_kind", kind_str),
        ] {
            let _ = self
                .client
                .execute_raw(&format_command(&["set-option", "-p", "-t", &pane_id, opt, val]))
                .await;
        }

        let title = req
            .label
            .as_deref()
            .map_or_else(|| format!("agent:{slot_num}"), |l| format!("agent:{slot_num} · {l}"));
        let _ = self
            .client
            .execute_raw(&format_command(&["select-pane", "-t", &pane_id, "-T", &title]))
            .await;

        self.ensure_buffer_seeded(&pane_id).await?;
        let hooked = self.install_osc133_hooks(&pane_id).await;

        self.slots.lock().await.insert(
            slot_num,
            SlotRecord {
                pane_id: pane_id.clone(),
                kind,
                label: req.label.clone(),
                hooked,
            },
        );
        self.trace.record(
            "slot_opened",
            Some(&pane_id),
            serde_json::json!({ "slot": slot_num, "kind": kind, "hooked": hooked }),
        );

        Ok(SlotInfo {
            slot: slot_num,
            pane_id,
            kind,
            label: req.label,
            created: true,
        })
    }

    /// Close a specific slot or all slots (`None` = close all).
    /// Borrowed user panes are released with zero keys sent and never killed.
    pub async fn close_slot(&self, slot: Option<u32>) -> Result<Vec<serde_json::Value>, CoreError> {
        let targets: Vec<(u32, SlotRecord)> = {
            let mut g = self.slots.lock().await;
            match slot {
                Some(n) => match g.remove(&n) {
                    Some(rec) => vec![(n, rec)],
                    None => Vec::new(),
                },
                None => g.drain().collect(),
            }
        };

        let mut results = Vec::new();
        for (n, rec) in targets {
            match rec.kind {
                SlotKind::Borrowed => {
                    results.push(serde_json::json!({
                        "slot": n,
                        "pane_id": rec.pane_id,
                        "action": "released",
                    }));
                }
                SlotKind::Split | SlotKind::Window => {
                    let cmd = format_command(&["kill-pane", "-t", &rec.pane_id]);
                    let action = if self.client.execute_raw(&cmd).await.is_ok() {
                        "killed"
                    } else {
                        "none"
                    };
                    self.buffers.lock().await.remove(&rec.pane_id);
                    results.push(serde_json::json!({
                        "slot": n,
                        "pane_id": rec.pane_id,
                        "action": action,
                    }));
                }
            }
        }
        Ok(results)
    }

    /// Send raw literal text (`literal: true`) or symbolic tmux key names (`literal: false`).
    ///
    /// Key names like `C-c` and `Escape` always bypass readiness guards so interrupts
    /// reach busy panes immediately.
    pub async fn send_keys(
        &self,
        slot: Option<u32>,
        pane_id_override: Option<&str>,
        keys: &str,
        literal: bool,
        enter: bool,
    ) -> Result<String, CoreError> {
        let (pane_id, _) = self.resolve_existing_pane(slot, pane_id_override).await?;
        let lock = self.pane_send_lock(&pane_id).await;
        let _guard = lock.lock().await;

        if literal {
            if !keys.is_empty() {
                let cmd = build_send_literal_bytes(&pane_id, keys.as_bytes());
                self.client.execute_raw(&cmd).await?;
            }
            if enter {
                self.client
                    .execute_raw(&build_send_key_names(&pane_id, &["Enter"]))
                    .await?;
            }
        } else {
            let parts: Vec<&str> = keys.split_whitespace().collect();
            if !parts.is_empty() {
                self.client
                    .execute_raw(&build_send_key_names(&pane_id, &parts))
                    .await?;
            }
            if enter {
                self.client
                    .execute_raw(&build_send_key_names(&pane_id, &["Enter"]))
                    .await?;
            }
        }

        self.trace.record(
            "send_keys",
            Some(&pane_id),
            serde_json::json!({ "literal": literal, "enter": enter, "len": keys.len() }),
        );
        Ok(pane_id)
    }

    /// Execute a bare command in a slot (creating it on demand) with 5-layer completion.
    pub async fn exec(&self, req: ExecRequest) -> Result<ExecResult, CoreError> {
        let start = Instant::now();
        let (pane_id, slot_num, created, hooked) = if let Some(ref raw_id) = req.pane_id {
            if !self.cfg.allow_native_ids {
                return Err(CoreError::PolicyRefused(
                    "native pane_id addressing is disabled; enable allow_native_ids or use slot"
                        .to_owned(),
                ));
            }
            if !self.pane_in_session(raw_id).await {
                return Err(CoreError::PolicyRefused(format!(
                    "native pane {raw_id} does not belong to session '{}'",
                    self.cfg.session
                )));
            }
            self.ensure_buffer_seeded(raw_id).await?;
            (raw_id.clone(), None, false, false)
        } else {
            let slot_n = req.slot.unwrap_or(1);
            let info = self
                .open_slot(OpenSlotRequest {
                    slot: Some(slot_n),
                    ..Default::default()
                })
                .await?;
            let is_hooked = self
                .slots
                .lock()
                .await
                .get(&slot_n)
                .is_some_and(|r| r.hooked);
            (info.pane_id, Some(slot_n), info.created, is_hooked)
        };

        let lock = self.pane_send_lock(&pane_id).await;
        let _guard = lock.lock().await;

        // Wait for kernel shell readiness (line editor active or prompt settled).
        self.wait_for_shell_ready(&pane_id, Duration::from_secs(10)).await?;

        // Snapshot starting cursor, monotonic OSC 133 counters, and subscribe BEFORE sending.
        let start_cursor = self.pane_cursor(&pane_id).await;
        let start_started_count = self.pane_started_count_snapshot(&pane_id).await;
        let start_finish_count = self.pane_finish_count_snapshot(&pane_id).await;
        let mut notify_rx = self.output_notify.subscribe();

        // Send bare command + CR (Enter) in ONE `send-keys -H` command.
        // Do NOT `;`-chain commands on one control-mode line: tmux emits one
        // `%begin/%end` block per `;`-separated command, which shifts reply framing!
        let mut payload = req.command.as_bytes().to_vec();
        payload.push(b'\r');
        self.client
            .execute_raw(&build_send_literal_bytes(&pane_id, &payload))
            .await?;

        self.trace.record(
            "exec_start",
            Some(&pane_id),
            serde_json::json!({ "slot": slot_num, "command": req.command, "hooked": hooked }),
        );

        let timeout_ms = req.timeout_ms.unwrap_or(60_000).min(1_500_000);
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let quiescence = Duration::from_millis(req.quiescence_ms.unwrap_or(700));
        let hooked_fallback_grace = quiescence.max(Duration::from_millis(2_500));
        let pattern_re = req
            .until_pattern
            .as_deref()
            .and_then(|p| Regex::new(p).ok());

        let mut last_change = Instant::now();
        let mut saw_output = false;
        let mut saw_osc_start = false;
        let completed_by;
        let mut exit_code: Option<i32> = None;
        let mut timed_out = false;
        let mut prev_cursor = start_cursor;
        let mut prev_tail_len = 0usize;
        let mut accepted = false;

        loop {
            let now = Instant::now();
            if now >= deadline {
                timed_out = true;
                completed_by = "timeout";
                break;
            }

            let cur_cursor = self.pane_cursor(&pane_id).await;
            if cur_cursor > prev_cursor {
                saw_output = true;
                accepted = true;
                last_change = now;
                prev_cursor = cur_cursor;
            }

            if !saw_osc_start
                && self.pane_started_count_snapshot(&pane_id).await > start_started_count
            {
                saw_osc_start = true;
                accepted = true;
            }

            // Layer 1: Race-free OSC 133 completion marker with exact exit code.
            let (cur_finish_count, cur_exit, tail_text) =
                self.pane_progress_snapshot(&pane_id, start_cursor).await;
            if tail_text.len() != prev_tail_len {
                if tail_text.len() > prev_tail_len {
                    saw_output = true;
                    accepted = true;
                }
                prev_tail_len = tail_text.len();
                last_change = now;
            }
            if cur_finish_count > start_finish_count {
                accepted = true;
                completed_by = "osc133";
                exit_code = cur_exit;
                break;
            }

            // Layer 2: Pattern match.
            if let Some(ref re) = pattern_re
                && re.is_match(&tail_text)
            {
                accepted = true;
                completed_by = "pattern";
                break;
            }
            if pattern_re.is_none()
                && let Some(ref lit) = req.until_pattern
                && tail_text.contains(lit)
            {
                accepted = true;
                completed_by = "pattern";
                break;
            }

            // Layer 3: Process exit / pane died check (throttled every ~150ms when idle).
            if last_change.elapsed() >= Duration::from_millis(150)
                && let Ok(info) = self.fetch_pane_info(&pane_id).await {
                    if info.is_dead {
                        if let Ok(st_raw) = self
                            .client
                            .execute_raw(&format_command(&[
                                "display-message",
                                "-p",
                                "-t",
                                &pane_id,
                                "#{pane_dead_status}",
                            ]))
                            .await
                        {
                            exit_code = st_raw.trim().parse::<i32>().ok();
                        }
                        completed_by = "process_exit";
                        break;
                    }
                    // Layer 4: Quiescence fallback. If hooks were supposedly active but the
                    // shell lost them (e.g. `exec bash`, subshell, or REPL), fall back after
                    // a grace period instead of hanging for the full 60s timeout.
                    let can_quiesce = !hooked
                        || (!saw_osc_start && last_change.elapsed() >= hooked_fallback_grace)
                        || !crate::platform::is_shell_name(&info.foreground_cmd);
                    if can_quiesce && saw_output && last_change.elapsed() >= quiescence {
                        completed_by = "quiescence";
                        break;
                    }
                }

            let wait_slice = Duration::from_millis(80).min(deadline.saturating_duration_since(now));
            let _ = tokio::time::timeout(wait_slice, notify_rx.recv()).await;
        }

        // Small grace drain so final output line lands in the VT buffer.
        tokio::time::sleep(Duration::from_millis(25)).await;

        let read = self
            .read_pane_internal(
                &pane_id,
                Some(start_cursor),
                None,
                None,
                req.fold.unwrap_or(self.cfg.fold_default),
                req.redact.unwrap_or(self.cfg.redact_default),
            )
            .await?;

        let duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.trace.record(
            "exec_done",
            Some(&pane_id),
            serde_json::json!({
                "completed_by": completed_by,
                "exit_code": exit_code,
                "timed_out": timed_out,
                "accepted": accepted,
                "duration_ms": duration_ms,
                "raw_lines": read.raw_line_count,
            }),
        );

        Ok(ExecResult {
            slot: slot_num,
            pane_id,
            created,
            completed_by: completed_by.to_owned(),
            exit_code,
            timed_out,
            accepted,
            duration_ms,
            read,
        })
    }

    /// Read delta (`since_seq`) or paged raw history (`offset`, `limit`) from a pane.
    #[allow(clippy::too_many_arguments)]
    pub async fn read_pane(
        &self,
        slot: Option<u32>,
        pane_id_override: Option<&str>,
        since_seq: Option<u64>,
        offset: Option<usize>,
        limit: Option<usize>,
        fold: Option<bool>,
        redact: Option<bool>,
    ) -> Result<ReadResult, CoreError> {
        let (pane_id, _) = self.resolve_existing_pane(slot, pane_id_override).await?;
        self.read_pane_internal(
            &pane_id,
            since_seq,
            offset,
            limit,
            fold.unwrap_or(self.cfg.fold_default),
            redact.unwrap_or(self.cfg.redact_default),
        )
        .await
    }

    /// Compute full semantic + kernel TTY state for a pane.
    pub async fn pane_state(
        &self,
        slot: Option<u32>,
        pane_id_override: Option<&str>,
    ) -> Result<PaneStateReport, CoreError> {
        let (pane_id, resolved_slot) = self.resolve_existing_pane(slot, pane_id_override).await?;
        let info = self.fetch_pane_info(&pane_id).await?;
        let tty = if self.cfg.socket.is_remote() {
            TtyProbe {
                foreground_comm: Some(info.foreground_cmd.clone()),
                foreground_is_shell: crate::platform::is_shell_name(&info.foreground_cmd),
                ..TtyProbe::default()
            }
        } else {
            self.probe
                .probe_pane(info.pane_pid, Some(&info.pane_tty), Some(&info.foreground_cmd))
        };

        let (alt_screen, osc_state, last_exit, cursor, tail) = {
            let g = self.buffers.lock().await;
            if let Some(buf) = g.get(&pane_id) {
                (
                    buf.alternate_screen(),
                    buf.osc133_state(),
                    buf.last_exit_code(),
                    buf.cursor(),
                    buf.tail_text(30),
                )
            } else {
                (false, muxpilot_vt::Osc133State::Unknown, None, 0, String::new())
            }
        };

        let semantic = classify_pane(&StateSignals {
            is_dead: info.is_dead,
            alternate_screen: alt_screen,
            foreground_cmd: Some(&info.foreground_cmd),
            foreground_is_shell: tty.foreground_is_shell,
            tty_echo_off: !tty.echo,
            tty_canonical: tty.canonical,
            osc133_state: osc_state,
            screen_tail: &tail,
        });

        Ok(PaneStateReport {
            pane_id,
            slot: resolved_slot,
            semantic,
            tty,
            alternate_screen: alt_screen,
            last_exit_code: last_exit,
            cwd: info.cwd,
            cursor,
        })
    }

    /// Event-driven wait until a pattern matches or timeout elapses (zero polling).
    pub async fn watch_pattern(
        &self,
        slot: Option<u32>,
        pane_id_override: Option<&str>,
        pattern: &str,
        timeout_ms: u64,
    ) -> Result<(bool, ReadResult), CoreError> {
        let (pane_id, _) = self.resolve_existing_pane(slot, pane_id_override).await?;
        let start_cursor = self.pane_cursor(&pane_id).await;
        let re = Regex::new(pattern).ok();
        let mut rx = self.output_notify.subscribe();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.min(1_500_000));

        let matched = loop {
            let (_, _, tail) = self.pane_progress_snapshot(&pane_id, start_cursor).await;
            let hit = re
                .as_ref()
                .map_or_else(|| tail.contains(pattern), |r| r.is_match(&tail));
            if hit {
                break true;
            }
            let now = Instant::now();
            if now >= deadline {
                break false;
            }
            let _ = tokio::time::timeout(
                Duration::from_millis(200).min(deadline.saturating_duration_since(now)),
                rx.recv(),
            )
            .await;
        };

        let read = self
            .read_pane_internal(&pane_id, Some(start_cursor), None, None, true, true)
            .await?;
        Ok((matched, read))
    }

    /// Send input + Enter to a REPL under the pane send lock and watch from a pre-send cursor
    /// so fast REPL responses can never race ahead of the pattern watch.
    pub async fn repl_exec(
        &self,
        slot: Option<u32>,
        pane_id_override: Option<&str>,
        input: &str,
        prompt_pattern: &str,
        timeout_ms: u64,
    ) -> Result<(bool, ReadResult), CoreError> {
        let (pane_id, _) = self.resolve_existing_pane(slot, pane_id_override).await?;
        let lock = self.pane_send_lock(&pane_id).await;
        let _guard = lock.lock().await;

        let start_cursor = self.pane_cursor(&pane_id).await;
        let re = Regex::new(prompt_pattern).ok();
        let mut rx = self.output_notify.subscribe();

        let mut payload = input.as_bytes().to_vec();
        payload.push(b'\r');
        self.client
            .execute_raw(&build_send_literal_bytes(&pane_id, &payload))
            .await?;

        let deadline = Instant::now() + Duration::from_millis(timeout_ms.min(1_500_000));
        let matched = loop {
            let (_, _, tail) = self.pane_progress_snapshot(&pane_id, start_cursor).await;
            let hit = re
                .as_ref()
                .map_or_else(|| tail.contains(prompt_pattern), |r| r.is_match(&tail));
            if hit {
                break true;
            }
            let now = Instant::now();
            if now >= deadline {
                break false;
            }
            let _ = tokio::time::timeout(
                Duration::from_millis(200).min(deadline.saturating_duration_since(now)),
                rx.recv(),
            )
            .await;
        };

        let read = self
            .read_pane_internal(&pane_id, Some(start_cursor), None, None, true, true)
            .await?;
        Ok((matched, read))
    }

    /// Inspect a pane for an approval/permission prompt and return its SHA-256 screen digest.
    ///
    /// Derives `semantic` from the **exact same `capture-pane` snapshot** hashed into `digest`
    /// so inspect itself has no internal snapshot mismatch.
    pub async fn approval_inspect(
        &self,
        slot: Option<u32>,
        pane_id_override: Option<&str>,
    ) -> Result<ApprovalInspectResult, CoreError> {
        let (pane_id, _) = self.resolve_existing_pane(slot, pane_id_override).await?;
        let raw = self
            .client
            .execute_raw(&build_capture_pane(&pane_id, None, None, true, false))
            .await?;
        let digest = sha256_digest(&raw);
        let scrubbed = muxpilot_vt::redact_secrets(&raw).text;

        let info = self.fetch_pane_info(&pane_id).await?;
        let tty = if self.cfg.socket.is_remote() {
            TtyProbe {
                foreground_comm: Some(info.foreground_cmd.clone()),
                foreground_is_shell: crate::platform::is_shell_name(&info.foreground_cmd),
                ..TtyProbe::default()
            }
        } else {
            self.probe
                .probe_pane(info.pane_pid, Some(&info.pane_tty), Some(&info.foreground_cmd))
        };
        let (alt_screen, osc_state) = {
            let g = self.buffers.lock().await;
            g.get(&pane_id).map_or(
                (false, muxpilot_vt::Osc133State::Unknown),
                |b| (b.alternate_screen(), b.osc133_state()),
            )
        };
        let semantic = classify_pane(&StateSignals {
            is_dead: info.is_dead,
            alternate_screen: alt_screen,
            foreground_cmd: Some(&info.foreground_cmd),
            foreground_is_shell: tty.foreground_is_shell,
            tty_echo_off: !tty.echo,
            tty_canonical: tty.canonical,
            osc133_state: osc_state,
            screen_tail: &raw,
        });

        self.trace.record(
            "approval_inspect",
            Some(&pane_id),
            serde_json::json!({ "digest": digest }),
        );
        Ok(ApprovalInspectResult {
            pane_id,
            semantic,
            digest,
            screen: scrubbed,
        })
    }

    /// Respond to a permission prompt strictly under a send lock after verifying:
    /// 1. `expected_digest` is a valid 64-char lowercase hex SHA-256 digest
    /// 2. The pane is alive and not flickering/redrawing (double-capture stability check)
    /// 3. Both captures match `expected_digest`
    /// 4. Key + `Enter` are sent in a **single control-mode command line** to minimize TOCTOU window
    pub async fn approval_respond(
        &self,
        slot: Option<u32>,
        pane_id_override: Option<&str>,
        expected_digest: &str,
        decision: ApprovalDecision,
    ) -> Result<String, CoreError> {
        let valid_hex = expected_digest.len() == 64
            && expected_digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !valid_hex {
            return Err(CoreError::InvalidArgument(
                "expected_digest must be a 64-character lowercase hex SHA-256 string".to_owned(),
            ));
        }

        let (pane_id, _) = self.resolve_existing_pane(slot, pane_id_override).await?;
        let lock = self.pane_send_lock(&pane_id).await;
        let _guard = lock.lock().await;

        let info = self.fetch_pane_info(&pane_id).await?;
        if info.is_dead {
            return Err(CoreError::PolicyRefused(format!(
                "pane {pane_id} is dead; refusing to send approval"
            )));
        }

        let cap_cmd = build_capture_pane(&pane_id, None, None, true, false);
        let snap1 = self.client.execute_raw(&cap_cmd).await?;
        let d1 = sha256_digest(&snap1);
        if d1 != expected_digest {
            return Err(CoreError::ApprovalDigestMismatch {
                expected: expected_digest.to_owned(),
                actual: d1,
            });
        }

        // Stability check: catch asynchronous TUI redraws/flicker before injecting input.
        tokio::time::sleep(Duration::from_millis(90)).await;
        let snap2 = self.client.execute_raw(&cap_cmd).await?;
        let d2 = sha256_digest(&snap2);
        if d2 != expected_digest {
            self.trace.record(
                "approval_flicker_blocked",
                Some(&pane_id),
                serde_json::json!({ "expected": expected_digest, "actual": d2 }),
            );
            return Err(CoreError::ApprovalDigestMismatch {
                expected: expected_digest.to_owned(),
                actual: d2,
            });
        }

        // Send key + CR (Enter) in ONE `send-keys -H` command (single tmux -C reply, no gap).
        let payload: &[u8] = match decision {
            ApprovalDecision::ApproveOnce => b"y\r",
            ApprovalDecision::Deny => b"n\r",
        };
        self.client
            .execute_raw(&build_send_literal_bytes(&pane_id, payload))
            .await?;

        self.trace.record(
            "approval_respond",
            Some(&pane_id),
            serde_json::json!({ "decision": decision, "digest": d2 }),
        );
        Ok(pane_id)
    }

    /// Return recent flight-recorder trace events.
    #[must_use]
    pub fn trace_tail(&self, limit: usize) -> Vec<TraceEvent> {
        self.trace.tail(limit)
    }

    /// Shut down plugin host and detach cleanly from tmux without killing sessions.
    pub async fn shutdown(&self) {
        if let Some(ref host) = self.plugin_host {
            host.shutdown().await;
        }
        self.client.detach().await;
    }

    async fn read_pane_internal(
        &self,
        pane_id: &str,
        since_seq: Option<u64>,
        offset: Option<usize>,
        limit: Option<usize>,
        fold: bool,
        redact: bool,
    ) -> Result<ReadResult, CoreError> {
        let opts = ReadOptions { fold, redact };
        let g = self.buffers.lock().await;
        if let Some(buf) = g.get(pane_id) {
            if let Some(off) = offset {
                return Ok(buf.read_page(off, limit.unwrap_or(200), opts));
            }
            return Ok(buf.read_delta(since_seq.unwrap_or(0), opts));
        }
        drop(g);

        // Buffer not seeded yet — fetch snapshot from tmux over control mode.
        self.ensure_buffer_seeded(pane_id).await?;
        let g = self.buffers.lock().await;
        if let Some(buf) = g.get(pane_id) {
            if let Some(off) = offset {
                return Ok(buf.read_page(off, limit.unwrap_or(200), opts));
            }
            return Ok(buf.read_delta(since_seq.unwrap_or(0), opts));
        }
        Err(CoreError::NotFound(pane_id.to_owned()))
    }

    async fn resolve_existing_pane(
        &self,
        slot: Option<u32>,
        pane_id_override: Option<&str>,
    ) -> Result<(String, Option<u32>), CoreError> {
        if let Some(pid) = pane_id_override {
            if !self.cfg.allow_native_ids {
                return Err(CoreError::PolicyRefused(
                    "native pane_id addressing is disabled; use slot or enable allow_native_ids"
                        .to_owned(),
                ));
            }
            if !self.pane_in_session(pid).await {
                return Err(CoreError::PolicyRefused(format!(
                    "native pane {pid} does not belong to session '{}'",
                    self.cfg.session
                )));
            }
            return Ok((pid.to_owned(), None));
        }
        let n = slot.unwrap_or(1);
        let g = self.slots.lock().await;
        let rec = g
            .get(&n)
            .ok_or_else(|| CoreError::NotFound(format!("slot {n} is not open")))?;
        Ok((rec.pane_id.clone(), Some(n)))
    }

    async fn pane_in_session(&self, pane_id: &str) -> bool {
        let cmd = format_command(&[
            "display-message",
            "-p",
            "-t",
            pane_id,
            "#{session_name}\t#{pane_id}",
        ]);
        match self.client.execute_raw(&cmd).await {
            Ok(out) => {
                let mut parts = out.trim_end().split('\t');
                let sess = parts.next().unwrap_or("");
                let id = parts.next().unwrap_or("");
                sess == self.cfg.session && id == pane_id
            }
            Err(_) => false,
        }
    }

    async fn pane_exists(&self, pane_id: &str) -> bool {
        let cmd = format_command(&["display-message", "-p", "-t", pane_id, "#{pane_id}"]);
        matches!(self.client.execute_raw(&cmd).await, Ok(out) if out.trim() == pane_id)
    }

    async fn fetch_pane_info(&self, pane_id: &str) -> Result<PaneInfo, CoreError> {
        let fmt = "#{pane_id}\t#{pane_pid}\t#{pane_tty}\t#{pane_current_command}\t#{pane_current_path}\t#{pane_dead}\t#{@muxpilot_owner}";
        let cmd = format_command(&["display-message", "-p", "-t", pane_id, fmt]);
        let raw = self.client.execute_raw(&cmd).await?;
        let mut parts = raw.trim_end().split('\t');
        let id = parts
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CoreError::NotFound(pane_id.to_owned()))?;
        Ok(PaneInfo {
            pane_id: id.to_owned(),
            pane_pid: parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0),
            pane_tty: parts.next().unwrap_or_default().to_owned(),
            foreground_cmd: parts.next().unwrap_or_default().to_owned(),
            cwd: parts.next().unwrap_or_default().to_owned(),
            is_dead: parts.next().unwrap_or("0") == "1",
            owner: parts.next().filter(|s| !s.is_empty()).map(str::to_owned),
            slot: None,
        })
    }

    async fn ensure_buffer_seeded(&self, pane_id: &str) -> Result<(), CoreError> {
        if self.buffers.lock().await.contains_key(pane_id) {
            return Ok(());
        }
        let snap = self
            .client
            .execute_raw(&build_capture_pane(pane_id, None, None, true, false))
            .await
            .unwrap_or_default();
        let mut g = self.buffers.lock().await;
        let buf = g
            .entry(pane_id.to_owned())
            .or_insert_with(|| PaneBuffer::new(self.cfg.max_pane_lines));
        if !snap.is_empty() && buf.cursor() == 0 {
            buf.resync_snapshot(&snap);
        }
        Ok(())
    }

    async fn install_osc133_hooks(&self, pane_id: &str) -> bool {
        // Wait for shell readiness FIRST so transient .bashrc/.zshrc startup subprocesses
        // (like dircolors/lesspipe/uname) don't cause us to skip hook installation.
        let _ = self.wait_for_shell_ready(pane_id, Duration::from_secs(5)).await;
        let deadline_shell = Instant::now() + Duration::from_secs(2);
        let snippet = loop {
            if let Ok(info) = self.fetch_pane_info(pane_id).await
                && let Some(s) = osc133_setup_for_shell(&info.foreground_cmd)
            {
                break s;
            }
            if Instant::now() >= deadline_shell {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(35)).await;
        };
        let init_line = format!(" {snippet}; clear");
        if self
            .client
            .execute_raw(&build_send_literal_bytes(pane_id, init_line.as_bytes()))
            .await
            .is_err()
        {
            return false;
        }
        if self
            .client
            .execute_raw(&build_send_key_names(pane_id, &["Enter"]))
            .await
            .is_err()
        {
            return false;
        }
        // Wait until the shell emits OSC 133 Prompt/Input mark confirming hooks took effect.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let st = self.pane_osc_state_snapshot(pane_id).await;
            if matches!(
                st,
                muxpilot_vt::Osc133State::Prompt | muxpilot_vt::Osc133State::Input
            ) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        false
    }

    async fn wait_for_shell_ready(&self, pane_id: &str, max_wait: Duration) -> Result<(), CoreError> {
        let deadline = Instant::now() + max_wait;
        while Instant::now() < deadline {
            let info = self.fetch_pane_info(pane_id).await?;
            let tty = self
                .probe
                .probe_pane(info.pane_pid, Some(&info.pane_tty), Some(&info.foreground_cmd));
            // Accept immediately when shell line editor holds the TTY, or for non-shell REPLs/programs.
            if tty.line_editor_active || !tty.foreground_is_shell {
                return Ok(());
            }
            // Fallback for shells running with canonical mode (e.g. dash / bash --noediting).
            let osc = self.pane_osc_state_snapshot(pane_id).await;
            if matches!(
                osc,
                muxpilot_vt::Osc133State::Prompt
                    | muxpilot_vt::Osc133State::Input
                    | muxpilot_vt::Osc133State::Finished
            ) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(35)).await;
        }
        // Don't deadlock on exotic shells whose TTY flags never flip; continue after wait.
        Ok(())
    }

    async fn pane_cursor(&self, pane_id: &str) -> u64 {
        self.buffers
            .lock()
            .await
            .get(pane_id)
            .map_or(0, PaneBuffer::cursor)
    }

    async fn pane_osc_state_snapshot(&self, pane_id: &str) -> muxpilot_vt::Osc133State {
        self.buffers
            .lock()
            .await
            .get(pane_id)
            .map_or(muxpilot_vt::Osc133State::Unknown, PaneBuffer::osc133_state)
    }

    /// Rehydrate slots tagged with this engine's `@muxpilot_owner` and `@muxpilot_slot`.
    pub async fn rehydrate_slots(&self) -> Result<usize, CoreError> {
        let fmt = "#{pane_id}\t#{@muxpilot_owner}\t#{@muxpilot_slot}\t#{@muxpilot_kind}\t#{pane_dead}";
        let cmd = format_command(&["list-panes", "-s", "-t", &self.cfg.session, "-F", fmt]);
        let raw = self.client.execute_raw(&cmd).await?;
        let mut recovered = 0usize;

        for line in raw.lines() {
            let mut parts = line.split('\t');
            let Some(pane_id) = parts.next().filter(|s| !s.is_empty()) else {
                continue;
            };
            let owner = parts.next().unwrap_or("");
            let slot_str = parts.next().unwrap_or("");
            let kind_str = parts.next().unwrap_or("split");
            let is_dead = parts.next().unwrap_or("0") == "1";

            if is_dead || owner != self.cfg.owner_id {
                continue;
            }
            let Ok(slot_num) = slot_str.parse::<u32>() else {
                continue;
            };
            let kind = match kind_str {
                "window" => SlotKind::Window,
                "borrowed" => SlotKind::Borrowed,
                _ => SlotKind::Split,
            };

            let mut slots_g = self.slots.lock().await;
            if slots_g.contains_key(&slot_num) {
                continue;
            }
            slots_g.insert(
                slot_num,
                SlotRecord {
                    pane_id: pane_id.to_owned(),
                    kind,
                    label: None,
                    hooked: false,
                },
            );
            drop(slots_g);
            let _ = self.ensure_buffer_seeded(pane_id).await;
            recovered = recovered.saturating_add(1);
        }

        if recovered > 0 {
            self.trace.record(
                "slots_rehydrated",
                None,
                serde_json::json!({ "count": recovered, "owner": self.cfg.owner_id }),
            );
        }
        Ok(recovered)
    }

    /// Re-capture all open slots into their VT ring buffers after a reconnect.
    pub async fn resync_all_slots(&self) -> Result<usize, CoreError> {
        let pane_ids: Vec<String> = self
            .slots
            .lock()
            .await
            .values()
            .map(|r| r.pane_id.clone())
            .collect();
        let mut count = 0usize;
        for pid in pane_ids {
            if let Ok(snap) = self
                .client
                .execute_raw(&build_capture_pane(&pid, Some(-2000), None, true, false))
                .await
            {
                let mut bufs = self.buffers.lock().await;
                let entry = bufs
                    .entry(pid)
                    .or_insert_with(|| PaneBuffer::new(self.cfg.max_pane_lines));
                entry.resync_snapshot(&snap);
                count = count.saturating_add(1);
            }
        }
        Ok(count)
    }

    async fn pane_started_count_snapshot(&self, pane_id: &str) -> u64 {
        self.buffers
            .lock()
            .await
            .get(pane_id)
            .map_or(0, PaneBuffer::osc133_started_count)
    }

    async fn pane_finish_count_snapshot(&self, pane_id: &str) -> u64 {
        self.buffers
            .lock()
            .await
            .get(pane_id)
            .map_or(0, PaneBuffer::osc133_finished_count)
    }

    async fn pane_progress_snapshot(
        &self,
        pane_id: &str,
        since_seq: u64,
    ) -> (u64, Option<i32>, String) {
        let g = self.buffers.lock().await;
        if let Some(buf) = g.get(pane_id) {
            let delta = buf.read_delta(
                since_seq,
                ReadOptions {
                    fold: false,
                    redact: false,
                },
            );
            (buf.osc133_finished_count(), buf.last_exit_code(), delta.text)
        } else {
            (0, None, String::new())
        }
    }

    async fn pane_send_lock(&self, pane_id: &str) -> Arc<Mutex<()>> {
        let mut g = self.send_locks.lock().await;
        Arc::clone(
            g.entry(pane_id.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }
}
