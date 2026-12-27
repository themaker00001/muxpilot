//! Streaming `tmux -C` control-mode frame decoder.
//!
//! Correctly distinguishes command reply blocks (`%begin` ... `%end` / `%error`)
//! from asynchronous server notifications (`%output`, `%extended-output`,
//! `%pause`, `%continue`, `%subscription-changed`, window/session events, etc.).

use crate::escape::unescape_octal;
use serde::{Deserialize, Serialize};

/// Header metadata shared by `%begin`, `%end`, and `%error` lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockHeader {
    /// Server unix timestamp.
    pub timestamp: u64,
    /// Sequence number assigned by tmux.
    pub number: u64,
    /// Protocol flags (usually `0` or `1`).
    pub flags: u64,
}

/// Completed reply for a single command sent over `tmux -C`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandReply {
    /// Header from `%begin` / matching terminator.
    pub header: BlockHeader,
    /// True if terminated by `%end`, false if terminated by `%error`.
    pub ok: bool,
    /// Raw lines collected between `%begin` and `%end`/`%error`.
    pub lines: Vec<Vec<u8>>,
}

impl CommandReply {
    /// Decode reply payload lines as lossy UTF-8 joined with `\n`.
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = String::new();
        for (i, line) in self.lines.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(&String::from_utf8_lossy(line));
        }
        out
    }
}

/// Asynchronous notification emitted by `tmux -C` outside command blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notification {
    /// `%output %pane <bytes>` (already octal-unescaped).
    Output {
        pane_id: String,
        data: Vec<u8>,
    },
    /// `%extended-output %pane <age_ms> ... : <bytes>` (already octal-unescaped).
    ExtendedOutput {
        pane_id: String,
        age_ms: u64,
        data: Vec<u8>,
    },
    /// `%pause %pane` — flow control paused this pane.
    Pause {
        pane_id: String,
    },
    /// `%continue %pane` — flow control resumed this pane.
    Continue {
        pane_id: String,
    },
    /// `%subscription-changed <name> $<sid> @<wid> <widx> %<pid> : <value>`.
    SubscriptionChanged {
        name: String,
        session_id: String,
        window_id: String,
        pane_id: String,
        value: String,
    },
    /// `%window-add @<wid>`.
    WindowAdd {
        window_id: String,
    },
    /// `%window-close @<wid>`.
    WindowClose {
        window_id: String,
    },
    /// `%window-renamed @<wid> <name>`.
    WindowRenamed {
        window_id: String,
        name: String,
    },
    /// `%window-pane-changed @<wid> %<pid>`.
    WindowPaneChanged {
        window_id: String,
        pane_id: String,
    },
    /// `%layout-change @<wid> <layout> <visible_layout> <flags>`.
    LayoutChange {
        window_id: String,
        layout: String,
    },
    /// `%session-changed $<sid> <name>`.
    SessionChanged {
        session_id: String,
        name: String,
    },
    /// `%session-renamed <name>`.
    SessionRenamed {
        name: String,
    },
    /// `%sessions-changed`.
    SessionsChanged,
    /// `%session-window-changed $<sid> @<wid>`.
    SessionWindowChanged {
        session_id: String,
        window_id: String,
    },
    /// `%pane-mode-changed %<pid>`.
    PaneModeChanged {
        pane_id: String,
    },
    /// `%exit [reason]`.
    Exit {
        reason: Option<String>,
    },
    /// `%message <text>`.
    Message {
        text: String,
    },
    /// `%config-error <text>`.
    ConfigError {
        text: String,
    },
    /// Any valid `%...` line not explicitly modeled yet.
    Other {
        raw: String,
    },
}

/// Top-level event produced by [`FrameDecoder::feed_line`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlFrame {
    /// Finished command reply block.
    Reply(CommandReply),
    /// Asynchronous server notification.
    Notification(Notification),
}

#[derive(Debug)]
struct ActiveBlock {
    header: BlockHeader,
    lines: Vec<Vec<u8>>,
}

