//! Persistent `tmux -C` control-mode client actor with flow control,
//! version adaptation, panic isolation, and graceful detach.

use crate::error::CoreError;
use crate::trace::FlightRecorder;
use muxpilot_proto::command::{build_capture_pane, build_pane_flow_action, build_refresh_flags, build_subscription};
use muxpilot_proto::{Capabilities, CommandReply, ControlFrame, FrameDecoder, Notification, TmuxVersion};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{broadcast, mpsc, oneshot};
use tracing::{debug, warn};

/// Connection target identifying which local `tmux` socket to attach to.
#[derive(Debug, Clone, Default)]
pub struct TmuxSocket {
    /// Explicit socket path (`tmux -S <path>`).
    pub socket_path: Option<PathBuf>,
    /// Named socket (`tmux -L <name>`).
    pub socket_name: Option<String>,
}

impl TmuxSocket {
    /// Append `-S` or `-L` flags to a `tokio::process::Command`.
    pub fn apply_to(&self, cmd: &mut Command) {
        if let Some(ref p) = self.socket_path {
            cmd.arg("-S").arg(p);
        } else if let Some(ref n) = self.socket_name {
            cmd.arg("-L").arg(n);
        }
    }
}

/// Configuration for [`ControlModeClient`].
#[derive(Debug, Clone)]
pub struct ControlConfig {
    /// Socket location (`default` when empty).
    pub socket: TmuxSocket,
    /// Session name to attach to (or create detached if missing).
    pub session: String,
    /// If true, attach with `-f read-only` so mutating commands are blocked by tmux.
    pub read_only: bool,
    /// Pause threshold in milliseconds for `refresh-client -f pause-after=N`.
    pub pause_after_ms: u64,
    /// Broadcast channel buffer for async notifications.
    pub event_buffer: usize,
}

impl Default for ControlConfig {
    fn default() -> Self {
        Self {
            socket: TmuxSocket::default(),
            session: "muxpilot".to_owned(),
            read_only: false,
            pause_after_ms: 1000,
            event_buffer: 1024,
        }
    }
}

struct PendingCommand {
    line: String,
    tx: oneshot::Sender<Result<CommandReply, CoreError>>,
    sent_at: Instant,
}

/// Shared handle to a single persistent `tmux -C` connection.
///
/// Cloning is cheap (`Arc`/channel-based). All commands are serialized in FIFO
/// order over one control-mode stdin pipe — zero subprocess forks after attach!
#[derive(Debug, Clone)]
pub struct ControlModeClient {
    cmd_tx: mpsc::Sender<PendingCommand>,
    events_tx: broadcast::Sender<Notification>,
    version: TmuxVersion,
    capabilities: Capabilities,
    session_name: String,
    paused_panes: Arc<Mutex<HashMap<String, Instant>>>,
    trace: FlightRecorder,
    shutdown_tx: mpsc::Sender<()>,
}

impl ControlModeClient {
    /// Probe `tmux -V`, ensure the target session exists, and attach in control mode.
    pub async fn connect(cfg: ControlConfig, trace: FlightRecorder) -> Result<Self, CoreError> {
        let version = probe_tmux_version(&cfg.socket).await?;
        let capabilities = version.capabilities();
        if !capabilities.supports_control_mode {
            return Err(CoreError::Transport(format!(
                "tmux {version} does not support control mode (-C requires >= 1.8)"
            )));
        }

        // Ensure target session exists BEFORE entering control mode (never mix
        // external subprocesses once attached — critical for tmux 3.5a safety!).
        ensure_session_exists(&cfg.socket, &cfg.session).await?;

        let mut proc_cmd = Command::new("tmux");
        cfg.socket.apply_to(&mut proc_cmd);
        proc_cmd.arg("-C").arg("attach-session").arg("-t").arg(&cfg.session);

        // Build attach flags safely according to detected tmux capabilities.
        let mut flags = Vec::new();
        if capabilities.supports_ignore_size {
            flags.push("ignore-size");
        }
        if cfg.read_only {
            flags.push("read-only");
        }
        if !flags.is_empty() {
            proc_cmd.arg("-f").arg(flags.join(","));
        }

        proc_cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);

