//! Bounded VT ring buffer, OSC 133 parser, semantic pane classifier,
//! token-budgeted output folder, and built-in secret redactor.

pub mod emulator;
pub mod fold;
pub mod redact;
pub mod state;

pub use emulator::{Osc133Event, PaneBuffer, ReadOptions, ReadResult, SeqLine};
pub use fold::{FoldStats, FoldedOutput, fold_lines};
pub use redact::{RedactionResult, redact_secrets};
pub use state::{Osc133State, PaneSemanticState, StateSignals, classify_pane, sha256_digest};
