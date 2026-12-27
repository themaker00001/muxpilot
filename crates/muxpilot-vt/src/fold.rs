//! Token-budgeted output folding for noisy build, test, and progress logs.
//!
//! Preserves errors, failures, warnings, panics, diffs, and summary lines verbatim
//! while collapsing spinner spam, duplicate lines, and long runs of passing tests.

use serde::{Deserialize, Serialize};

/// Metrics reported alongside folded terminal output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FoldStats {
    /// Original byte length.
    pub raw_bytes: usize,
    /// Folded byte length.
    pub folded_bytes: usize,
    /// Approximate raw token count (`ceil(bytes / 4)`).
    pub approx_raw_tokens: usize,
    /// Approximate folded token count (`ceil(bytes / 4)`).
    pub approx_folded_tokens: usize,
    /// Ratio `raw_bytes / folded_bytes` (`1.0` when unchanged or empty).
    pub reduction_ratio: f64,
    /// Number of lines omitted/folded into summaries.
    pub folded_lines: usize,
}

/// Folded output text together with savings statistics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FoldedOutput {
    /// Compacted text suitable for LLM context.
    pub text: String,
    /// Savings metrics.
    pub stats: FoldStats,
}

/// Minimum consecutive passing lines required before folding into a summary.
const PASS_FOLD_THRESHOLD: usize = 4;

/// Fold a slice of logical lines into compact, high-signal output.
#[must_use]
pub fn fold_lines(lines: &[String]) -> FoldedOutput {
    let raw_bytes: usize = lines
        .iter()
        .map(|l| l.len().saturating_add(1))
        .sum::<usize>()
        .saturating_sub(usize::from(!lines.is_empty()));

    let mut out: Vec<String> = Vec::with_capacity(lines.len().min(256));
    let mut folded_lines = 0usize;

    let mut pass_run: Vec<String> = Vec::new();
    let mut dup_line: Option<String> = None;
    let mut dup_count: usize = 0;

    let flush_dup = |out: &mut Vec<String>,
                     dup_line: &mut Option<String>,
                     dup_count: &mut usize,
                     folded_lines: &mut usize| {
        if let Some(prev) = dup_line.take() {
            if *dup_count > 1 {
                *folded_lines = folded_lines.saturating_add(dup_count.saturating_sub(1));
                out.push(format!("{prev} [×{}]", *dup_count));
            } else {
                out.push(prev);
            }
            *dup_count = 0;
        }
    };

    let flush_pass = |out: &mut Vec<String>,
                      pass_run: &mut Vec<String>,
                      folded_lines: &mut usize| {
        if pass_run.len() >= PASS_FOLD_THRESHOLD {
            let count = pass_run.len();
            *folded_lines = folded_lines.saturating_add(count.saturating_sub(1));
            out.push(format!("... [folded {count} passing test/ok lines] ..."));
            pass_run.clear();
        } else {
            out.append(pass_run);
        }
    };

    for raw in lines {
        let cleaned = apply_carriage_return(raw);
        let trimmed = cleaned.trim();

        // Drop empty spinner-only frames (e.g. Braille spinners or lone progress bar chars).
        if is_spinner_or_progress_noise(trimmed) {
            folded_lines = folded_lines.saturating_add(1);
            continue;
        }

        // Preserve important lines unconditionally; flush any open runs first.
        if is_passing_line(trimmed) && !is_high_signal_line(trimmed) {
            flush_dup(&mut out, &mut dup_line, &mut dup_count, &mut folded_lines);
            pass_run.push(cleaned);
            continue;
        }

        if !pass_run.is_empty() {
            flush_pass(&mut out, &mut pass_run, &mut folded_lines);
        }

        // Collapse consecutive duplicates (except blank lines — cap multiple blanks to 1).
        if cleaned.trim().is_empty() {
            flush_dup(&mut out, &mut dup_line, &mut dup_count, &mut folded_lines);
            out.push(cleaned);
            continue;
        }
        match dup_line.as_deref() {
            Some(prev) if prev == cleaned => {
                dup_count = dup_count.saturating_add(1);
            }
            _ => {
                flush_dup(&mut out, &mut dup_line, &mut dup_count, &mut folded_lines);
                dup_line = Some(cleaned);
                dup_count = 1;
            }
        }
    }

    flush_pass(&mut out, &mut pass_run, &mut folded_lines);
    flush_dup(&mut out, &mut dup_line, &mut dup_count, &mut folded_lines);

    // Cap consecutive blank lines down to one.
    let mut final_lines: Vec<String> = Vec::with_capacity(out.len());
    let mut last_blank = false;
    for l in out {
        let blank = l.trim().is_empty();
        if blank && last_blank {
            folded_lines = folded_lines.saturating_add(1);
            continue;
        }
        last_blank = blank;
        final_lines.push(l);
    }

    let text = final_lines.join("\n");
    let folded_bytes = text.len();
    let approx_raw_tokens = raw_bytes.div_ceil(4);
    let approx_folded_tokens = folded_bytes.div_ceil(4);
    let reduction_ratio = if folded_bytes == 0 {
        if raw_bytes == 0 { 1.0 } else { raw_bytes as f64 }
    } else {
        raw_bytes as f64 / folded_bytes as f64
    };

    FoldedOutput {
        text,
        stats: FoldStats {
            raw_bytes,
            folded_bytes,
            approx_raw_tokens,
            approx_folded_tokens,
            reduction_ratio,
            folded_lines,
        },
    }
}