/// Stateful line-oriented decoder for `tmux -C` stdout.
///
/// Handles the subtle rule that lines beginning with `%` *inside* an open
/// `%begin`..`%end` block are treated as command output data unless they match
/// the exact `%end`/`%error` header of the open block.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    active: Option<ActiveBlock>,
    max_block_bytes: usize,
    active_bytes: usize,
}

impl FrameDecoder {
    /// Default cap per single command reply (32 MiB) to prevent unbounded RAM growth.
    pub const DEFAULT_MAX_BLOCK_BYTES: usize = 32 * 1024 * 1024;

    /// Create a decoder with the default per-block byte cap.
    #[must_use]
    pub fn new() -> Self {
        Self {
            active: None,
            max_block_bytes: Self::DEFAULT_MAX_BLOCK_BYTES,
            active_bytes: 0,
        }
    }

    /// Create a decoder with a custom per-block byte cap.
    #[must_use]
    pub const fn with_max_block_bytes(max_block_bytes: usize) -> Self {
        Self {
            active: None,
            max_block_bytes,
            active_bytes: 0,
        }
    }

    /// True if currently collecting lines inside a `%begin` block.
    #[must_use]
    pub const fn in_block(&self) -> bool {
        self.active.is_some()
    }

    /// Feed a single line (with trailing `\n`/`\r\n` stripped or unstripped).
    pub fn feed_line(&mut self, raw_line: &[u8]) -> Option<ControlFrame> {
        let line = strip_crlf(raw_line);

        if let Some(mut block) = self.active.take() {
            if let Some(hdr) = parse_block_marker(line, b"%end ")
                && hdr.timestamp == block.header.timestamp
                && hdr.number == block.header.number
                && hdr.flags == block.header.flags
            {
                self.active_bytes = 0;
                return Some(ControlFrame::Reply(CommandReply {
                    header: block.header,
                    ok: true,
                    lines: block.lines,
                }));
            }
            if let Some(hdr) = parse_block_marker(line, b"%error ")
                && hdr.timestamp == block.header.timestamp
                && hdr.number == block.header.number
                && hdr.flags == block.header.flags
            {
                self.active_bytes = 0;
                return Some(ControlFrame::Reply(CommandReply {
                    header: block.header,
                    ok: false,
                    lines: block.lines,
                }));
            }

            if self.active_bytes.saturating_add(line.len()) <= self.max_block_bytes {
                self.active_bytes = self.active_bytes.saturating_add(line.len());
                block.lines.push(line.to_vec());
            }
            self.active = Some(block);
            return None;
        }

        if let Some(hdr) = parse_block_marker(line, b"%begin ") {
            self.active = Some(ActiveBlock {
                header: hdr,
                lines: Vec::new(),
            });
            self.active_bytes = 0;
            return None;
        }

        if line.starts_with(b"%") {
            return Some(ControlFrame::Notification(parse_notification(line)));
        }

        None
    }
}

fn strip_crlf(mut line: &[u8]) -> &[u8] {
    if let Some(stripped) = line.strip_suffix(b"\n") {
        line = stripped;
    }
    if let Some(stripped) = line.strip_suffix(b"\r") {
        line = stripped;
    }
    line
}

fn parse_block_marker(line: &[u8], prefix: &[u8]) -> Option<BlockHeader> {
    let rest = line.strip_prefix(prefix)?;
    let s = std::str::from_utf8(rest).ok()?;
    let mut parts = s.split_whitespace();
    let timestamp = parts.next()?.parse::<u64>().ok()?;
    let number = parts.next()?.parse::<u64>().ok()?;
    let flags = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(BlockHeader {
        timestamp,
        number,
        flags,
    })
}

fn split_once_byte(bytes: &[u8], delim: u8) -> Option<(&[u8], &[u8])> {
    let pos = bytes.iter().position(|&b| b == delim)?;
    let left = bytes.get(..pos)?;
    let right = bytes.get(pos.saturating_add(1)..)?;
    Some((left, right))
}

