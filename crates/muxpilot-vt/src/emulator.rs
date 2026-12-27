//! Bounded per-pane VT ring buffer powered by `vte`, with OSC 133 extraction,
//! alternate-screen detection, monotonic `seq` cursors, folding, and redaction.

use crate::fold::{FoldStats, fold_lines};
use crate::redact::redact_secrets;
use crate::state::Osc133State;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};
use vte::{Params, Perform};

/// Logical line stored in a pane's bounded history ring buffer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeqLine {
    /// Monotonically increasing sequence number for delta cursor reads.
    pub seq: u64,
    /// Line text (with ANSI control sequences stripped and `\r` resolved).
    pub text: String,
}

/// Structured OSC 133 shell-integration event observed in the byte stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mark", rename_all = "snake_case")]
pub enum Osc133Event {
    /// `OSC 133 ; A` — prompt started.
    PromptStart { line_seq: u64 },
    /// `OSC 133 ; B` — command input started.
    InputStart { line_seq: u64 },
    /// `OSC 133 ; C` — command execution started.
    CommandStart { line_seq: u64, timestamp_ms: u64 },
    /// `OSC 133 ; D ; [exit_code]` — command finished.
    CommandFinished {
        line_seq: u64,
        exit_code: Option<i32>,
        timestamp_ms: u64,
    },
}

/// Options controlling how a pane buffer is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadOptions {
    /// Apply token-budgeted output folding.
    pub fold: bool,
    /// Apply secret redaction (default `true`).
    pub redact: bool,
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            fold: true,
            redact: true,
        }
    }
}

/// Result returned from delta or paged raw reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadResult {
    /// Rendered output text.
    pub text: String,
    /// Cursor value to pass as `since_seq` on the next delta read.
    pub cursor: u64,
    /// Number of lines returned before folding.
    pub raw_line_count: usize,
    /// Total lines currently retained in the bounded ring buffer.
    pub retained_lines: usize,
    /// True if older lines were requested than remain in the ring buffer.
    pub truncated: bool,
    /// True when more lines exist above a paged raw read.
    pub has_earlier: bool,
    /// Optional folding statistics when `fold: true`.
    pub fold_stats: Option<FoldStats>,
    /// Number of secrets redacted when `redact: true`.
    pub redacted_count: usize,
}

/// Bounded in-memory terminal state & history tracker for a single tmux pane.
pub struct PaneBuffer {
    parser: vte::Parser,
    state: PerformerState,
}

impl std::fmt::Debug for PaneBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaneBuffer")
            .field("cursor", &self.state.next_seq)
            .field("retained_lines", &self.state.lines.len())
            .field("alternate_screen", &self.state.alternate_screen)
            .field("osc133_state", &self.state.osc133_state)
            .finish()
    }
}

impl PaneBuffer {
    /// Default number of committed lines retained per pane.
    pub const DEFAULT_MAX_LINES: usize = 5_000;
    /// Default byte budget per pane line to guard against single-line bombs.
    pub const DEFAULT_MAX_LINE_BYTES: usize = 16 * 1024;

    /// Create a new bounded pane buffer.
    #[must_use]
    pub fn new(max_lines: usize) -> Self {
        Self {
            parser: vte::Parser::new(),
            state: PerformerState::new(max_lines, Self::DEFAULT_MAX_LINE_BYTES),
        }
    }

