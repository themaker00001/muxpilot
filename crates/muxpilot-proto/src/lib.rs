//! Pure, zero-panic `tmux` control-mode (`-C`) wire protocol crate.
//!
//! Provides version/capability probing, octal unescaping, safe command quoting,
//! version-aware command rewriting, and a stateful streaming frame decoder.

pub mod command;
pub mod escape;
pub mod parser;
pub mod version;

pub use parser::{BlockHeader, CommandReply, ControlFrame, FrameDecoder, Notification};
pub use version::{Capabilities, TmuxVersion, VersionError};
