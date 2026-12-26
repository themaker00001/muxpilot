//! Core engine for `muxpilot`: persistent `tmux -C` control mode, kernel PTY
//! readiness probing, slot ownership, OSC 133 shell integration, flight recorder,
//! and out-of-process Python plugin supervision.

pub mod config;
pub mod control;
pub mod engine;
pub mod error;
pub mod hooks;
pub mod platform;
pub mod plugins;
pub mod trace;
pub mod web;

pub use config::{
    McpClient, MuxPilotConfig, NamedTarget, default_config_path, load_config, register_mcp_entry,
};
pub use control::{ControlConfig, ControlModeClient, SshTarget, TmuxSocket, probe_tmux_version, quote_posix_arg};
pub use engine::{
    ApprovalDecision, ApprovalInspectResult, EngineConfig, ExecRequest, ExecResult, MuxPilotEngine,
    OpenSlotRequest, PaneInfo, PaneStateReport, ServerInfo, SlotInfo, SlotKind,
};
pub use error::CoreError;
pub use platform::{NativePlatformProbe, PlatformProbe, TtyProbe, is_shell_name};
pub use plugins::{PluginHost, PluginSpec, PluginStatus};
pub use trace::{FlightRecorder, TraceEvent};
pub use web::{WebConfig, serve_web};