    /// Feed raw unescaped bytes from tmux `%output` / `%extended-output`.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.state, bytes);
    }

    /// Replace history after a flow-control gap resync (e.g. from `capture-pane`).
    pub fn resync_snapshot(&mut self, text: &str) {
        self.state.lines.clear();
        self.state.current_line.clear();
        self.state.cursor_col = 0;
        self.state.in_private_key = false;
        for line in text.lines() {
            self.state.push_committed_line(line.to_owned());
        }
        self.state.in_private_key = false;
    }

    /// Latest monotonic sequence number (pass as `since_seq` to read only new lines).
    #[must_use]
    pub const fn cursor(&self) -> u64 {
        self.state.next_seq
    }

    /// True if alternate-screen mode (`?1049h`, `?1047h`, `?47h`) is active.
    #[must_use]
    pub const fn alternate_screen(&self) -> bool {
        self.state.alternate_screen
    }

    /// Latest observed OSC 133 state.
    #[must_use]
    pub const fn osc133_state(&self) -> Osc133State {
        self.state.osc133_state
    }

    /// Most recent OSC 133 exit code, if observed.
    #[must_use]
    pub const fn last_exit_code(&self) -> Option<i32> {
        self.state.last_exit_code
    }

    /// Monotonic counter incremented on every `OSC 133 ; C` (command started) marker.
    #[must_use]
    pub const fn osc133_started_count(&self) -> u64 {
        self.state.osc133_started_count
    }

    /// Monotonic counter incremented on every `OSC 133 ; D` (command finished) marker.
    ///
    /// Using this counter avoids missing fast commands that immediately emit
    /// `D;0`, `A` (prompt), and `B` (input) in the same `%output` chunk.
    #[must_use]
    pub const fn osc133_finished_count(&self) -> u64 {
        self.state.osc133_finished_count
    }

    /// Last window/pane title set via OSC 0/2.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.state.title.as_deref()
    }

    /// Drain newly observed OSC 133 events since the previous drain.
    pub fn drain_osc133_events(&mut self) -> Vec<Osc133Event> {
        std::mem::take(&mut self.state.pending_events)
    }

    /// Return the current uncommitted partial line (often an active prompt or password ask).
    #[must_use]
    pub fn current_line(&self) -> &str {
        &self.state.current_line
    }

    /// Return the last `max_lines` lines including the active uncommitted line.
    #[must_use]
    pub fn tail_text(&self, max_lines: usize) -> String {
        let mut out: Vec<&str> = Vec::with_capacity(max_lines);
        let skip = self.state.lines.len().saturating_sub(max_lines);
        for item in self.state.lines.iter().skip(skip) {
            out.push(item.text.as_str());
        }
        if !self.state.current_line.is_empty() {
            out.push(self.state.current_line.as_str());
        }
        out.join("\n")
    }

    /// Read lines strictly newer than `since_seq`, plus the active line if non-empty.
    #[must_use]
    pub fn read_delta(&self, since_seq: u64, opts: ReadOptions) -> ReadResult {
        let retained_lines = self.state.lines.len();
        let oldest_seq = self.state.lines.front().map_or(self.state.next_seq, |l| l.seq);
        let truncated = since_seq < oldest_seq;

        let mut raw: Vec<String> = self
            .state
            .lines
            .iter()
            .filter(|l| l.seq >= since_seq)
            .map(|l| l.text.clone())
            .collect();

        if !self.state.current_line.is_empty() {
            raw.push(self.state.current_line.clone());
        }

        render_lines(raw, opts, self.state.next_seq, retained_lines, truncated, false)
    }

    /// Read a raw page ending `offset` lines above the bottom, up to `limit` lines.
    #[must_use]
    pub fn read_page(&self, offset: usize, limit: usize, opts: ReadOptions) -> ReadResult {
        let mut all: Vec<String> = self.state.lines.iter().map(|l| l.text.clone()).collect();
        if !self.state.current_line.is_empty() {
            all.push(self.state.current_line.clone());
        }
        let total = all.len();
        let end = total.saturating_sub(offset);
        let start = end.saturating_sub(limit.max(1));
        let slice = all.get(start..end).unwrap_or(&[]).to_vec();
        render_lines(slice, opts, self.state.next_seq, total, false, start > 0)
    }
}

fn render_lines(
    raw: Vec<String>,
    opts: ReadOptions,
    cursor: u64,
    retained_lines: usize,
    truncated: bool,
    has_earlier: bool,
) -> ReadResult {
    let raw_line_count = raw.len();
    let (mut text, fold_stats) = if opts.fold {
        let folded = fold_lines(&raw);
        (folded.text, Some(folded.stats))
    } else {
        (raw.join("\n"), None)
    };

    let redacted_count = if opts.redact {
        let scrubbed = redact_secrets(&text);
        text = scrubbed.text;
        scrubbed.count
    } else {
        0
    };

    ReadResult {
        text,
        cursor,
        raw_line_count,
        retained_lines,
        truncated,
        has_earlier,
        fold_stats,
        redacted_count,
    }
}

#[derive(Debug)]
struct PerformerState {
    lines: VecDeque<SeqLine>,
    max_lines: usize,
    max_line_bytes: usize,
    next_seq: u64,
    current_line: String,
    cursor_col: usize,
    alternate_screen: bool,
    in_private_key: bool,
    osc133_state: Osc133State,
    osc133_started_count: u64,
    osc133_finished_count: u64,
    last_exit_code: Option<i32>,
    title: Option<String>,
    pending_events: Vec<Osc133Event>,
}

