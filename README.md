<p align="left">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-wordmark-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/logo-wordmark.svg">
    <img alt="muxpilot logo" src="docs/assets/logo-wordmark.svg" width="320">
  </picture>
</p>

> **The native `tmux -C` flight controller for AI agents** — panic-hardened **Rust core**, **41× faster** control-mode transport, race-free **OSC 133** completion, **40× token folding**, default-on **secret redaction**, **SHA-256 approval locking**, **SSH `ControlMaster`** remote targets, a **live-SSE tablet companion bridge**, and **out-of-process Python plugins**.

[![CI](https://github.com/themaker00001/muxpilot/actions/workflows/ci.yml/badge.svg)](https://github.com/themaker00001/muxpilot/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/themaker00001/muxpilot?color=c24e17)](https://github.com/themaker00001/muxpilot/releases)
[![Pages](https://github.com/themaker00001/muxpilot/actions/workflows/pages.yml/badge.svg)](https://themaker00001.github.io/muxpilot/)
[![License: MIT](https://img.shields.io/badge/license-MIT-1b6b4a.svg)](#license)

**Live Interactive Site:** [themaker00001.github.io/muxpilot](https://themaker00001.github.io/muxpilot/) — explore the architecture pipeline, live benchmarks, token folder & secret redactor playground, approval-digest simulator, SVG logo kit, and integration configs.

---

## Why `muxpilot`?

Most terminal MCP servers fork a fresh `tmux` subprocess per call, poll raw screens with `sleep`, dump thousands of tokens of repetitive logs back into the LLM, leak secrets into context, and blindly inject `y\n` into prompts.

`muxpilot` replaces that entire pattern with a single **4.0 MB** stripped Rust binary:

| Capability | `muxpilot` | Typical `tmux` MCP |
|---|---|---|
| Transport | Persistent **`tmux -C`** (`ignore-size`, `pause-after`) | Forked CLI subprocesses |
| Median command latency (`tmux 3.4`) | **138 µs** (**41.18× faster**) | 5,683 µs |
| Completion detection | Race-free **`OSC 133`** monotonic counter + 5 layers | `sleep` / screen polling |
| Output token efficiency | **`since_seq` deltas + folding (40.15× smaller)** | Raw `capture-pane` dump |
| Secret protection | **Default-on secret redaction** before LLM context | None |
| Approval safety | **SHA-256 screen-digest lock** under per-pane send lock | Blind `send-keys y Enter` |
| Remote hosts & Termux | **SSH `ControlMaster`** + ARM64 cross-compile | Local only |
| Tablet monitoring | Built-in **`muxpilot web`** responsive companion UI | None |
| Extensibility | **Crash-isolated Python plugins** (Unix-socket NDJSON) | None |
| Panic safety | `#![deny(unwrap_used, expect_used, panic, indexing_slicing)]` + `catch_unwind` | Unchecked |

---

## Measured Benchmarks (`tmux 3.4`, release build `4.0M`)

Reproducible via `./target/release/muxpilot bench --iters 300 --json-out benchmarks/results/latest.json`:

| Metric | Measured Result |
|---|---|
| `tmux -C` latency (p50 / p95 / p99) | **138 µs** / 250 µs / 663 µs |
| Oneshot CLI latency (p50 / p95 / p99) | 5,683 µs / 7,739 µs / 9,539 µs |
| Control-mode speedup (p50) | **41.18×** |
| Token folding (300 pass + 1 fail test) | 3,132 → 78 approx tokens (**40.15×** smaller, failure preserved) |
| Secret redaction | 3/3 masked (`aws_key`, `github_token`, `url_password`), benign text kept |
| 50,000-line flood test | 480 ms, bounded at 5,000 lines, post-flood ping **472 µs**, `osc133` exit `0` |
| Contained panics | `0` |

---

## Architecture

```mermaid
flowchart TB
    subgraph Clients["Clients & Integrations"]
        MCP["MCP Client (Claude / Antigravity / Codex)"]
        CLI["muxpilot CLI"]
        WEB["Tablet Companion UI (muxpilot web)"]
        PY["Python Plugins (Unix-socket NDJSON)"]
    end

    subgraph Core["muxpilot Rust Core (panic = unwind, zero unwrap/expect)"]
        ENG["MuxPilotEngine (Slots + Borrow + Send Locks)"]
        PROBE["PlatformProbe (Linux /proc + tcgetattr)"]
        VT["muxpilot-vt (vte Ring + OSC 133 + Folder + Redactor)"]
        REC["FlightRecorder (Bounded NDJSON Trace)"]
        CM["ControlModeClient (tmux -C + Flow Control)"]
        SUP["PluginHost Watchdog"]
    end

    TMUX["Local tmux OR Remote SSH ControlMaster tmux"]

    MCP <-->|stdio JSON-RPC 2.0| ENG
    CLI <--> ENG
    WEB <-->|HTTP/1.1 + Bearer Auth| ENG
    PY <-->|NDJSON| SUP
    SUP <--> ENG
    ENG --> PROBE
    ENG --> CM
    CM -->|"%output bytes"| VT
    VT --> ENG
    ENG -.-> REC
    CM <-->|"stdin/stdout pipe"| TMUX
```

### Workspace Layout

- **`crates/muxpilot-proto`** — Pure, zero-`unsafe`, zero-panic `tmux -C` wire parser (`%begin`/`%end`/`%error`, octal `%output`, `%extended-output`, `%pause`/`%continue`, `%subscription-changed`), version capability matrix (`3.2`–`3.8a+`, including the `tmux 3.5a` `new-window` → `splitw ; breakp` crash workaround), and hex-literal `send-keys` builders.
- **`crates/muxpilot-vt`** — Bounded per-pane VT ring buffer powered by `vte`, alternate-screen detection (`?1049h`/`?47h`), monotonic `seq` delta cursors, race-free `osc133_finished_count`, semantic classifier (`idle_shell`, `running`, `waiting_for_input`, `permission_prompt`, `alternate_screen_tui`, `dead`), token folder, and default-on secret redactor.
- **`crates/muxpilot-core`** — Persistent `ControlModeClient` (`-f ignore-size`, `pause-after` flow control, graceful detach), **SSH `ControlMaster`** transport (`SshTarget` with flag-injection validation & POSIX quoting), Linux `/proc` + `tcgetattr` PTY readiness probe, subshell-proof bash/zsh/fish OSC 133 hooks, slot ownership + `borrow` protection, SHA-256 approval-digest lock, `FlightRecorder`, zero-dependency **`web`** tablet companion bridge, and Unix-socket NDJSON **`PluginHost`**.
- **`crates/muxpilot-mcp`** — Compact 14-tool default stdio MCP server (+2 opt-in advanced tools: `tmux_raw`, `plugin_call`).
- **`crates/muxpilot-cli`** — Single stripped binary (`muxpilot mcp | web | info | exec | panes | state | bench | doctor | register`).
- **`plugins/python-sdk`** — Zero-dependency async Python SDK (`muxpilot_sdk`) + examples (`smart_reducer.py`, `event_notifier.py`, `termux_notifier.py`).
- **`docs/`** — Interactive GitHub Pages showcase & documentation frontend.
- **`scripts/build-termux.sh`** — Cross-compilation helper for ARM64 Linux and Android Termux.

---

## Quick Start

### 1. Install (Prebuilt Binary or Source)

One-line install with SHA-256 checksum verification (`linux-x86_64`, `linux-arm64`, `darwin-arm64`):

```bash
curl -fsSL https://raw.githubusercontent.com/themaker00001/muxpilot/main/scripts/install.sh | bash
muxpilot doctor
muxpilot register --client claude
```

Or build from source (requires Rust 1.85+ / 2024 edition and `tmux` `3.2+`; `3.4` verified live):

```bash
git clone https://github.com/themaker00001/muxpilot.git
cd muxpilot
cargo build --release
```

### 2. Diagnostics, Self-Registration & Config (`v0.2.0`)

```bash
# Check tmux, ssh, python3, optional adb, and config status
muxpilot doctor

# Safely merge into Claude Code, Cursor, Codex, or Antigravity (creates .bak backup)
muxpilot register --client claude
muxpilot register --client cursor --project
muxpilot register --client antigravity --advanced --dry-run
```

Optional `~/.config/muxpilot/config.toml` (override with `MUXPILOT_CONFIG` or `--config`):

```toml
[defaults]
session = "agents"
redact_default = true
fold_default = true

[targets.homelab]
host = "dev@100.64.0.10"
ssh_options = ["-p", "2222"]
session = "work"

[[plugins]]
name = "smart_reducer"
command = "python3"
args = ["plugins/examples/smart_reducer.py"]
max_restarts = 3
```

Verify everything against isolated temporary `tmux` sockets:

```bash
cargo clippy --workspace --lib --bins -- -D warnings
cargo test --workspace
python3 -m unittest discover -s plugins/tests -v
./target/release/muxpilot bench --iters 300
```

### 3. Connect to an MCP Client

**Claude Code (`~/.claude/settings.json`) / Cursor / Codex / Antigravity:**

```json
{
  "mcpServers": {
    "muxpilot": {
      "command": "/absolute/path/to/muxpilot/target/release/muxpilot",
      "args": ["mcp"]
    }
  }
}
```

To enable `tmux_raw` and `plugin_call` (plus auto-launch a Python plugin):

```json
{
  "mcpServers": {
    "muxpilot": {
      "command": "/absolute/path/to/muxpilot/target/release/muxpilot",
      "args": [
        "--plugin-socket", "/tmp/muxpilot-plugins.sock",
        "mcp", "--advanced",
        "--plugin", "smart_reducer:/path/to/muxpilot/plugins/examples/smart_reducer.py"
      ]
    }
  }
}
```

### 4. Direct CLI

```bash
# Show detected tmux version, capabilities, and plugins
./target/release/muxpilot info

# Execute a bare command in slot 1 (with OSC 133 exit code, folding, redaction)
./target/release/muxpilot exec --slot 1 "cargo test"

# Inspect semantic + kernel TTY state
./target/release/muxpilot state --slot 1
```

### 5. Remote SSH (`ControlMaster`) — Linux Servers or Android Termux

```bash
# Control a remote Linux server over a single multiplexed SSH + tmux -C pipe
./target/release/muxpilot --ssh-host dev@my-server info

# Control Android Termux running sshd on port 8022
./target/release/muxpilot \
  --ssh-host u0_a123@100.64.0.9 \
  --ssh-opt=-p --ssh-opt=8022 \
  exec "ls -la"
```

### 6. Tablet Companion Web Bridge

```bash
# Safe loopback default
./target/release/muxpilot web --bind 127.0.0.1:7878

# LAN / Tailscale access protected by bearer token
MUXPILOT_WEB_TOKEN="replace-with-strong-secret" \
  ./target/release/muxpilot web --bind 0.0.0.0:7878
```

### 7. Write a Python Plugin (Crash-Isolated)

Plugins run out-of-process over a Unix-domain NDJSON socket. If a plugin crashes or hangs, `muxpilot` isolates the timeout and restarts it automatically without dropping your `tmux` sessions.

```python
import asyncio
from muxpilot_sdk import MuxPilotPlugin

plugin = MuxPilotPlugin(name="my_plugin")

@plugin.on("osc133")
def on_osc133(data: dict) -> None:
    event = data.get("event", {})
    if event.get("mark") == "command_finished" and event.get("exit_code") not in (None, 0):
        print(f"Pane {data['pane_id']} exited with {event['exit_code']}")

@plugin.method("ping")
def ping(_params: dict) -> dict:
    return {"ok": True}

asyncio.run(plugin.run())
```

See [`plugins/examples/`](plugins/examples/) for:
- `smart_reducer.py` — custom pytest/log folder callable via `plugin_call`
- `event_notifier.py` — OSC 133 event ring & summary
- `termux_notifier.py` — calls `termux-notification` (or `MUXPILOT_WEBHOOK_URL`) on non-zero exits
- `android_adb.py` — opt-in Android automation over official Wireless Debugging / ADB (`open_app`, compact `ui_tree`, `ui_inspect`, **SHA-256 `tap_locked`**, `swipe`, `type_text`, `keyevent`, `logcat_tail`, `device_status`); unit-tested in `plugins/tests/test_android_adb.py`

### 8. Android Termux / ARM64 Build

```bash
./scripts/build-termux.sh aarch64-unknown-linux-musl
# or build natively inside Termux:
# pkg install rust tmux && cargo build --release
```

---

## Security & Safety Guarantees

1. **Zero-panic runtime discipline:** All workspace crates enforce `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing, clippy::todo, clippy::unimplemented, clippy::dbg_macro)]` and compile with `panic = "unwind"` + `catch_unwind` containment.
2. **Default-on secret redaction (floor, not guarantee):** Strips ANSI CSI/OSC escapes before matching, masks AWS, GitHub, OpenAI/Anthropic, Google, Slack, JWT, Bearer, URL-embedded passwords, credential assignments, streaming multi-line PEM private keys across `seq` boundaries, and conservative high-entropy unprefixed tokens (skipping lowercase hex SHAs), plus supports caller-supplied custom regexes via `redact_secrets_with_custom`. Treat this as a **defense-in-depth floor**: regex/entropy cannot guarantee 100% recall on arbitrary custom formats, unlabelled low-entropy passwords, or encoded payloads.
3. **SHA-256 approval-digest lock (hardened, not kernel-atomic):** `approval_inspect` classifies semantic state from the exact same `capture-pane` snapshot it hashes. `approval_respond` validates the 64-char hex digest, refuses dead panes, performs a 90 ms double-capture stability check (blocking mid-flight flicker/redraws and logging `approval_flicker_blocked`), and sends key + CR (`0x0d`) in a **single** `send-keys -H` command (one `tmux -C` reply, no inter-command gap). Because `tmux` has no atomic PTY compare-and-swap against asynchronous app writes, this sharply narrows — rather than mathematically eliminates — TOCTOU races; true zero-TOCTOU approvals require structured out-of-band agent-harness permission callbacks.
4. **Strict slot ownership & persistence:** Created panes are tagged with `@muxpilot_owner`, `@muxpilot_slot`, and `@muxpilot_kind`. Human panes are never clobbered or killed; `borrow`ed panes are released with zero keys sent.
5. **SSH option-injection defense:** `SshTarget::validate` rejects hosts starting with `-` or containing whitespace/control bytes, and all remote tmux arguments use strict POSIX single-quoting.
6. **Web bridge hardening (and transport limits):** `muxpilot web` **fails closed** if bound to a non-loopback address without a non-empty bearer token, validates exact `Origin` host matching across all `/api/*` routes (blocking `null` and lookalike hosts like `localhost.evil.com`), restricts `?token=` strictly to `GET /api/stream` (for `EventSource`), enforces `10 s` read / `5 s` write timeouts, `16 KiB` header cap, rejects chunked transfer encoding, caps concurrent connections (`64`) and SSE streams (`16`), and emits `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and `CSP` headers. **Threat-model note:** `muxpilot web` speaks plain HTTP without built-in TLS—always put LAN/remote access behind **Tailscale/WireGuard, SSH port-forwarding, or a TLS reverse proxy** rather than exposing it to untrusted networks.
7. **Hex-literal `send-keys -H`:** Literal text can never be misinterpreted as tmux key names like `C-c` or expanded by the local shell.
8. **Plugin socket auth, framing & backpressure:** `PluginHost` creates the Unix socket with mode `0600`, issues a per-host CSPRNG `MUXPILOT_PLUGIN_TOKEN` verified in constant time during `hello` (within a `5 s` handshake timeout), rejects unregistered names and duplicate connections, caps inbound/outbound NDJSON frames at `1 MiB` (events to `FlightRecorder` at `16 KiB`), caps connections (`32`) and pending RPCs (`64`), uses non-blocking `try_send` backpressure (`dropped_events` tracked in `PluginStatus`), and redirects plugin stdio to `/dev/null` to avoid 64 KiB pipe deadlocks. **Trust boundary:** Out-of-process plugins isolate crashes/panics, **not** OS-level privileges—only run plugins you trust (no seccomp/container sandbox is implied).
9. **Opt-in `--advanced` MCP guardrails:** `tmux_raw` and `plugin_call` are disabled by default. When enabled, `tmux_raw` rejects empty, `> 4 KiB`, or CR/LF/NUL-bearing commands (preventing control-mode command injection), records invocations in `FlightRecorder`, and redacts output by default; `plugin_call` validates safe identifiers (`[A-Za-z0-9_.-]`, `<= 64` chars), bounds params (`256 KiB`), and clamps timeouts (`50 ms`–`30 s`). Both remain **high-trust escape hatches** (`tmux_raw` can still run arbitrary single-line tmux commands).

---

## Roadmap

- [x] **Phase 0–6:** Rust `tmux -C` engine, VT ring buffer, OSC 133 hooks, kernel PTY probe, slot safety, secret redaction, flight recorder, 14-tool MCP server, Python SDK, live `tmux 3.4` benchmark suite
- [x] **Phase 7:** SSH `ControlMaster` remote targets, responsive `muxpilot web` tablet companion bridge, Android Termux notifier plugin, ARM64 cross-compile helper, GitHub Actions CI + Pages frontend
- [x] **Phase 8:** Real-time **SSE streaming** (`GET /api/stream`) for `muxpilot web`, opt-in **`android_adb.py`** plugin with SHA-256 `tap_locked` + mocked unit tests, **macOS `proc_name` / `termios` `PlatformProbe`**, live **Python plugin crash → watchdog restart** test, and multi-platform **GitHub Release** workflow (`linux-x86_64`, `linux-arm64`, `darwin-arm64`)
- [x] **v0.2.0:** SVG logo kit (`docs/assets/logo*.svg`), **`muxpilot doctor`**, **`muxpilot register`**, **`config.toml`** named targets/plugins, **slot rehydration across reconnects**, **post-Enter `accepted` verification**, exponential-backoff reconnect helper, web CSRF/connection-cap hardening, `scripts/install.sh`, and cross-OS **`ubuntu-24.04` + `macos-latest`** CI matrix
- [ ] **Next:** Live `tmux 3.8+` native monitor (`set-hook -B` / `wait-for -E`) integration tests, `agent-grid` multi-pane layout helper, head-to-head external `tmux` MCP benchmarks

---

## License

MIT © 2026 [themaker00001](https://github.com/themaker00001)
