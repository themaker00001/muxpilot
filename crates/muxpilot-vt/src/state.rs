//! Semantic pane state classification and SHA-256 screen digests for safe approvals.

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

/// OSC 133 shell-integration state tracked per pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Osc133State {
    /// No OSC 133 markers observed yet.
    #[default]
    Unknown,
    /// Shell emitted `OSC 133 ; A` (prompt drawn).
    Prompt,
    /// Shell emitted `OSC 133 ; B` (command line ready / editing).
    Input,
    /// Shell emitted `OSC 133 ; C` (command executing).
    Running,
    /// Shell emitted `OSC 133 ; D ; <code>` (command finished).
    Finished,
}

/// High-level semantic state of a tmux pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PaneSemanticState {
    /// Shell appears idle at a prompt and ready for input.
    IdleShell,
    /// A foreground command is actively running.
    Running,
    /// A program is waiting for interactive user input (password, REPL, `[y/N]`).
    WaitingForInput {
        /// Short explanation (e.g. `"password_prompt"`, `"repl"`, `"yes_no"`).
        reason: String,
    },
    /// A coding-agent or destructive confirmation prompt is awaiting explicit approval.
    PermissionPrompt {
        /// SHA-256 hex digest of the visible screen snapshot (send-lock anchor).
        digest: String,
        /// Short summary line extracted from the prompt.
        summary: String,
    },
    /// Pane is running a full-screen alternate-buffer TUI (`vim`, `htop`, `less`, etc.).
    AlternateScreenTui,
    /// Pane process has exited.
    Dead,
    /// Insufficient signal to classify confidently.
    Unknown,
}

/// Kernel/OS-level inputs passed from `PlatformProbe` into state classification.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StateSignals<'a> {
    /// True if tmux reports `pane_dead == 1`.
    pub is_dead: bool,
    /// True if VT parser observed active alternate-screen buffer (`?1049h` / `?47h`).
    pub alternate_screen: bool,
    /// Foreground process name from tmux/kernel (e.g. `zsh`, `python3`, `vim`).
    pub foreground_cmd: Option<&'a str>,
    /// True when the foreground process is the pane's own login/interactive shell.
    pub foreground_is_shell: bool,
    /// True when kernel `termios` reports `ECHO` is disabled (classic password prompt).
    pub tty_echo_off: bool,
    /// True when kernel `termios` reports canonical line input (`ICANON`) is active.
    pub tty_canonical: bool,
    /// Latest OSC 133 state parsed from the byte stream.
    pub osc133_state: Osc133State,
    /// Visible screen text (tail lines).
    pub screen_tail: &'a str,
}

/// Compute lowercase hex SHA-256 digest of a screen snapshot.
#[must_use]
pub fn sha256_digest(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

static PERMISSION_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)(do you want to proceed\?|allow this action|approve\s*\?|confirm destructive|yes,\s*allow once)").ok()
});

static PASSWORD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)(password(?:\s+for\s+\S+)?\s*:|passphrase\s*:|enter\s+pin\s*:)").ok()
});

static YES_NO_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)(\[(?:y/n|yes/no)\]\s*:?\s*$|\((?:y/n|yes/no)\)\s*:?\s*$|continue\?\s*$)").ok()
});

static REPL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?:^|\n)(?:>>>\s*|\.\.\.\s*|irb\([^)]*\):\d+:\d+>\s*|node>\s*|sqlite>\s*|psql\s*.*=>\s*|In \[\d+\]:\s*)$").ok()
});

/// Classify the semantic state of a pane using OS, VT, OSC 133, and tail-text signals.
#[must_use]
pub fn classify_pane(sig: &StateSignals<'_>) -> PaneSemanticState {
    if sig.is_dead {
        return PaneSemanticState::Dead;
    }

    if sig.alternate_screen {
        return PaneSemanticState::AlternateScreenTui;
    }

    let tail_trimmed = sig.screen_tail.trim_end();
    let last_line = tail_trimmed.lines().last().unwrap_or("");

    // Permission / approval prompts take priority so callers lock on digest.
    if let Some(re) = PERMISSION_RE.as_ref()
        && let Some(m) = re.find(tail_trimmed)
    {
        return PaneSemanticState::PermissionPrompt {
            digest: sha256_digest(sig.screen_tail),
            summary: m.as_str().trim().to_owned(),
        };
    }

    // Kernel-level ECHO off while a non-shell process runs is a strong password signal.
    if !sig.foreground_is_shell && sig.tty_echo_off && sig.tty_canonical {
        return PaneSemanticState::WaitingForInput {
            reason: "password_or_secret_prompt".to_owned(),
        };
    }

    if let Some(re) = PASSWORD_RE.as_ref()
        && re.is_match(last_line)
    {
        return PaneSemanticState::WaitingForInput {
            reason: "password_prompt".to_owned(),
        };
    }

    if let Some(re) = YES_NO_RE.as_ref()
        && re.is_match(last_line)
    {
        return PaneSemanticState::WaitingForInput {
            reason: "yes_no_prompt".to_owned(),
        };
    }

    if !sig.foreground_is_shell
        && let Some(re) = REPL_RE.as_ref()
        && re.is_match(tail_trimmed)
    {
        return PaneSemanticState::WaitingForInput {
            reason: "repl_prompt".to_owned(),
        };
    }

    match sig.osc133_state {
        Osc133State::Prompt | Osc133State::Input | Osc133State::Finished
            if sig.foreground_is_shell =>
        {
            return PaneSemanticState::IdleShell;
        }
        Osc133State::Running => {
            return PaneSemanticState::Running;
        }
        _ => {}
    }

    if sig.foreground_is_shell {
        return PaneSemanticState::IdleShell;
    }

    if sig.foreground_cmd.is_some() {
        return PaneSemanticState::Running;
    }

    PaneSemanticState::Unknown
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn classifies_core_states_accurately() {
        let dead = classify_pane(&StateSignals {
            is_dead: true,
            ..Default::default()
        });
        assert_eq!(dead, PaneSemanticState::Dead);

        let tui = classify_pane(&StateSignals {
            alternate_screen: true,
            ..Default::default()
        });
        assert_eq!(tui, PaneSemanticState::AlternateScreenTui);

        let pw = classify_pane(&StateSignals {
            foreground_is_shell: false,
            tty_echo_off: true,
            tty_canonical: true,
            screen_tail: "sudo: ",
            ..Default::default()
        });
        assert!(matches!(pw, PaneSemanticState::WaitingForInput { .. }));

        let prompt = classify_pane(&StateSignals {
            screen_tail: "rm -rf /tmp/x\nDo you want to proceed?",
            ..Default::default()
        });
        assert!(matches!(prompt, PaneSemanticState::PermissionPrompt { .. }));

        let idle = classify_pane(&StateSignals {
            foreground_is_shell: true,
            osc133_state: Osc133State::Prompt,
            ..Default::default()
        });
        assert_eq!(idle, PaneSemanticState::IdleShell);
    }
}
