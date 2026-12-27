//! Built-in secret redaction before terminal output enters an LLM context.
//!
//! Acts as a **default safety floor** covering:
//! - ANSI/OSC escape stripping before matching (defeats `AKIA\x1b[0m...` splitting)
//! - Known provider prefixes (AWS, GitHub, OpenAI/Anthropic, Google, Slack, JWT)
//! - PEM private keys, Bearer headers, URL-embedded passwords, credential assignments
//! - Conservative Shannon-entropy scrubbing for unprefixed high-entropy tokens
//!   (tuned to avoid false positives on lowercase 40-char git SHAs, UUIDs, and paths)
//! - Optional caller-supplied custom regex patterns
//!
//! Note: No regex/entropy floor can guarantee 100% recall on arbitrary custom secret
//! formats or low-entropy passwords printed verbatim without a key label.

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
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----|$)",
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
            r"\bsk-(?:ant-|live-|test-|proj-)?[A-Za-z0-9_-]{20,255}\b|\brk_(?:live|test)_[A-Za-z0-9]{20,255}\b",
            false,
        ),
        ("google_api_key", r"\bAIza[0-9A-Za-z_-]{35}\b", false),
        ("slack_token", r"\bxox[baprs]-[0-9A-Za-z-]{10,255}\b", false),
        (
            "jwt",
            r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
            false,
        ),
        (
            "bearer_token",
            r#"(?i)(authorization["']?\s*[:=]\s*["']?bearer\s+)([A-Za-z0-9._~+/=-]{12,})"#,
            true,
        ),
        (
            "url_password",
            r"(?i)([a-z][a-z0-9+.-]*://[^:\s/@]*:)([^@\s/]{4,})@",
            true,
        ),
        (
            "env_secret",
            r#"(?i)\b([A-Z0-9_]*(?:API_KEY|SECRET|ACCESS_TOKEN|REFRESH_TOKEN|SESSION_TOKEN|AUTH_TOKEN|PRIVATE_TOKEN|CLIENT_SECRET|AWS_SESSION_TOKEN|PRIVATE_KEY|PASSWORD|DB_PASS|TOKEN)["']?\s*[:=]\s*["']?)([^\s"',;]{6,})"#,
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
static ANSI_CSI_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").ok());
static ANSI_OSC_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").ok());
static ANSI_DCS_APC_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\x1b[P_^X][^\x07\x1b]*(?:\x07|\x1b\\)").ok());
static ANSI_ESC2_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\x1b[()*+\-./][ -~]|\x1b[@-Z\\\-_]").ok());
static CANDIDATE_TOKEN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9+/=_-]{28,}").ok());

/// Strip ANSI CSI/OSC/DCS/APC/2-byte ESC sequences and backspace characters
/// so injected terminal control codes cannot split a secret.
#[must_use]
pub fn strip_ansi_sequences(input: &str) -> String {
    if !input.contains('\x1b') && !input.contains('\x08') {
        return input.to_owned();
    }
    let mut cur = input.to_owned();
    for re in [
        ANSI_OSC_RE.as_ref(),
        ANSI_DCS_APC_RE.as_ref(),
        ANSI_CSI_RE.as_ref(),
        ANSI_ESC2_RE.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        cur = re.replace_all(&cur, "").into_owned();
    }
    if cur.contains('\x08') {
        cur.retain(|c| c != '\x08');
    }
    cur
}

/// Compute Shannon entropy in bits per byte over ASCII token bytes.
#[must_use]
pub fn shannon_entropy(bytes: &[u8]) -> f64 {
    if bytes.is_empty() {
        return 0.0;
    }
    let mut counts = [0usize; 256];
    for &b in bytes {
        if let Some(slot) = counts.get_mut(usize::from(b)) {
            *slot = slot.saturating_add(1);
        }
    }
    let len = bytes.len() as f64;
    let mut entropy = 0.0;
    for &c in &counts {
        if c > 0 {
            let p = c as f64 / len;
            entropy -= p * p.log2();
        }
    }
    entropy
}