impl PerformerState {
    fn new(max_lines: usize, max_line_bytes: usize) -> Self {
        Self {
            lines: VecDeque::with_capacity(max_lines.min(512)),
            max_lines: max_lines.max(1),
            max_line_bytes: max_line_bytes.max(128),
            next_seq: 0,
            current_line: String::new(),
            cursor_col: 0,
            alternate_screen: false,
            in_private_key: false,
            osc133_state: Osc133State::Unknown,
            osc133_started_count: 0,
            osc133_finished_count: 0,
            last_exit_code: None,
            title: None,
            pending_events: Vec::new(),
        }
    }

    fn push_committed_line(&mut self, text: String) {
        if self.lines.len() >= self.max_lines {
            let _ = self.lines.pop_front();
        }
        // Track multi-line PEM/PGP private key blocks across seq boundaries so
        // `read_delta(since_seq)` mid-block never leaks raw key material, while
        // automatically exiting if the output was truncated (e.g. `head -n 5 id_rsa`).
        let is_pem_begin = text.contains("-----BEGIN ")
            && (text.contains("PRIVATE KEY-----") || text.contains("PRIVATE KEY BLOCK-----"));
        let is_pem_end = text.contains("-----END ")
            && (text.contains("PRIVATE KEY-----") || text.contains("PRIVATE KEY BLOCK-----"));
        let looks_like_pem_body = {
            let trimmed = text.trim();
            !trimmed.is_empty()
                && trimmed.len() <= 128
                && (trimmed.starts_with("Proc-Type:")
                    || trimmed.starts_with("DEK-Info:")
                    || trimmed.starts_with("Version:")
                    || trimmed.starts_with("Comment:")
                    || trimmed.starts_with("Hash:")
                    || trimmed.starts_with("Charset:")
                    || trimmed.starts_with("MessageID:")
                    || trimmed
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')))
        };
        let stored = if is_pem_begin {
            if !is_pem_end {
                self.in_private_key = true;
            }
            "[REDACTED:private_key_begin]".to_owned()
        } else if self.in_private_key {
            if is_pem_end {
                self.in_private_key = false;
                "[REDACTED:private_key_end]".to_owned()
            } else if looks_like_pem_body {
                "[REDACTED:private_key_body]".to_owned()
            } else {
                // Truncated key followed by normal terminal output (e.g. prompt).
                self.in_private_key = false;
                text
            }
        } else {
            text
        };
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.lines.push_back(SeqLine { seq, text: stored });
    }

    fn commit_current_line(&mut self) {
        let line = std::mem::take(&mut self.current_line);
        self.cursor_col = 0;
        self.push_committed_line(line);
    }

    fn write_char(&mut self, c: char) {
        if self.current_line.len() >= self.max_line_bytes {
            return;
        }
        if self.cursor_col == 0 && !self.current_line.is_empty() {
            // Line was rewound with `\r` — overwrite in place by replacing prefix.
            let rest = self.current_line.chars().skip(1).collect::<String>();
            self.current_line.clear();
            self.current_line.push(c);
            self.current_line.push_str(&rest);
            self.cursor_col = 1;
            return;
        }
        let cur_chars = self.current_line.chars().count();
        if self.cursor_col >= cur_chars {
            self.current_line.push(c);
        } else {
            let mut updated = String::with_capacity(self.current_line.len().saturating_add(c.len_utf8()));
            for (idx, ch) in self.current_line.chars().enumerate() {
                if idx == self.cursor_col {
                    updated.push(c);
                } else {
                    updated.push(ch);
                }
            }
            self.current_line = updated;
        }
        self.cursor_col = self.cursor_col.saturating_add(1);
    }

    fn handle_osc_133(&mut self, params: &[&[u8]]) {
        let Some(kind_bytes) = params.get(1).copied() else {
            return;
        };
        let kind = String::from_utf8_lossy(kind_bytes);
        let ts = now_millis();
        match kind.as_ref() {
            "A" => {
                self.osc133_state = Osc133State::Prompt;
                self.pending_events.push(Osc133Event::PromptStart {
                    line_seq: self.next_seq,
                });
            }
            "B" => {
                self.osc133_state = Osc133State::Input;
                self.pending_events.push(Osc133Event::InputStart {
                    line_seq: self.next_seq,
                });
            }
            "C" => {
                self.osc133_state = Osc133State::Running;
                self.osc133_started_count = self.osc133_started_count.saturating_add(1);
                self.pending_events.push(Osc133Event::CommandStart {
                    line_seq: self.next_seq,
                    timestamp_ms: ts,
                });
            }
            "D" => {
                let code = params
                    .get(2)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<i32>().ok());
                self.last_exit_code = code;
                self.osc133_finished_count = self.osc133_finished_count.saturating_add(1);
                self.osc133_state = Osc133State::Finished;
                self.pending_events.push(Osc133Event::CommandFinished {
                    line_seq: self.next_seq,
                    exit_code: code,
                    timestamp_ms: ts,
                });
            }
            _ => {}
        }
    }
}