fn parse_notification(line: &[u8]) -> Notification {
    if let Some(rest) = line.strip_prefix(b"%output ") {
        if let Some((pane_b, payload)) = split_once_byte(rest, b' ') {
            return Notification::Output {
                pane_id: String::from_utf8_lossy(pane_b).into_owned(),
                data: unescape_octal(payload),
            };
        }
        return Notification::Output {
            pane_id: String::from_utf8_lossy(rest).into_owned(),
            data: Vec::new(),
        };
    }

    if let Some(rest) = line.strip_prefix(b"%extended-output ") {
        // Format: %extended-output %<pane> <age> ... : <octal-bytes>
        if let Some((meta, payload)) = split_once_colon_sep(rest) {
            let meta_s = String::from_utf8_lossy(meta);
            let mut parts = meta_s.split_whitespace();
            let pane_id = parts.next().unwrap_or_default().to_owned();
            let age_ms = parts
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            return Notification::ExtendedOutput {
                pane_id,
                age_ms,
                data: unescape_octal(payload),
            };
        }
    }

    let text = String::from_utf8_lossy(line);
    if let Some(rest) = text.strip_prefix("%pause ") {
        return Notification::Pause {
            pane_id: rest.trim().to_owned(),
        };
    }
    if let Some(rest) = text.strip_prefix("%continue ") {
        return Notification::Continue {
            pane_id: rest.trim().to_owned(),
        };
    }
    if let Some(rest) = text.strip_prefix("%subscription-changed ")
        && let Some((meta, val)) = rest.split_once(" : ") {
            let mut parts = meta.split_whitespace();
            let name = parts.next().unwrap_or_default().to_owned();
            let session_id = parts.next().unwrap_or_default().to_owned();
            let window_id = parts.next().unwrap_or_default().to_owned();
            let _window_idx = parts.next();
            let pane_id = parts.next().unwrap_or_default().to_owned();
            return Notification::SubscriptionChanged {
                name,
                session_id,
                window_id,
                pane_id,
                value: val.to_owned(),
            };
        }
    if let Some(rest) = text.strip_prefix("%window-add ") {
        return Notification::WindowAdd {
            window_id: rest.trim().to_owned(),
        };
    }
    if let Some(rest) = text.strip_prefix("%window-close ") {
        return Notification::WindowClose {
            window_id: rest.trim().to_owned(),
        };
    }
    if let Some(rest) = text.strip_prefix("%window-renamed ")
        && let Some((wid, name)) = rest.split_once(' ') {
            return Notification::WindowRenamed {
                window_id: wid.to_owned(),
                name: name.to_owned(),
            };
        }
    if let Some(rest) = text.strip_prefix("%window-pane-changed ")
        && let Some((wid, pid)) = rest.split_once(' ') {
            return Notification::WindowPaneChanged {
                window_id: wid.to_owned(),
                pane_id: pid.to_owned(),
            };
        }
    if let Some(rest) = text.strip_prefix("%layout-change ") {
        let mut parts = rest.split_whitespace();
        if let (Some(wid), Some(layout)) = (parts.next(), parts.next()) {
            return Notification::LayoutChange {
                window_id: wid.to_owned(),
                layout: layout.to_owned(),
            };
        }
    }
    if let Some(rest) = text.strip_prefix("%session-changed ")
        && let Some((sid, name)) = rest.split_once(' ') {
            return Notification::SessionChanged {
                session_id: sid.to_owned(),
                name: name.to_owned(),
            };
        }
    if let Some(rest) = text.strip_prefix("%session-renamed ") {
        return Notification::SessionRenamed {
            name: rest.to_owned(),
        };
    }
    if text == "%sessions-changed" {
        return Notification::SessionsChanged;
    }
    if let Some(rest) = text.strip_prefix("%session-window-changed ")
        && let Some((sid, wid)) = rest.split_once(' ') {
            return Notification::SessionWindowChanged {
                session_id: sid.to_owned(),
                window_id: wid.to_owned(),
            };
        }
    if let Some(rest) = text.strip_prefix("%pane-mode-changed ") {
        return Notification::PaneModeChanged {
            pane_id: rest.trim().to_owned(),
        };
    }
    if text == "%exit" {
        return Notification::Exit { reason: None };
    }
    if let Some(rest) = text.strip_prefix("%exit ") {
        return Notification::Exit {
            reason: Some(rest.to_owned()),
        };
    }
    if let Some(rest) = text.strip_prefix("%message ") {
        return Notification::Message {
            text: rest.to_owned(),
        };
    }
    if let Some(rest) = text.strip_prefix("%config-error ") {
        return Notification::ConfigError {
            text: rest.to_owned(),
        };
    }

    Notification::Other {
        raw: text.into_owned(),
    }
}