fn looks_like_unprefixed_secret(token: &str) -> bool {
    // Skip already-redacted markers.
    if token.starts_with("[REDACTED:") {
        return false;
    }
    // Skip lowercase-only hex strings (common git commit SHAs / sha256 digests).
    let is_lower_hex = token
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if is_lower_hex && (token.len() == 40 || token.len() == 64 || token.len() == 32) {
        return false;
    }
    let has_upper = token.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = token.bytes().any(|b| b.is_ascii_lowercase());
    let has_digit = token.bytes().any(|b| b.is_ascii_digit());
    let has_sym = token.bytes().any(|b| matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'));

    // Require high entropy plus mixed character classes to keep false positives near zero.
    let classes = usize::from(has_upper) + usize::from(has_lower) + usize::from(has_digit) + usize::from(has_sym);
    let ent = shannon_entropy(token.as_bytes());
    (token.len() >= 28 && classes >= 3 && ent >= 4.1)
        || (token.len() >= 36 && has_upper && has_lower && ent >= 4.3)
}

/// Redact common API keys, tokens, private keys, JWTs, credential assignments,
/// and conservative high-entropy unprefixed tokens.
#[must_use]
pub fn redact_secrets(input: &str) -> RedactionResult {
    redact_secrets_with_custom(input, &[])
}

/// Same as [`redact_secrets`], plus optional caller-supplied regex patterns.
#[must_use]
pub fn redact_secrets_with_custom(input: &str, custom_patterns: &[Regex]) -> RedactionResult {
    let mut current = strip_ansi_sequences(input);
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

    for pat in custom_patterns {
        let mut local_hits = 0usize;
        let replaced = pat
            .replace_all(&current, |caps: &regex::Captures<'_>| {
                let whole = caps.get(0).map_or("", |m| m.as_str());
                if whole.starts_with("[REDACTED:") {
                    return whole.to_owned();
                }
                local_hits = local_hits.saturating_add(1);
                "[REDACTED:custom]".to_owned()
            })
            .into_owned();
        if local_hits > 0 {
            count = count.saturating_add(local_hits);
            current = replaced;
        }
    }

    if let Some(re) = CANDIDATE_TOKEN_RE.as_ref() {
        let mut ent_hits = 0usize;
        let replaced = re
            .replace_all(&current, |caps: &regex::Captures<'_>| {
                let tok = caps.get(0).map_or("", |m| m.as_str());
                if looks_like_unprefixed_secret(tok) {
                    ent_hits = ent_hits.saturating_add(1);
                    "[REDACTED:high_entropy]".to_owned()
                } else {
                    tok.to_owned()
                }
            })
            .into_owned();
        if ent_hits > 0 {
            count = count.saturating_add(ent_hits);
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
    fn defeats_ansi_splitting_and_masks_jwt_and_high_entropy() {
        let split_aws = format!("{}\x1b[31m{}\x1b[0m", "AKIA", "IOSFODNN7EXAMPLE");
        let fake_jwt = format!(
            "eyJ{}.eyJ{}.{}",
            "hbGciOiJIUzI1NiJ9", "subIjoiMTIzNDU2Nzg5MCJ9", "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
        );
        let unprefixed = "q9Kp2LmX7nR4vT8wZ1bC6dF3hJ5yN0sM+aE=";
        let git_sha = "de022ae981726354ab12cd34ef560192837465ab";

        let sample = format!("{split_aws}\n{fake_jwt}\n{unprefixed}\ncommit {git_sha}");
        let res = redact_secrets(&sample);
        assert!(res.text.contains("[REDACTED:aws_key]"), "ansi-split aws leaked: {}", res.text);
        assert!(res.text.contains("[REDACTED:jwt]"), "jwt leaked: {}", res.text);
        assert!(res.text.contains("[REDACTED:high_entropy]"), "unprefixed leaked: {}", res.text);
        assert!(res.text.contains(git_sha), "git SHA false positive: {}", res.text);
    }

    #[test]
    fn supports_custom_patterns_and_remains_idempotent() {
        let custom = [Regex::new(r"\bmycorp_[a-z0-9]{12,}\b").unwrap()];
        let sample = format!("token mycorp_abc123def456 API_KEY={}", "supersecretvalue99");
        let first = redact_secrets_with_custom(&sample, &custom);
        assert!(first.text.contains("[REDACTED:custom]"));
        assert!(first.text.contains("[REDACTED:env_secret]"));
        let second = redact_secrets_with_custom(&first.text, &custom);
        assert_eq!(second.count, 0);
        assert_eq!(second.text, first.text);
    }
}
