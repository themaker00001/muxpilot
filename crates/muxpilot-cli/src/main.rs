//! `muxpilot` CLI, MCP stdio server, and live `tmux` benchmark suite.

use clap::{Parser, Subcommand};
use muxpilot_core::{
    EngineConfig, ExecRequest, MuxPilotEngine, OpenSlotRequest, PluginSpec, SshTarget, TmuxSocket,
    WebConfig, serve_web,
};
use muxpilot_mcp::{McpOptions, serve_stdio};
use muxpilot_vt::{fold_lines, redact_secrets};
use serde_json::json;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;

#[derive(Debug, Parser)]
#[command(name = "muxpilot", version, about = "Native tmux -C agent engine (Rust core + Python plugins)")]
struct Cli {
    /// Target tmux session name.
    #[arg(long, default_value = "muxpilot", global = true)]
    session: String,

    /// Explicit tmux socket path (`tmux -S <path>`).
    #[arg(long, global = true)]
    socket_path: Option<PathBuf>,

    /// Named tmux socket (`tmux -L <name>`).
    #[arg(long, global = true)]
    socket_name: Option<String>,

    /// Remote SSH target using `ControlMaster` multiplexing (e.g. `user@host` or Termux `u0_a123@phone`).
    #[arg(long, global = true)]
    ssh_host: Option<String>,

    /// Extra SSH option argument (repeatable, e.g. `--ssh-opt=-p --ssh-opt=8022`).
    #[arg(long = "ssh-opt", global = true)]
    ssh_opts: Vec<String>,

    /// Attach read-only (`-f read-only`).
    #[arg(long, global = true)]
    read_only: bool,

    /// Allow direct native tmux IDs (`%pane`) in addition to slots.
    #[arg(long, global = true)]
    allow_native_ids: bool,

    /// Optional Unix socket path for out-of-process Python plugins.
    #[arg(long, global = true)]
    plugin_socket: Option<PathBuf>,

    /// Print trace logs to stderr.
    #[arg(long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    cmd: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run as an MCP stdio JSON-RPC 2.0 server.
    Mcp {
        /// Expose opt-in advanced tools (`tmux_raw`, `plugin_call`).
        #[arg(long)]
        advanced: bool,
        /// Optional Python plugin scripts to launch automatically (`name:path`).
        #[arg(long = "plugin")]
        plugins: Vec<String>,
    },
    /// Run the responsive HTTP tablet companion UI & REST API bridge.
    Web {
        /// Listen address (defaults to loopback for safety).
        #[arg(long, default_value = "127.0.0.1:7878")]
        bind: SocketAddr,
        /// Optional bearer token protecting `/api/*` endpoints (falls back to `MUXPILOT_WEB_TOKEN`).
        #[arg(long)]
        token: Option<String>,
    },
    /// Show muxpilot version, tmux version, and detected capabilities.
    Info,
    /// Open a slot and execute a command with 5-layer completion.
    Exec {
        /// Slot number (default 1).
        #[arg(long, default_value_t = 1)]
        slot: u32,
        /// Timeout in milliseconds.
        #[arg(long, default_value_t = 60_000)]
        timeout_ms: u64,
        /// Disable token folding.
        #[arg(long)]
        raw: bool,
        /// Disable secret redaction.
        #[arg(long)]
        no_redact: bool,
        /// Command string to run.
        command: String,
    },
    /// List panes in the attached tmux session.
    Panes,
    /// Inspect semantic + kernel TTY state for a pane.
    State {
        /// Slot number (default 1).
        #[arg(long, default_value_t = 1)]
        slot: u32,
    },
    /// Run the reproducible live tmux benchmark and torture suite.
    Bench {
        /// Number of iterations for control-mode vs oneshot latency measurement.
        #[arg(long, default_value_t = 200)]
        iters: usize,
        /// Optional path to write JSON benchmark results.
        #[arg(long)]
        json_out: Option<PathBuf>,
    },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let filter = if cli.verbose { "debug" } else { "warn" };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .without_time()
        .init();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async_main(cli))
}

