//! Octal unescaping for `tmux -C` `%output` payloads and safe argument quoting.

/// Unescape a `tmux` control-mode `%output` / `%extended-output` byte slice.
///
/// In control mode, `tmux` encodes every byte `< 0x20` and `\` (`0x5c`) as `\ooo`
/// (three ASCII octal digits). Invalid or truncated escape sequences are preserved
/// verbatim so arbitrary input can never panic or drop bytes silently.
#[must_use]
pub fn unescape_octal(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut iter = input.iter().copied();

    while let Some(b) = iter.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }

        // Peek up to 3 octal digits using a cloned iterator (zero indexing).
        let mut peek = iter.clone();
        match (peek.next(), peek.next(), peek.next()) {
            (Some(d1), Some(d2), Some(d3))
                if is_octal(d1) && is_octal(d2) && is_octal(d3) =>
            {
                let val = (u16::from(d1 - b'0') * 64)
                    + (u16::from(d2 - b'0') * 8)
                    + u16::from(d3 - b'0');
                if val <= u16::from(u8::MAX) {
                    out.push(val as u8);
                    iter = peek;
                } else {
                    out.push(b'\\');
                }
            }
            _ => {
                out.push(b'\\');
            }
        }
    }

    out
}

#[inline]
const fn is_octal(b: u8) -> bool {
    b >= b'0' && b <= b'7'
}

/// Escape raw bytes into `tmux` octal form (useful for tests and replay).
#[must_use]
pub fn escape_octal(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    for &b in input {
        if b < 0x20 || b == b'\\' {
            out.push(b'\\');
            out.push(b'0' + (b >> 6));
            out.push(b'0' + ((b >> 3) & 0x07));
            out.push(b'0' + (b & 0x07));
        } else {
            out.push(b);
        }
    }
    out
}

/// Quote a single argument for `tmux` command parsing over control mode.
///
/// Uses single quotes whenever possible (tmux treats single-quoted text strictly
/// literally with no escape expansion). Single quotes themselves are spliced via
/// `'\''`, and control characters (CR/LF/NUL/ESC/tab) use tmux double-quote escapes
/// so a single control-mode line never splits into multiple commands.
#[must_use]
pub fn quote_tmux_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_owned();
    }

    let safe_bare = arg
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':' | b'%' | b'@' | b'$' | b'='));
    if safe_bare {
        return arg.to_owned();
    }

    let has_ctl = arg.bytes().any(|b| b < 0x20 || b == 0x7f);
    if !has_ctl {
        let mut out = String::with_capacity(arg.len() + 2);
        out.push('\'');
        for ch in arg.chars() {
            if ch == '\'' {
                out.push_str("'\\''");
            } else {
                out.push(ch);
            }
        }
        out.push('\'');
        return out;
    }

    // Fall back to double quotes with explicit escaping for control bytes.
    let mut out = String::with_capacity(arg.len() + 4);
    out.push('"');
    for b in arg.bytes() {
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'$' => out.push_str("\\$"),
            b'\r' => out.push_str("\\r"),
            b'\n' => out.push_str("\\n"),
            b'\t' => out.push_str("\\t"),
            b'\x1b' => out.push_str("\\e"),
            0..=0x1f | 0x7f => {
                out.push('\\');
                out.push(char::from(b'0' + (b >> 6)));
                out.push(char::from(b'0' + ((b >> 3) & 0x07)));
                out.push(char::from(b'0' + (b & 0x07)));
            }
            _ => out.push(char::from(b)),
        }
    }
    out.push('"');
    out
}

/// Convert arbitrary bytes into tmux `send-keys -H` hex token arguments.
#[must_use]
pub fn bytes_to_hex_args(bytes: &[u8]) -> Vec<String> {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn unescapes_octal_sequences_and_preserves_utf8() {
        let raw = b"hi\\015\\012\\033[31mred\\033[0m\\134done";
        assert_eq!(
            unescape_octal(raw),
            b"hi\r\n\x1b[31mred\x1b[0m\\done"
        );
        // UTF-8 multibyte bytes pass straight through
        let utf8 = "hello 🚀\\012".as_bytes();
        assert_eq!(unescape_octal(utf8), "hello 🚀\n".as_bytes());
    }

    #[test]
    fn malformed_escapes_never_panic() {
        assert_eq!(unescape_octal(b"\\"), b"\\");
        assert_eq!(unescape_octal(b"\\0"), b"\\0");
        assert_eq!(unescape_octal(b"\\01"), b"\\01");
        assert_eq!(unescape_octal(b"\\777"), b"\\777");
        assert_eq!(unescape_octal(b"\\xyz"), b"\\xyz");
    }

    #[test]
    fn quotes_arguments_safely() {
        assert_eq!(quote_tmux_arg(""), "''");
        assert_eq!(quote_tmux_arg("%12"), "%12");
        assert_eq!(quote_tmux_arg("echo hi"), "'echo hi'");
        assert_eq!(quote_tmux_arg("it's"), "'it'\\''s'");
        assert_eq!(quote_tmux_arg("a\nb"), "\"a\\nb\"");
        assert_eq!(quote_tmux_arg("echo $HOME"), "'echo $HOME'");
    }

    proptest! {
        #[test]
        fn octal_roundtrip(data in proptest::collection::vec(any::<u8>(), 0..512)) {
            let enc = escape_octal(&data);
            let dec = unescape_octal(&enc);
            prop_assert_eq!(dec, data);
        }

        #[test]
        fn unescape_never_panics_on_arbitrary_bytes(data in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = unescape_octal(&data);
        }
    }
}
