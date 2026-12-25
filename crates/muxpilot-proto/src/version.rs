//! `tmux` version parsing and capability probing.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Error returned when parsing a `tmux -V` string fails.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum VersionError {
    /// The input did not contain a recognizable major.minor version.
    #[error("unrecognized tmux version string: {0}")]
    InvalidFormat(String),
}

/// Parsed `tmux` version (e.g. `tmux 3.4`, `tmux 3.5a`, `tmux 3.8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TmuxVersion {
    /// Major release number.
    pub major: u32,
    /// Minor release number.
    pub minor: u32,
    /// Optional patch letter (e.g. `Some('a')` for `3.5a`).
    pub patch: Option<char>,
}

impl TmuxVersion {
    /// Construct a version explicitly.
    #[must_use]
    pub const fn new(major: u32, minor: u32, patch: Option<char>) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Parse strings like `"tmux 3.4"`, `"tmux 3.5a"`, `"tmux next-3.9"`, `"3.8"`.
    pub fn parse(raw: &str) -> Result<Self, VersionError> {
        let trimmed = raw.trim();
        let token = trimmed
            .split_whitespace()
            .find(|part| {
                let s = part.strip_prefix("next-").unwrap_or(part);
                s.chars().next().is_some_and(|c| c.is_ascii_digit()) && s.contains('.')
            })
            .ok_or_else(|| VersionError::InvalidFormat(trimmed.to_owned()))?;

        let cleaned = token.strip_prefix("next-").unwrap_or(token);
        let (maj_str, rest) = cleaned
            .split_once('.')
            .ok_or_else(|| VersionError::InvalidFormat(trimmed.to_owned()))?;

        let major = maj_str
            .parse::<u32>()
            .map_err(|_| VersionError::InvalidFormat(trimmed.to_owned()))?;

        let mut digits = String::new();
        let mut patch = None;
        for ch in rest.chars() {
            if ch.is_ascii_digit() && patch.is_none() {
                digits.push(ch);
            } else if ch.is_ascii_alphabetic() && patch.is_none() {
                patch = Some(ch.to_ascii_lowercase());
                break;
            } else {
                break;
            }
        }

        let minor = digits
            .parse::<u32>()
            .map_err(|_| VersionError::InvalidFormat(trimmed.to_owned()))?;

        Ok(Self {
            major,
            minor,
            patch,
        })
    }

    /// Compare `(major, minor)` at least `(req_maj, req_min)`.
    #[must_use]
    pub const fn at_least(&self, req_maj: u32, req_min: u32) -> bool {
        self.major > req_maj || (self.major == req_maj && self.minor >= req_min)
    }

    /// Compute the feature/workaround matrix for this tmux version.
    #[must_use]
    pub const fn capabilities(&self) -> Capabilities {
        let is_35a = self.major == 3 && self.minor == 5 && matches!(self.patch, Some('a'));
        Capabilities {
            supports_control_mode: self.at_least(1, 8),
            supports_ignore_size: self.at_least(3, 1),
            supports_flow_control: self.at_least(3, 2),
            supports_extended_output: self.at_least(3, 2),
            supports_format_subscriptions: self.at_least(3, 2),
            supports_native_events: self.at_least(3, 8),
            supports_floating_panes: self.at_least(3, 7),
            rewrite_neww_as_split_break: is_35a,
            forbid_external_subprocesses_while_attached: is_35a,
        }
    }
}

impl std::fmt::Display for TmuxVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)?;
        if let Some(p) = self.patch {
            write!(f, "{p}")?;
        }
        Ok(())
    }
}

/// Version-derived tmux protocol capabilities and crash workarounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// `tmux -C` control mode supported (`>= 1.8`).
    pub supports_control_mode: bool,
    /// `attach -f ignore-size` supported (`>= 3.1`).
    pub supports_ignore_size: bool,
    /// `refresh-client -f pause-after` and `%pause`/`%continue` (`>= 3.2`).
    pub supports_flow_control: bool,
    /// `%extended-output` notifications (`>= 3.2`).
    pub supports_extended_output: bool,
    /// `refresh-client -B` format subscriptions (`>= 3.2`).
    pub supports_format_subscriptions: bool,
    /// Built-in monitors (`set-hook -B`), `wait-for -E`, native OSC 133 hooks (`>= 3.8`).
    pub supports_native_events: bool,
    /// Built-in floating panes (`>= 3.7`).
    pub supports_floating_panes: bool,
    /// Known `tmux 3.5a` control-mode crash on `new-window` — rewrite to `splitw ; breakp`.
    pub rewrite_neww_as_split_break: bool,
    /// Known `tmux 3.5a` crash when mixing external subprocesses while control mode is attached.
    pub forbid_external_subprocesses_while_attached: bool,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_version_strings() {
        assert_eq!(TmuxVersion::parse("tmux 3.4").unwrap(), TmuxVersion::new(3, 4, None));
        assert_eq!(
            TmuxVersion::parse("tmux 3.5a\n").unwrap(),
            TmuxVersion::new(3, 5, Some('a'))
        );
        assert_eq!(
            TmuxVersion::parse("tmux next-3.9").unwrap(),
            TmuxVersion::new(3, 9, None)
        );
        assert_eq!(TmuxVersion::parse("3.8a").unwrap(), TmuxVersion::new(3, 8, Some('a')));
        assert_eq!(TmuxVersion::parse("tmux 1.8").unwrap(), TmuxVersion::new(1, 8, None));
        assert!(TmuxVersion::parse("not tmux").is_err());
    }

    #[test]
    fn capability_matrix_matches_versions() {
        let v34 = TmuxVersion::parse("tmux 3.4").unwrap().capabilities();
        assert!(v34.supports_control_mode);
        assert!(v34.supports_flow_control);
        assert!(v34.supports_format_subscriptions);
        assert!(!v34.supports_native_events);
        assert!(!v34.rewrite_neww_as_split_break);

        let v35a = TmuxVersion::parse("tmux 3.5a").unwrap().capabilities();
        assert!(v35a.rewrite_neww_as_split_break);
        assert!(v35a.forbid_external_subprocesses_while_attached);

        let v38 = TmuxVersion::parse("tmux 3.8").unwrap().capabilities();
        assert!(v38.supports_native_events);
        assert!(v38.supports_floating_panes);
        assert!(!v38.rewrite_neww_as_split_break);
    }
}
