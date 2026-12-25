//! Built-in secret redaction before terminal output enters an LLM context.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

/// Result of scrubbing a text buffer for secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionResult {
    /// Scrubbed text with secret values replaced by `[REDACTED:<kind>]`.
    pub text: String,
    /// Number of secret matches replaced.
    pub count: usize,
}

struct Rule {
    name: &'static str,
    regex: Regex,
    /// If true, preserves capture group 1 (prefix like `API_KEY=`) and replaces group 2.
    preserve_prefix: bool,
}

fn build_rules() -> Vec<Rule> {
    let defs: &[(&'static str, &'static str, bool)] = &[
        (
            "private_key",
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
            false,
        ),
        ("aws_key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", false),
        (
            "github_token",
            r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,255}\b|\bgithub_pat_[A-Za-z0-9_]{22,255}\b",
            false,
        ),
        (
            "anthropic_or_openai_key",
            r"\bsk-(?:ant-)?[A-Za-z0-9_-]{20,255}\b",
            false,
        ),
        ("google_api_key", r"\bAIza[0-9A-Za-z_-]{35}\b", false),
        ("slack_token", r"\bxox[baprs]-[0-9A-Za-z-]{10,255}\b", false),
        (
            "bearer_token",
            r"(?i)(authorization\s*:\s*bearer\s+)([A-Za-z0-9._~+/=-]{12,})",
            true,
        ),
        (
            "url_password",
            r"(?i)([a-z][a-z0-9+.-]*://[^:\s/@]+:)([^@\s/]{4,})@",
            true,
        ),
        (
            "env_secret",
            r#"(?i)\b([A-Z0-9_]*(?:API_KEY|SECRET|ACCESS_TOKEN|AUTH_TOKEN|PASSWORD|PRIVATE_TOKEN|CLIENT_SECRET)\s*[:=]\s*["']?)([^\s"',;]{6,})"#,
            true,
        ),
    ];

    let mut rules = Vec::with_capacity(defs.len());
    for &(name, pattern, preserve_prefix) in defs {
        if let Ok(regex) = Regex::new(pattern) {
            rules.push(Rule {
                name,
                regex,
                preserve_prefix,
            });
        }
    }
    rules
}

static RULES: LazyLock<Vec<Rule>> = LazyLock::new(build_rules);

/// Redact common API keys, tokens, private keys, and credential assignments.
#[must_use]
pub fn redact_secrets(input: &str) -> RedactionResult {
    let mut current = input.to_owned();
    let mut count = 0usize;

    for rule in RULES.iter() {
        let mut local_hits = 0usize;
        let replaced = if rule.preserve_prefix {
            let is_url = rule.name == "url_password";
            let label = rule.name;
            rule.regex
                .replace_all(&current, |caps: &regex::Captures<'_>| {
                    let prefix = caps.get(1).map_or("", |m| m.as_str());
                    let secret = caps.get(2).map_or("", |m| m.as_str());
                    if secret.starts_with("[REDACTED:") {
                        return caps.get(0).map_or_else(String::new, |m| m.as_str().to_owned());
                    }
                    local_hits = local_hits.saturating_add(1);
                    if is_url {
                        format!("{prefix}[REDACTED:{label}]@")
                    } else {
                        format!("{prefix}[REDACTED:{label}]")
                    }
                })
                .into_owned()
        } else {
            let label = rule.name;
            rule.regex
                .replace_all(&current, |_caps: &regex::Captures<'_>| {
                    local_hits = local_hits.saturating_add(1);
                    format!("[REDACTED:{label}]")
                })
                .into_owned()
        };

        if local_hits > 0 {
            count = count.saturating_add(local_hits);
            current = replaced;
        }
    }

    RedactionResult {
        text: current,
        count,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn masks_common_secrets_and_preserves_context() {
        // Construct sample keys dynamically so static scanners don't flag test fixtures.
        let fake_aws = format!("{}{}", "AKIA", "IOSFODNN7EXAMPLE");
        let fake_gh = format!("{}{}", "ghp_", "a".repeat(36));
        let fake_url = format!("postgres://admin:{}@db.internal/app", "s3cr3tP4ss");
        let sample = format!(
            "export AWS={fake_aws}\nGITHUB={fake_gh}\nURL={fake_url}\nAPI_KEY=mySuperSecret12345\nplain=hello"
        );
        let res = redact_secrets(&sample);
        assert!(res.count >= 4);
        assert!(!res.text.contains(&fake_aws));
        assert!(!res.text.contains(&fake_gh));
        assert!(!res.text.contains("s3cr3tP4ss"));
        assert!(!res.text.contains("mySuperSecret12345"));
        assert!(res.text.contains("plain=hello"));
        assert!(res.text.contains("[REDACTED:aws_key]"));
        assert!(res.text.contains("[REDACTED:github_token]"));
    }

    #[test]
    fn redaction_is_idempotent() {
        let fake_tok = format!("API_KEY={}", "supersecretvalue99");
        let first = redact_secrets(&fake_tok);
        let second = redact_secrets(&first.text);
        assert_eq!(second.count, 0);
        assert_eq!(second.text, first.text);
    }
}
