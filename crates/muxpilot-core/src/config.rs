//! Lightweight, zero-dependency configuration loader (`~/.config/muxpilot/config.toml`)
//! and safe MCP client self-registration helper.

use crate::control::SshTarget;
use crate::error::CoreError;
use crate::plugins::PluginSpec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Parsed `muxpilot` configuration file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MuxPilotConfig {
    /// Default tmux session name.
    pub session: Option<String>,
    /// Allow direct native tmux IDs (`%pane`).
    pub allow_native_ids: Option<bool>,
    /// Enable secret redaction by default.
    pub redact_default: Option<bool>,
    /// Enable token folding by default.
    pub fold_default: Option<bool>,
    /// Named remote SSH targets (`[targets.<name>]`).
    pub targets: HashMap<String, NamedTarget>,
    /// Optional plugins declared with `[[plugins]]`.
    pub plugins: Vec<PluginSpec>,
}

/// Named remote target entry under `[targets.<name>]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NamedTarget {
    /// SSH host (`user@host` or alias).
    pub host: String,
    /// Optional SSH extra options (comma or space separated in simple TOML arrays).
    pub ssh_options: Vec<String>,
    /// Optional remote session name override.
    pub session: Option<String>,
    /// Optional socket name (`tmux -L`).
    pub socket_name: Option<String>,
}

impl NamedTarget {
    /// Convert into a validated [`SshTarget`].
    pub fn to_ssh_target(&self) -> Result<SshTarget, CoreError> {
        let target = SshTarget {
            host: self.host.clone(),
            options: self.ssh_options.clone(),
            control_dir: None,
        };
        target.validate()?;
        Ok(target)
    }
}

/// Default config path (`$XDG_CONFIG_HOME/muxpilot/config.toml` or `~/.config/muxpilot/config.toml`).
#[must_use]
pub fn default_config_path() -> PathBuf {
    if let Some(override_p) = std::env::var_os("MUXPILOT_CONFIG") {
        return PathBuf::from(override_p);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("muxpilot").join("config.toml")
}

/// Load and parse a `muxpilot` TOML config file (returns default when missing).
pub fn load_config(path: &Path) -> Result<MuxPilotConfig, CoreError> {
    if !path.exists() {
        return Ok(MuxPilotConfig::default());
    }
    let content = std::fs::read_to_string(path)?;
    parse_config_toml(&content)
}

/// Parse a minimal, strict TOML subset covering `[defaults]`, `[targets.<name>]`, and `[[plugins]]`.
pub fn parse_config_toml(input: &str) -> Result<MuxPilotConfig, CoreError> {
    enum Section {
        Root,
        Defaults,
        Target(String),
        Plugin,
    }

    let mut cfg = MuxPilotConfig::default();
    let mut section = Section::Root;

    for (line_no, raw_line) in input.lines().enumerate() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[plugins]]" {
            cfg.plugins.push(PluginSpec {
                name: String::new(),
                command: "python3".to_owned(),
                args: Vec::new(),
                max_restarts: 3,
            });
            section = Section::Plugin;
            continue;
        }
        if let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let hdr = inner.trim();
            if hdr == "defaults" {
                section = Section::Defaults;
            } else if let Some(name) = hdr.strip_prefix("targets.") {
                let tname = name.trim().trim_matches('"').to_owned();
                if tname.is_empty() {
                    return Err(CoreError::InvalidArgument(format!(
                        "line {}: empty target name",
                        line_no.saturating_add(1)
                    )));
                }
                cfg.targets.entry(tname.clone()).or_default();
                section = Section::Target(tname);
            } else {
                return Err(CoreError::InvalidArgument(format!(
                    "line {}: unknown config section [{hdr}]",
                    line_no.saturating_add(1)
                )));
            }
            continue;
        }

        let Some((k_raw, v_raw)) = line.split_once('=') else {
            return Err(CoreError::InvalidArgument(format!(
                "line {}: expected key = value",
                line_no.saturating_add(1)
            )));
        };
        let key = k_raw.trim();
        let val = v_raw.trim();

        match &section {
            Section::Root | Section::Defaults => match key {
                "session" => cfg.session = Some(parse_str(val)),
                "allow_native_ids" => cfg.allow_native_ids = parse_bool(val),
                "redact_default" => cfg.redact_default = parse_bool(val),
                "fold_default" => cfg.fold_default = parse_bool(val),
                _ => {}
            },
            Section::Target(name) => {
                if let Some(t) = cfg.targets.get_mut(name) {
                    match key {
                        "host" => t.host = parse_str(val),
                        "session" => t.session = Some(parse_str(val)),
                        "socket_name" => t.socket_name = Some(parse_str(val)),
                        "ssh_options" => t.ssh_options = parse_str_array(val),
                        _ => {}
                    }
                }
            }
            Section::Plugin => {
                if let Some(p) = cfg.plugins.last_mut() {
                    match key {
                        "name" => p.name = parse_str(val),
                        "command" => p.command = parse_str(val),
                        "args" => p.args = parse_str_array(val),
                        "max_restarts" => {
                            if let Ok(n) = val.parse::<u32>() {
                                p.max_restarts = n;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    Ok(cfg)
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => {
                return line.get(..idx).unwrap_or(line);
            }
            _ => {}
        }
    }
    line
}

fn parse_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        inner.replace("\\\"", "\"").replace("\\\\", "\\")
    } else if let Some(inner) = trimmed.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        inner.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn parse_str_array(raw: &str) -> Vec<String> {
    let Some(inner) = raw.trim().strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Vec::new();
    };
    inner
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse_str)
        .collect()
}

