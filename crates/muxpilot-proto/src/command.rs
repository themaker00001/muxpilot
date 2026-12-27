//! Safe, version-aware `tmux` command builders for control mode.

use crate::escape::{bytes_to_hex_args, quote_tmux_arg};
use crate::version::Capabilities;

/// Format a list of command arguments into a single control-mode protocol line.
#[must_use]
pub fn format_command(args: &[&str]) -> String {
    let mut out = String::new();
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&quote_tmux_arg(arg));
    }
    out
}

/// Build a command line that safely creates a new window (rewriting `new-window`
/// to `split-window ; break-pane` on `tmux 3.5a` to avoid its control-mode crash).
#[must_use]
pub fn build_new_window(
    caps: &Capabilities,
    target_session: Option<&str>,
    name: Option<&str>,
    detached: bool,
    print_format: Option<&str>,
) -> String {
    if caps.rewrite_neww_as_split_break {
        // Do NOT pass -d to splitw: without selecting the new pane first,
        // the chained `breakp` would tear out the user's active pane instead.
        let mut parts = vec!["splitw".to_owned()];
        if let Some(t) = target_session {
            parts.push("-t".to_owned());
            parts.push(quote_tmux_arg(t));
        }
        parts.push(";".to_owned());
        parts.push("breakp".to_owned());
        if detached {
            parts.push("-d".to_owned());
        }
        if let Some(n) = name {
            parts.push("-n".to_owned());
            parts.push(quote_tmux_arg(n));
        }
        if let Some(f) = print_format {
            parts.push("-P".to_owned());
            parts.push("-F".to_owned());
            parts.push(quote_tmux_arg(f));
        }
        return parts.join(" ");
    }

    let mut args = vec!["new-window"];
    if detached {
        args.push("-d");
    }
    if let Some(t) = target_session {
        args.push("-t");
        args.push(t);
    }
    if let Some(n) = name {
        args.push("-n");
        args.push(n);
    }
    if let Some(f) = print_format {
        args.push("-P");
        args.push("-F");
        args.push(f);
    }
    format_command(&args)
}

/// Build a `send-keys` command sending raw literal bytes via `-H` (hex).
///
/// Using `-H` guarantees that control characters, quotes, `$VARS`, Unicode,
/// and tmux key-name strings like `"C-c"` are delivered strictly literally.
#[must_use]
pub fn build_send_literal_bytes(target_pane: &str, bytes: &[u8]) -> String {
    let mut out = format!("send-keys -t {} -H", quote_tmux_arg(target_pane));
    for hex in bytes_to_hex_args(bytes) {
        out.push(' ');
        out.push_str(&hex);
    }
    out
}

/// Build a `send-keys` command sending symbolic tmux key names (e.g. `["C-c"]`, `["Enter"]`).
#[must_use]
pub fn build_send_key_names(target_pane: &str, keys: &[&str]) -> String {
    let mut out = format!("send-keys -t {}", quote_tmux_arg(target_pane));
    for key in keys {
        out.push(' ');
        out.push_str(&quote_tmux_arg(key));
    }
    out
}

/// Build a `refresh-client -f` flag string for control-mode configuration.
#[must_use]
pub fn build_refresh_flags(flags: &str) -> String {
    format_command(&["refresh-client", "-f", flags])
}

/// Build a `refresh-client -A` command to pause/continue/toggle a pane's `%output`.
#[must_use]
pub fn build_pane_flow_action(pane_id: &str, action: &str) -> String {
    let spec = format!("{pane_id}:{action}");
    format_command(&["refresh-client", "-A", &spec])
}

/// Build a `refresh-client -B` format subscription command.
#[must_use]
pub fn build_subscription(name: &str, target: &str, fmt: &str) -> String {
    let spec = format!("{name}:{target}:{fmt}");
    format_command(&["refresh-client", "-B", &spec])
}

/// Build a `capture-pane` command printing captured lines directly to control-mode reply.
#[must_use]
pub fn build_capture_pane(
    target_pane: &str,
    start_line: Option<i64>,
    end_line: Option<i64>,
    join_wrapped: bool,
    include_escapes: bool,
) -> String {
    let mut parts = vec![
        "capture-pane".to_owned(),
        "-p".to_owned(),
        "-t".to_owned(),
        quote_tmux_arg(target_pane),
    ];
    if join_wrapped {
        parts.push("-J".to_owned());
    }
    if include_escapes {
        parts.push("-e".to_owned());
    }
    if let Some(s) = start_line {
        parts.push("-S".to_owned());
        parts.push(s.to_string());
    }
    if let Some(e) = end_line {
        parts.push("-E".to_owned());
        parts.push(e.to_string());
    }
    parts.join(" ")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::version::TmuxVersion;

    #[test]
    fn rewrites_neww_on_tmux_35a_only() {
        let c34 = TmuxVersion::parse("tmux 3.4").unwrap().capabilities();
        let c35a = TmuxVersion::parse("tmux 3.5a").unwrap().capabilities();

        assert!(build_new_window(&c34, Some("work"), Some("logs"), true, Some("#{pane_id}"))
            .starts_with("new-window -d"));
        let c35_cmd = build_new_window(&c35a, Some("work"), Some("logs"), true, Some("#{pane_id}"));
        assert!(
            c35_cmd.starts_with("splitw -t work ; breakp -d"),
            "3.5a rewrite must not pass -d to splitw: {c35_cmd}"
        );
    }

    #[test]
    fn literal_bytes_use_hex_mode() {
        let cmd = build_send_literal_bytes("%5", b"C-c");
        assert_eq!(cmd, "send-keys -t %5 -H 43 2d 63");
    }
}