async fn async_main(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    let ssh = cli.ssh_host.map(|host| SshTarget {
        host,
        options: cli.ssh_opts,
        control_dir: None,
    });
    let base_cfg = EngineConfig {
        socket: TmuxSocket {
            socket_path: cli.socket_path,
            socket_name: cli.socket_name,
            ssh,
        },
        session: cli.session,
        read_only: cli.read_only,
        allow_native_ids: cli.allow_native_ids,
        plugin_socket: cli.plugin_socket,
        ..EngineConfig::default()
    };

    match cli.cmd {
        Commands::Bench { iters, json_out } => {
            run_benchmarks(iters, json_out).await?;
        }
        Commands::Web { bind, token } => {
            let token = token.or_else(|| std::env::var("MUXPILOT_WEB_TOKEN").ok().filter(|s| !s.is_empty()));
            let engine = MuxPilotEngine::start(base_cfg).await?;
            println!("muxpilot tablet companion listening on http://{bind}");
            let res = serve_web(engine.clone(), WebConfig { bind, token }).await;
            engine.shutdown().await;
            res?;
        }
        Commands::Mcp { advanced, plugins } => {
            let engine = MuxPilotEngine::start(base_cfg).await?;
            for entry in plugins {
                if let Some((name, script)) = entry.split_once(':') {
                    engine
                        .spawn_plugin(PluginSpec {
                            name: name.to_owned(),
                            command: "python3".to_owned(),
                            args: vec![script.to_owned()],
                            max_restarts: 3,
                        })
                        .await?;
                }
            }
            let res = serve_stdio(
                engine.clone(),
                McpOptions {
                    enable_advanced: advanced,
                },
            )
            .await;
            engine.shutdown().await;
            res?;
        }
        Commands::Info => {
            let engine = MuxPilotEngine::start(base_cfg).await?;
            let info = engine.server_info().await;
            println!("{}", serde_json::to_string_pretty(&info)?);
            engine.shutdown().await;
        }
        Commands::Panes => {
            let engine = MuxPilotEngine::start(base_cfg).await?;
            let panes = engine.list_panes().await?;
            println!("{}", serde_json::to_string_pretty(&panes)?);
            engine.shutdown().await;
        }
        Commands::Exec {
            slot,
            timeout_ms,
            raw,
            no_redact,
            command,
        } => {
            let engine = MuxPilotEngine::start(base_cfg).await?;
            let result = engine
                .exec(ExecRequest {
                    slot: Some(slot),
                    pane_id: None,
                    command,
                    timeout_ms: Some(timeout_ms),
                    until_pattern: None,
                    quiescence_ms: None,
                    fold: Some(!raw),
                    redact: Some(!no_redact),
                })
                .await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            engine.shutdown().await;
        }
        Commands::State { slot } => {
            let engine = MuxPilotEngine::start(base_cfg).await?;
            let _ = engine
                .open_slot(OpenSlotRequest {
                    slot: Some(slot),
                    ..Default::default()
                })
                .await?;
            let st = engine.pane_state(Some(slot), None).await?;
            println!("{}", serde_json::to_string_pretty(&st)?);
            engine.shutdown().await;
        }
    }

    Ok(())
}