impl Perform for PerformerState {
    fn print(&mut self, c: char) {
        self.write_char(c);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\n' | 0x0b | 0x0c => self.commit_current_line(),
            b'\r' => self.cursor_col = 0,
            b'\t' => {
                let spaces = 4 - (self.cursor_col % 4);
                for _ in 0..spaces {
                    self.write_char(' ');
                }
            }
            0x08
                if self.cursor_col > 0 => {
                    self.cursor_col = self.cursor_col.saturating_sub(1);
                }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        let Some(first) = params.first().copied() else {
            return;
        };
        match first {
            b"133" => self.handle_osc_133(params),
            b"0" | b"2" => {
                if let Some(title_b) = params.get(1) {
                    self.title = Some(String::from_utf8_lossy(title_b).into_owned());
                }
            }
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        match action {
            // Private mode set/reset for alternate screen buffer (?1049h, ?1047h, ?47h).
            'h' | 'l' if intermediates == b"?" => {
                let enable = action == 'h';
                for param in params.iter() {
                    if let Some(&code) = param.first()
                        && matches!(code, 47 | 1047 | 1049)
                    {
                        self.alternate_screen = enable;
                    }
                }
            }
            // Erase in line (CSI K).
            'K' => {
                let mode = params
                    .iter()
                    .next()
                    .and_then(|p| p.first().copied())
                    .unwrap_or(0);
                match mode {
                    0 => {
                        let keep: String = self.current_line.chars().take(self.cursor_col).collect();
                        self.current_line = keep;
                    }
                    2 => {
                        self.current_line.clear();
                        self.cursor_col = 0;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parses_osc133_and_delta_reads() {
        let mut buf = PaneBuffer::new(100);
        buf.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n");
        let c1 = buf.cursor();
        buf.feed(b"\x1b]133;C\x07file1.rs\r\nfile2.rs\r\n\x1b]133;D;0\x07");
        let events = buf.drain_osc133_events();
        assert_eq!(events.len(), 4);
        assert_eq!(buf.last_exit_code(), Some(0));
        assert_eq!(buf.osc133_state(), Osc133State::Finished);

        let delta = buf.read_delta(c1, ReadOptions::default());
        assert_eq!(delta.text, "file1.rs\nfile2.rs");
        assert!(!delta.truncated);
    }

    #[test]
    fn tracks_alternate_screen_and_csi_erase() {
        let mut buf = PaneBuffer::new(50);
        buf.feed(b"\x1b[?1049h");
        assert!(buf.alternate_screen());
        buf.feed(b"\x1b[?1049l");
        assert!(!buf.alternate_screen());

        buf.feed(b"loading...\r\x1b[2Kdone\n");
        let delta = buf.read_delta(0, ReadOptions::default());
        assert_eq!(delta.text, "done");
    }

    #[test]
    fn scrubs_split_pem_block_across_seq_boundary() {
        let mut buf = PaneBuffer::new(50);
        let header = format!("-----{} {}-----", "BEGIN", "PRIVATE KEY");
        let footer = format!("-----{} {}-----", "END", "PRIVATE KEY");
        buf.feed(format!("{header}\n").as_bytes());
        let mid_cursor = buf.cursor();
        buf.feed(format!("MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKg=\n{footer}\n").as_bytes());

        let delta = buf.read_delta(mid_cursor, ReadOptions { fold: false, redact: false });
        assert!(!delta.text.contains("MIIEvgIBADAN"), "key body leaked across seq boundary: {}", delta.text);
        assert!(delta.text.contains("[REDACTED:private_key_body]"));
        assert!(delta.text.contains("[REDACTED:private_key_end]"));
    }

    proptest! {
        #[test]
        fn vt_never_panics_on_arbitrary_bytes(data in proptest::collection::vec(any::<u8>(), 0..512)) {
            let mut buf = PaneBuffer::new(32);
            buf.feed(&data);
            let _ = buf.read_delta(0, ReadOptions::default());
        }
    }
}