/// Keep only the final overwritten frame when a line contains bare `\r`.
fn apply_carriage_return(line: &str) -> String {
    if !line.contains('\r') {
        return line.to_owned();
    }
    line.rsplit('\r')
        .find(|seg| !seg.is_empty())
        .unwrap_or("")
        .to_owned()
}

fn is_spinner_or_progress_noise(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    // Single ASCII spinner character.
    if matches!(trimmed, "|" | "/" | "-" | "\\") {
        return true;
    }
    // Lines composed purely of Braille spinner dots and spaces.
    let has_braille = trimmed.chars().any(|c| ('\u{2800}'..='\u{28ff}').contains(&c));
    has_braille && trimmed.chars().all(|c| {
            ('\u{2800}'..='\u{28ff}').contains(&c) || c.is_whitespace()
        })
}

fn is_high_signal_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("error")
        || lower.contains("failed")
        || lower.contains("failure")
        || lower.contains("panic")
        || lower.contains("exception")
        || lower.contains("traceback")
        || lower.contains("warning:")
        || lower.contains("test result:")
        || lower.contains("assertion")
}

fn is_passing_line(trimmed: &str) -> bool {
    if trimmed.starts_with("test ") && trimmed.ends_with("... ok") {
        return true;
    }
    if trimmed.starts_with("✓ ") || trimmed.starts_with("PASS ") || trimmed.starts_with("ok\t") || trimmed.starts_with("ok  ") {
        return true;
    }
    if trimmed.contains(" PASSED") && !trimmed.contains("FAILED") {
        return true;
    }
    if trimmed.starts_with("Compiling ") || trimmed.starts_with("Downloading ") || trimmed.starts_with("Downloaded ") {
        return true;
    }
    false
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn folds_noisy_test_output_and_keeps_failure() {
        let mut lines = Vec::new();
        for i in 0..100 {
            lines.push(format!("test module::case_{i} ... ok"));
        }
        lines.push("test module::broken ... FAILED".to_owned());
        lines.push("assertion failed: left == right".to_owned());
        for i in 100..200 {
            lines.push(format!("test module::case_{i} ... ok"));
        }
        lines.push("test result: FAILED. 200 passed; 1 failed; 0 ignored".to_owned());

        let folded = fold_lines(&lines);
        assert!(folded.stats.reduction_ratio >= 5.0, "ratio was {}", folded.stats.reduction_ratio);
        assert!(folded.text.contains("test module::broken ... FAILED"));
        assert!(folded.text.contains("assertion failed: left == right"));
        assert!(folded.text.contains("test result: FAILED. 200 passed; 1 failed; 0 ignored"));
    }

    #[test]
    fn collapses_duplicates_and_carriage_returns() {
        let lines = vec![
            "progress 10%\rprogress 50%\rprogress 100%".to_owned(),
            "retrying connection".to_owned(),
            "retrying connection".to_owned(),
            "retrying connection".to_owned(),
            "⠋".to_owned(),
        ];
        let folded = fold_lines(&lines);
        assert_eq!(folded.text, "progress 100%\nretrying connection [×3]");
    }
}