        let mut child = proc_cmd
            .spawn()
            .map_err(|e| CoreError::Transport(format!("failed to spawn tmux -C: {e}")))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| CoreError::Transport("tmux -C stdin missing".to_owned()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CoreError::Transport("tmux -C stdout missing".to_owned()))?;

        let (cmd_tx, mut cmd_rx) = mpsc::channel::<PendingCommand>(256);
        let (events_tx, _) = broadcast::channel::<Notification>(cfg.event_buffer.max(64));
        let (reply_queue_tx, mut reply_queue_rx) =
            mpsc::channel::<(String, Instant, oneshot::Sender<Result<CommandReply, CoreError>>)>(256);
        let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);
        let paused_panes = Arc::new(Mutex::new(HashMap::new()));

        let trace_w = trace.clone();
        let writer_task = tokio::spawn(async move {
            let mut stdin = stdin;
            loop {
                tokio::select! {
                    maybe_cmd = cmd_rx.recv() => {
                        let Some(pending) = maybe_cmd else {
                            break;
                        };
                        let wire = format!("{}\n", pending.line);
                        if let Err(e) = stdin.write_all(wire.as_bytes()).await {
                            let _ = pending.tx.send(Err(CoreError::Disconnected(e.to_string())));
                            break;
                        }
                        if let Err(e) = stdin.flush().await {
                            let _ = pending.tx.send(Err(CoreError::Disconnected(e.to_string())));
                            break;
                        }
                        if reply_queue_tx.send((pending.line, pending.sent_at, pending.tx)).await.is_err() {
                            break;
                        }
                    }
                    _ = shutdown_rx.recv() => {
                        // In control mode, an empty line detaches cleanly without killing sessions.
                        let _ = stdin.write_all(b"\n").await;
                        let _ = stdin.flush().await;
                        break;
                    }
                }
            }
            trace_w.record("control_writer_exit", None, serde_json::json!({}));
        });

        let events_tx_r = events_tx.clone();
        let trace_r = trace.clone();
        let paused_r = Arc::clone(&paused_panes);
        let reader_task = tokio::spawn(async move {
            let mut reader = BufReader::with_capacity(64 * 1024, stdout);
            let mut decoder = FrameDecoder::new();
            let mut line_buf: Vec<u8> = Vec::with_capacity(4096);
            let mut first_block_consumed = false;

            loop {
                line_buf.clear();
                match reader.read_until(b'\n', &mut line_buf).await {
                    Ok(0) => break,
                    Ok(_) => {
                        // Guard frame decoding against unexpected panics.
                        let decode_res = catch_unwind(AssertUnwindSafe(|| decoder.feed_line(&line_buf)));
                        let frame_opt = match decode_res {
                            Ok(f) => f,
                            Err(payload) => {
                                let msg = panic_message(payload);
                                trace_r.record_panic("control_decoder", &msg);
                                warn!(panic = %msg, "contained panic in control-mode decoder");
                                None
                            }
                        };

                        let Some(frame) = frame_opt else {
                            continue;
                        };

                        match frame {
                            ControlFrame::Reply(reply) => {
                                // tmux emits an initial empty %begin/%end block (flags=0) for the
                                // attach-session itself before any client-sent commands (flags=1).
                                if !first_block_consumed {
                                    first_block_consumed = true;
                                    if reply.header.flags == 0 {
                                        continue;
                                    }
                                }
                                if let Some((cmd_line, sent_at, tx)) = reply_queue_rx.recv().await {
                                    let latency_us = u64::try_from(sent_at.elapsed().as_micros()).unwrap_or(u64::MAX);
                                    trace_r.record(
                                        "cmd_reply",
                                        None,
                                        serde_json::json!({
                                            "ok": reply.ok,
                                            "latency_us": latency_us,
                                            "cmd_len": cmd_line.len(),
                                        }),
                                    );
                                    let _ = tx.send(Ok(reply));
                                }
                            }
                            ControlFrame::Notification(notif) => {
                                match &notif {
                                    Notification::Pause { pane_id } => {
                                        let mut g = paused_r.lock().unwrap_or_else(|e| e.into_inner());
                                        g.insert(pane_id.clone(), Instant::now());
                                        trace_r.record("flow_pause", Some(pane_id), serde_json::json!({}));
                                    }
                                    Notification::Continue { pane_id } => {
                                        let mut g = paused_r.lock().unwrap_or_else(|e| e.into_inner());
                                        g.remove(pane_id);
                                        trace_r.record("flow_resume", Some(pane_id), serde_json::json!({}));
                                    }
                                    Notification::Exit { reason } => {
                                        trace_r.record("control_exit", None, serde_json::json!({"reason": reason}));
                                        let _ = events_tx_r.send(notif);
                                        break;
                                    }
                                    _ => {}
                                }
                                let _ = events_tx_r.send(notif);
                            }
                        }
                    }
                    Err(e) => {
                        trace_r.record("control_read_error", None, serde_json::json!({"error": e.to_string()}));
                        break;
                    }
                }
            }

            // Fail any remaining waiters cleanly.
            while let Ok((_, _, tx)) = reply_queue_rx.try_recv() {
                let _ = tx.send(Err(CoreError::Disconnected("control-mode EOF".to_owned())));
            }
            let _ = child.wait().await;
            debug!("tmux -C reader task exited cleanly");
        });

        // Monitor writer & reader panics without taking down the process.
        let trace_m = trace.clone();
        tokio::spawn(async move {
            if let Err(e) = writer_task.await
                && e.is_panic()
            {
                trace_m.record_panic("control_writer_task", &e.to_string());
            }
            if let Err(e) = reader_task.await
                && e.is_panic()
            {
                trace_m.record_panic("control_reader_task", &e.to_string());
            }
        });

        let client = Self {
            cmd_tx,
            events_tx,
            version,
            capabilities,
            session_name: cfg.session,
            paused_panes,
            trace,
            shutdown_tx,
        };

        // Enable flow control & format subscriptions when supported (tmux 3.2+).
        if capabilities.supports_flow_control && cfg.pause_after_ms > 0 {
            let flag = format!("pause-after={}", cfg.pause_after_ms);
            let _ = client.execute_raw(&build_refresh_flags(&flag)).await;
        }
        if capabilities.supports_format_subscriptions {
            let _ = client
                .execute_raw(&build_subscription(
                    "mp_cmd",
                    "%*",
                    "#{pane_current_command}|#{pane_dead}|#{pane_current_path}",
                ))
                .await;
        }

        // Verify connectivity with a lightweight format ping.
        let _ = client.execute_raw("display-message -p ok").await?;

        Ok(client)
    }

    /// Detected tmux version.
    #[must_use]
    pub const fn version(&self) -> TmuxVersion {
        self.version
    }

    /// Capability flags derived from tmux version.
    #[must_use]
    pub const fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    /// Attached session name.
    #[must_use]
    pub fn session_name(&self) -> &str {
        &self.session_name
    }

    /// Subscribe to asynchronous control-mode notifications (`%output`, `%pause`, etc.).
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Notification> {
        self.events_tx.subscribe()
    }

    /// Send a raw command line over `tmux -C` and wait for its `%begin`/`%end` reply.
    pub async fn execute_raw(&self, command_line: &str) -> Result<String, CoreError> {
        let reply = self.execute_reply(command_line).await?;
        if reply.ok {
            Ok(reply.text())
        } else {
            Err(CoreError::TmuxError(reply.text()))
        }
    }

    /// Send a raw command line and return the full [`CommandReply`].
    pub async fn execute_reply(&self, command_line: &str) -> Result<CommandReply, CoreError> {
        let (tx, rx) = oneshot::channel();
        let pending = PendingCommand {
            line: command_line.to_owned(),
            tx,
            sent_at: Instant::now(),
        };
        self.cmd_tx
            .send(pending)
            .await
            .map_err(|_| CoreError::Disconnected("control-mode writer closed".to_owned()))?;

        tokio::time::timeout(Duration::from_secs(30), rx)
            .await
            .map_err(|_| CoreError::Timeout {
                timeout_ms: 30_000,
                detail: format!("tmux command reply timed out: {command_line}"),
            })?
            .map_err(|_| CoreError::Disconnected("control-mode reply channel dropped".to_owned()))?
    }

    /// Resume a flow-controlled paused pane after resyncing with `capture-pane`.
    pub async fn resync_and_continue(&self, pane_id: &str) -> Result<String, CoreError> {
        let snap = self
            .execute_raw(&build_capture_pane(pane_id, Some(-2000), None, true, false))
            .await?;
        let _ = self
            .execute_raw(&build_pane_flow_action(pane_id, "continue"))
            .await;
        self.trace.record(
            "flow_resync",
            Some(pane_id),
            serde_json::json!({ "bytes": snap.len() }),
        );
        Ok(snap)
    }

    /// True if a pane is currently paused by tmux flow control.
    #[must_use]
    pub fn is_pane_paused(&self, pane_id: &str) -> bool {
        let g = self.paused_panes.lock().unwrap_or_else(|e| e.into_inner());
        g.contains_key(pane_id)
    }

    /// Detach cleanly without killing any tmux sessions or panes.
    pub async fn detach(&self) {
        let _ = self.shutdown_tx.send(()).await;
    }
}