/// Supported MCP client configuration targets for `muxpilot register`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpClient {
    /// Claude Code (`~/.claude/settings.json` or `.mcp.json`).
    Claude,
    /// Cursor (`~/.cursor/mcp.json` or `.cursor/mcp.json`).
    Cursor,
    /// Codex CLI (`~/.codex/mcp.json` or `.mcp.json`).
    Codex,
    /// Antigravity CLI (`~/.gemini/antigravity/mcp_config.json` or `.mcp.json`).
    Antigravity,
}

impl McpClient {
    /// Resolve default config path for `user` vs `project` scope.
    #[must_use]
    pub fn config_path(self, project_scope: bool) -> PathBuf {
        if project_scope {
            return match self {
                Self::Cursor => PathBuf::from(".cursor/mcp.json"),
                Self::Claude | Self::Codex | Self::Antigravity => PathBuf::from(".mcp.json"),
            };
        }
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        match self {
            Self::Claude => home.join(".claude").join("settings.json"),
            Self::Cursor => home.join(".cursor").join("mcp.json"),
            Self::Codex => home.join(".codex").join("mcp.json"),
            Self::Antigravity => home.join(".gemini").join("antigravity").join("mcp_config.json"),
        }
    }
}

/// Merge `mcpServers.muxpilot` into an MCP JSON config file safely (creating a `.bak` backup).
pub fn register_mcp_entry(
    config_path: &Path,
    binary_path: &Path,
    advanced: bool,
    dry_run: bool,
) -> Result<Value, CoreError> {
    let mut root: Value = if config_path.exists() {
        let raw = std::fs::read_to_string(config_path)?;
        if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw)?
        }
    } else {
        json!({})
    };

    let mut args = vec!["mcp".to_owned()];
    if advanced {
        args.push("--advanced".to_owned());
    }

    let entry = json!({
        "command": binary_path.to_string_lossy(),
        "args": args,
    });

    if let Some(obj) = root.as_object_mut() {
        let servers = obj
            .entry("mcpServers".to_owned())
            .or_insert_with(|| json!({}));
        if let Some(srv_obj) = servers.as_object_mut() {
            srv_obj.insert("muxpilot".to_owned(), entry);
        }
    } else {
        return Err(CoreError::InvalidArgument(
            "existing MCP config root is not a JSON object".to_owned(),
        ));
    }

    if !dry_run {
        if let Some(parent) = config_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        if config_path.exists() {
            let bak = config_path.with_extension("json.bak");
            let _ = std::fs::copy(config_path, bak);
        }
        let formatted = serde_json::to_string_pretty(&root)?;
        std::fs::write(config_path, format!("{formatted}\n"))?;
    }

    Ok(root)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn parses_config_toml_sections_and_targets() {
        let raw = r#"
[defaults]
session = "dev"
allow_native_ids = true
redact_default = true # keep secrets scrubbed

[targets.homelab]
host = "dev@100.64.0.10"
ssh_options = ["-p", "2222"]
session = "agents"

[[plugins]]
name = "smart_reducer"
command = "python3"
args = ["plugins/examples/smart_reducer.py"]
max_restarts = 5
"#;
        let cfg = parse_config_toml(raw).unwrap();
        assert_eq!(cfg.session.as_deref(), Some("dev"));
        assert_eq!(cfg.allow_native_ids, Some(true));
        let t = cfg.targets.get("homelab").unwrap();
        assert_eq!(t.host, "dev@100.64.0.10");
        assert_eq!(t.ssh_options, vec!["-p", "2222"]);
        assert_eq!(cfg.plugins.len(), 1);
        assert_eq!(cfg.plugins[0].max_restarts, 5);
    }

    #[test]
    fn register_merges_without_clobbering_existing_servers() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("settings.json");
        std::fs::write(
            &cfg_path,
            r#"{"mcpServers":{"other":{"command":"echo","args":["hi"]}},"theme":"light"}"#,
        )
        .unwrap();

        let bin = PathBuf::from("/usr/local/bin/muxpilot");
        let merged = register_mcp_entry(&cfg_path, &bin, true, false).unwrap();
        assert_eq!(merged["theme"], "light");
        assert_eq!(merged["mcpServers"]["other"]["command"], "echo");
        assert_eq!(merged["mcpServers"]["muxpilot"]["args"][1], "--advanced");
        assert!(dir.path().join("settings.json.bak").exists());
    }
}
