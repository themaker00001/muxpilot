//! Unified error types for `muxpilot-core`.

use thiserror::Error;

/// Errors returned by the `muxpilot` core engine.
#[derive(Debug, Error)]
pub enum CoreError {
    /// Failed to spawn or communicate with the `tmux` control-mode client.
    #[error("tmux transport error: {0}")]
    Transport(String),

    /// `tmux` returned an `%error` reply block.
    #[error("tmux command failed: {0}")]
    TmuxError(String),

    /// The control-mode connection exited unexpectedly.
    #[error("tmux control mode disconnected: {0}")]
    Disconnected(String),

    /// A requested slot or pane does not exist.
    #[error("pane or slot not found: {0}")]
    NotFound(String),

    /// Ownership or policy guard refused the operation.
    #[error("policy refused: {0}")]
    PolicyRefused(String),

    /// The pane is busy running another command or tool call.
    #[error("slot busy: {0}")]
    Busy(String),

    /// Timed out waiting for readiness, command completion, or a watch pattern.
    #[error("timeout after {timeout_ms}ms: {detail}")]
    Timeout { timeout_ms: u64, detail: String },

    /// Approval-digest send lock rejected the response because the screen changed.
    #[error("approval digest mismatch: screen changed since inspect (expected {expected}, actual {actual})")]
    ApprovalDigestMismatch { expected: String, actual: String },

    /// Plugin supervisor or RPC error.
    #[error("plugin error: {0}")]
    Plugin(String),

    /// Panic caught and contained at an actor boundary.
    #[error("contained panic in {component}: {message}")]
    PanicContained { component: String, message: String },

    /// Underlying I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization/deserialization error.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// Invalid input parameter.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
}