/// Probe `tmux -V` on the host.
pub async fn probe_tmux_version(socket: &TmuxSocket) -> Result<TmuxVersion, CoreError> {
    let mut cmd = Command::new("tmux");
    let _ = socket;
    cmd.arg("-V");
    let out = cmd
        .output()
        .await
        .map_err(|e| CoreError::Transport(format!("failed to run tmux -V: {e}")))?;
    if !out.status.success() {
        return Err(CoreError::Transport(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    TmuxVersion::parse(&raw).map_err(|e| CoreError::Transport(e.to_string()))
}

async fn ensure_session_exists(socket: &TmuxSocket, session: &str) -> Result<(), CoreError> {
    let mut has = Command::new("tmux");
    socket.apply_to(&mut has);
    has.arg("has-session").arg("-t").arg(session);
    has.stdout(Stdio::null()).stderr(Stdio::null());
    if let Ok(status) = has.status().await
        && status.success()
    {
        return Ok(());
    }

    let mut new_s = Command::new("tmux");
    socket.apply_to(&mut new_s);
    new_s
        .arg("new-session")
        .arg("-d")
        .arg("-s")
        .arg(session)
        .arg("-x")
        .arg("120")
        .arg("-y")
        .arg("36");
    let out = new_s
        .output()
        .await
        .map_err(|e| CoreError::Transport(format!("failed to create session '{session}': {e}")))?;
    if !out.status.success() {
        // Race condition: another client may have created it between has-session and new-session.
        let mut recheck = Command::new("tmux");
        socket.apply_to(&mut recheck);
        recheck.arg("has-session").arg("-t").arg(session);
        recheck.stdout(Stdio::null()).stderr(Stdio::null());
        if let Ok(st) = recheck.status().await
            && st.success()
        {
            return Ok(());
        }
        return Err(CoreError::Transport(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ));
    }
    Ok(())
}

/// Extract a readable message from a caught panic payload.
pub fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}