fn split_once_colon_sep(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let needle = b" : ";
    let pos = bytes.windows(needle.len()).position(|w| w == needle)?;
    let left = bytes.get(..pos)?;
    let right = bytes.get(pos.saturating_add(needle.len())..)?;
    Some((left, right))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn decodes_reply_containing_literal_percent_lines() {
        let mut dec = FrameDecoder::new();
        assert!(dec.feed_line(b"%begin 1700000000 7 0").is_none());
        assert!(dec.in_block());
        // Must NOT be mistaken for an async notification or terminator!
        assert!(dec.feed_line(b"%output %0 fake line").is_none());
        assert!(dec.feed_line(b"%end 1700000000 99 0").is_none());
        assert!(dec.feed_line(b"%end 1700000000 7 1").is_none());
        assert!(dec.feed_line(b"%end 1700000000 7 0 trailing").is_none());
        let frame = dec.feed_line(b"%end 1700000000 7 0").unwrap();
        assert!(!dec.in_block());

        assert!(matches!(
            frame,
            ControlFrame::Reply(ref reply)
                if reply.ok
                    && reply.header.number == 7
                    && reply.text() == "%output %0 fake line\n%end 1700000000 99 0\n%end 1700000000 7 1\n%end 1700000000 7 0 trailing"
        ));
    }

    #[test]
    fn decodes_error_reply_and_notifications() {
        let mut dec = FrameDecoder::new();
        assert!(dec.feed_line(b"%begin 10 1 0").is_none());
        assert!(dec.feed_line(b"can't find pane: %99").is_none());
        let err = dec.feed_line(b"%error 10 1 0").unwrap();
        assert!(matches!(err, ControlFrame::Reply(r) if !r.ok && r.text() == "can't find pane: %99"));

        let out = dec.feed_line(b"%output %3 hello\\015\\012").unwrap();
        assert_eq!(
            out,
            ControlFrame::Notification(Notification::Output {
                pane_id: "%3".to_owned(),
                data: b"hello\r\n".to_vec(),
            })
        );

        let ext = dec.feed_line(b"%extended-output %3 12 : ok\\012").unwrap();
        assert_eq!(
            ext,
            ControlFrame::Notification(Notification::ExtendedOutput {
                pane_id: "%3".to_owned(),
                age_ms: 12,
                data: b"ok\n".to_vec(),
            })
        );

        let sub = dec
            .feed_line(b"%subscription-changed cmd $0 @1 0 %3 : cargo")
            .unwrap();
        assert_eq!(
            sub,
            ControlFrame::Notification(Notification::SubscriptionChanged {
                name: "cmd".to_owned(),
                session_id: "$0".to_owned(),
                window_id: "@1".to_owned(),
                pane_id: "%3".to_owned(),
                value: "cargo".to_owned(),
            })
        );

        assert_eq!(
            dec.feed_line(b"%pause %3").unwrap(),
            ControlFrame::Notification(Notification::Pause {
                pane_id: "%3".to_owned()
            })
        );
        assert_eq!(
            dec.feed_line(b"%continue %3").unwrap(),
            ControlFrame::Notification(Notification::Continue {
                pane_id: "%3".to_owned()
            })
        );
    }

    proptest! {
        #[test]
        fn decoder_never_panics_on_arbitrary_lines(lines in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..128), 0..32)) {
            let mut dec = FrameDecoder::new();
            for line in lines {
                let _ = dec.feed_line(&line);
            }
        }
    }
}