async fn run_benchmarks(iters: usize, json_out: Option<PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let sock_path = dir.path().join("bench.sock");
    let session = "mp-bench".to_owned();

    let cfg = EngineConfig {
        socket: TmuxSocket {
            socket_path: Some(sock_path.clone()),
            socket_name: None,
            ssh: None,
        },
        session: session.clone(),
        ..EngineConfig::default()
    };

    let engine = MuxPilotEngine::start(cfg).await?;
    let info = engine.server_info().await;

    // 1. Control-mode (-C) latency.
    let mut cm_us = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let _ = engine.control().execute_raw("display-message -p ok").await?;
        cm_us.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX));
    }
    cm_us.sort_unstable();

    // 2. Oneshot subprocess latency against the exact same tmux server.
    let mut os_us = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let status = Command::new("tmux")
            .arg("-S")
            .arg(&sock_path)
            .arg("display-message")
            .arg("-p")
            .arg("ok")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await?;
        if !status.success() {
            return Err("oneshot tmux command failed".into());
        }
        os_us.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX));
    }
    os_us.sort_unstable();

    let cm_p50 = percentile(&cm_us, 50);
    let cm_p95 = percentile(&cm_us, 95);
    let cm_p99 = percentile(&cm_us, 99);
    let os_p50 = percentile(&os_us, 50);
    let os_p95 = percentile(&os_us, 95);
    let os_p99 = percentile(&os_us, 99);
    let speedup_p50 = if cm_p50 > 0 { os_p50 as f64 / cm_p50 as f64 } else { 0.0 };

    // 3. Token-folding benchmark on realistic noisy cargo/test output (300 passing + 1 failing).
    let mut noisy = Vec::new();
    for i in 0..150 {
        noisy.push(format!("test core::suite_a::test_case_{i:03} ... ok"));
    }
    noisy.push("test core::suite_b::regression_check ... FAILED".to_owned());
    noisy.push("thread 'core::suite_b::regression_check' panicked at src/lib.rs:42:5:".to_owned());
    noisy.push("assertion `left == right` failed: expected 200, got 500".to_owned());
    for i in 150..300 {
        noisy.push(format!("test core::suite_c::test_case_{i:03} ... ok"));
    }
    noisy.push("test result: FAILED. 300 passed; 1 failed; 0 ignored".to_owned());
    let folded = fold_lines(&noisy);
    let kept_failure = folded.text.contains("FAILED")
        && folded.text.contains("assertion `left == right` failed");

    // 4. Secret redaction verification.
    let sample_aws = format!("{}{}", "AKIA", "IOSFODNN7EXAMPLE");
    let sample_gh = format!("{}{}", "ghp_", "b".repeat(36));
    let secret_blob = format!(
        "AWS_ACCESS_KEY={sample_aws}\nTOKEN={sample_gh}\nDB=postgres://u:superSecretPw@host/db\nOK=visible"
    );
    let scrubbed = redact_secrets(&secret_blob);
    let secrets_hidden = !scrubbed.text.contains(&sample_aws)
        && !scrubbed.text.contains(&sample_gh)
        && !scrubbed.text.contains("superSecretPw")
        && scrubbed.text.contains("OK=visible");

    // 5. Flood & responsiveness test (100k lines burst inside isolated slot).
    let flood_start = Instant::now();
    let flood_res = engine
        .exec(ExecRequest {
            slot: Some(1),
            pane_id: None,
            command: "seq 1 50000 | sed 's/^/flood-output-line-/'".to_owned(),
            timeout_ms: Some(15_000),
            until_pattern: None,
            quiescence_ms: Some(500),
            fold: Some(true),
            redact: Some(true),
        })
        .await?;
    let ping_after_flood_us = {
        let t0 = Instant::now();
        let _ = engine.control().execute_raw("display-message -p ok").await?;
        u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX)
    };
    let flood_ms = u64::try_from(flood_start.elapsed().as_millis()).unwrap_or(u64::MAX);

    let report = json!({
        "tmux_version": info.tmux_version,
        "iterations": iters,
        "latency_us": {
            "control_mode": { "p50": cm_p50, "p95": cm_p95, "p99": cm_p99 },
            "oneshot_cli":  { "p50": os_p50, "p95": os_p95, "p99": os_p99 },
            "speedup_p50_x": (speedup_p50 * 100.0).round() / 100.0,
        },
        "token_folding": {
            "raw_bytes": folded.stats.raw_bytes,
            "folded_bytes": folded.stats.folded_bytes,
            "approx_raw_tokens": folded.stats.approx_raw_tokens,
            "approx_folded_tokens": folded.stats.approx_folded_tokens,
            "reduction_ratio_x": (folded.stats.reduction_ratio * 100.0).round() / 100.0,
            "failure_preserved": kept_failure,
        },
        "secret_redaction": {
            "matches_redacted": scrubbed.count,
            "all_secrets_hidden": secrets_hidden,
        },
        "flood_resilience": {
            "lines_generated": 50_000,
            "elapsed_ms": flood_ms,
            "completed_by": flood_res.completed_by,
            "exit_code": flood_res.exit_code,
            "retained_lines_bounded": flood_res.read.retained_lines,
            "ping_after_flood_us": ping_after_flood_us,
        },
        "contained_panics": engine.trace_tail(500).iter().filter(|e| e.kind == "panic_recovered").count(),
    });

    if let Some(ref out_path) = json_out {
        std::fs::write(out_path, serde_json::to_string_pretty(&report)?)?;
    }

    println!("## muxpilot live benchmark (tmux {})", info.tmux_version);
    println!();
    println!("| Metric | Value |");
    println!("|---|---|");
    println!(
        "| `tmux -C` latency (p50 / p95 / p99) | {} us / {} us / {} us |",
        cm_p50, cm_p95, cm_p99
    );
    println!(
        "| Oneshot CLI latency (p50 / p95 / p99) | {} us / {} us / {} us |",
        os_p50, os_p95, os_p99
    );
    println!("| Control-mode speedup (p50) | **{speedup_p50:.2}x** |");
    println!(
        "| Token folding (300 pass + 1 fail) | {} → {} approx tokens (**{:.2}x** smaller, failure preserved: {kept_failure}) |",
        folded.stats.approx_raw_tokens, folded.stats.approx_folded_tokens, folded.stats.reduction_ratio
    );
    println!(
        "| Secret redaction | {} masked, all hidden: {secrets_hidden} |",
        scrubbed.count
    );
    println!(
        "| 50k-line flood test | {}ms, bounded at {} lines, post-flood ping {} us, completed_by `{}` (exit {:?}) |",
        flood_ms,
        flood_res.read.retained_lines,
        ping_after_flood_us,
        flood_res.completed_by,
        flood_res.exit_code
    );

    // Tear down our isolated benchmark tmux server cleanly.
    engine.shutdown().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let _ = Command::new("tmux")
        .arg("-S")
        .arg(&sock_path)
        .arg("kill-server")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;

    Ok(())
}

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = sorted.len().saturating_sub(1).saturating_mul(pct) / 100;
    sorted.get(idx).copied().unwrap_or(0)
}
