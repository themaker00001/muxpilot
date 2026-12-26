//! Kernel-level PTY and process readiness probing.
//!
//! Uses `/proc` and `tcgetattr` on Linux to inspect canonical/echo flags and
//! foreground process state without guessing from screen text.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// Snapshot of kernel/TTY state for a pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TtyProbe {
    /// Foreground process group ID reported by the TTY (`tcgetpgrp`).
    pub foreground_pgid: Option<i32>,
    /// True when `ICANON` is set (canonical line mode).
    pub canonical: bool,
    /// True when `ECHO` is set (disabled during password prompts).
    pub echo: bool,
    /// True when the foreground process appears to be a shell.
    pub foreground_is_shell: bool,
    /// True when a shell's interactive line editor has taken the TTY (`!ICANON`).
    pub line_editor_active: bool,
    /// Foreground command name (comm), when readable.
    pub foreground_comm: Option<String>,
}

impl Default for TtyProbe {
    fn default() -> Self {
        Self {
            foreground_pgid: None,
            canonical: true,
            echo: true,
            foreground_is_shell: false,
            line_editor_active: false,
            foreground_comm: None,
        }
    }
}

/// Cross-platform abstraction for OS-level pane process & TTY readiness checks.
pub trait PlatformProbe: Send + Sync + std::fmt::Debug {
    /// Inspect the TTY device and pane shell PID.
    fn probe_pane(&self, pane_pid: u32, pane_tty: Option<&str>, foreground_cmd: Option<&str>) -> TtyProbe;
}

/// Return true if a command name matches a known interactive POSIX/modern shell.
#[must_use]
pub fn is_shell_name(cmd: &str) -> bool {
    let base = cmd.rsplit('/').next().unwrap_or(cmd).trim_start_matches('-');
    matches!(
        base,
        "sh" | "bash" | "zsh" | "fish" | "dash" | "ash" | "ksh" | "mksh" | "nu" | "csh" | "tcsh"
    )
}

/// Default platform probe using Linux `/proc` + `tcgetattr` when on Linux.
#[derive(Debug, Default)]
pub struct NativePlatformProbe;

impl PlatformProbe for NativePlatformProbe {
    fn probe_pane(&self, pane_pid: u32, pane_tty: Option<&str>, foreground_cmd: Option<&str>) -> TtyProbe {
        let mut probe = TtyProbe::default();
        if let Some(cmd) = foreground_cmd {
            probe.foreground_comm = Some(cmd.to_owned());
            probe.foreground_is_shell = is_shell_name(cmd);
        }

        #[cfg(unix)]
        {
            if let Some(tty_path) = pane_tty
                && !tty_path.is_empty()
                && let Some((canon, echo, pgid)) = unix_probe_tty(tty_path)
            {
                probe.canonical = canon;
                probe.echo = echo;
                probe.foreground_pgid = pgid;
                if let Some(p) = pgid
                    && let Some(comm) = read_comm(p)
                {
                    probe.foreground_is_shell = is_shell_name(&comm);
                    probe.foreground_comm = Some(comm);
                } else if let Some(comm) = read_comm(pane_pid as i32)
                    && probe.foreground_comm.is_none()
                {
                    probe.foreground_comm = Some(comm);
                }
            }
        }

        #[cfg(not(unix))]
        {
            let _ = (pane_pid, pane_tty);
        }

        // Line-editing shells (bash/readline, zsh/zle, fish) switch ICANON off at prompt.
        probe.line_editor_active = probe.foreground_is_shell && !probe.canonical;
        probe
    }
}

#[cfg(target_os = "linux")]
fn read_comm(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let path = format!("/proc/{pid}/comm");
    let text = std::fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn read_comm(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    unsafe extern "C" {
        fn proc_name(pid: libc::c_int, buffer: *mut libc::c_void, buffersize: u32) -> libc::c_int;
    }
    let mut buf = [0u8; 256];
    // SAFETY: proc_name writes at most buffersize bytes into buf and returns byte length (>0 on success).
    let len = unsafe { proc_name(pid as libc::c_int, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len() as u32) };
    if len <= 0 {
        return None;
    }
    let n = (len as usize).min(buf.len());
    let slice = buf.get(..n)?;
    let s = String::from_utf8_lossy(slice);
    let trimmed = s.trim_end_matches('\0').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn read_comm(_pid: i32) -> Option<String> {
    None
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn unix_probe_tty(tty_path: &str) -> Option<(bool, bool, Option<i32>)> {
    use std::ffi::CString;

    if !Path::new(tty_path).exists() {
        return None;
    }
    let cpath = CString::new(tty_path).ok()?;
    // SAFETY: Opening a local tty path with O_RDONLY | O_NOCTTY | O_NONBLOCK never acquires
    // a controlling terminal and is always closed before returning.
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_NOCTTY | libc::O_NONBLOCK) };
    if fd < 0 {
        return None;
    }

    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::tcgetattr(fd, &mut termios) };
    let pgid = unsafe { libc::tcgetpgrp(fd) };
    unsafe {
        libc::close(fd);
    }

    if rc != 0 {
        return None;
    }

    let canonical = (termios.c_lflag & libc::ICANON) != 0;
    let echo = (termios.c_lflag & libc::ECHO) != 0;
    let fg_pgid = if pgid > 0 { Some(pgid) } else { None };
    Some((canonical, echo, fg_pgid))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_shells() {
        assert!(is_shell_name("bash"));
        assert!(is_shell_name("-zsh"));
        assert!(is_shell_name("/usr/bin/fish"));
        assert!(!is_shell_name("python3"));
        assert!(!is_shell_name("vim"));
    }

    #[test]
    fn probe_missing_tty_never_panics() {
        let probe = NativePlatformProbe;
        let res = probe.probe_pane(1, Some("/dev/pts/nonexistent-9999"), Some("bash"));
        assert!(res.foreground_is_shell);
    }
}
