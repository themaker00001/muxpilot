# muxpilot

Native `tmux -C` flight controller for AI agents — **Rust core** with **out-of-process Python plugins**, zero-panic guardrails, kernel PTY readiness, race-free OSC 133 completion, token-budgeted differential reads, secret redaction, SHA-256 approval locking, and a flight recorder.

## Verified Benchmarks (`tmux 3.4`, release build `3.8M`)

Measured via `./target/release/muxpilot bench --iters 300 --json-out benchmarks/results/latest.json`:

| Metric | Value |
|---|---|
| `tmux -C` latency (p50 / p95 / p99) | **138 µs** / 250 µs / 663 µs |
| Oneshot CLI latency (p50 / p95 / p99) | 5,683 µs / 7,739 µs / 9,539 µs |
| Control-mode speedup (p50) | **41.18×** |
| Token folding (300 passing + 1 failing test) | 3,132 → 78 approx tokens (**40.15×** smaller, failure preserved) |
| Secret redaction | 3/3 masked, benign context preserved |
| 50,000-line flood test | 480 ms, bounded at 5,000 lines, post-flood ping **472 µs**, `osc133` exit `0` |
| Contained panics | `0` |

## Architecture

- **`crates/muxpilot-proto`** — Pure, zero-`unsafe`, zero-panic `tmux -C` frame decoder (`%begin`/`%end`/`%error`, octal `%output`, `%extended-output`, `%pause`/`%continue`, `%subscription-changed`), version capability matrix (`3.2`–`3.8a+`, including `3.5a` `new-window` rewrite), and hex-literal command builders.
- **`crates/muxpilot-vt`** — Bounded per-pane VT ring buffer (`vte`), alternate-screen tracking, monotonic `seq` delta cursors & race-free `osc133_finished_count`, semantic state classifier, token-folding reducer, and default-on secret redactor.
- **`crates/muxpilot-core`** — Persistent `ControlModeClient` actor (`ignore-size`, `pause-after` flow control, clean detach), Linux `/proc` + `tcgetattr` PTY readiness probe, subshell-proof bash/zsh/fish OSC 133 hooks, slot ownership + `borrow` safety, SHA-256 approval-digest send lock, `FlightRecorder`, and Unix-socket NDJSON `PluginHost`.
- **`crates/muxpilot-mcp`** — Compact 14-tool default stdio MCP server (+2 opt-in advanced tools: `tmux_raw`, `plugin_call`).
- **`crates/muxpilot-cli`** — Single stripped `3.8M` binary (`muxpilot mcp|info|exec|panes|state|bench`).
- **`plugins/python-sdk`** — Zero-dependency async Python SDK (`muxpilot_sdk`) plus example plugins (`smart_reducer.py`, `event_notifier.py`).

## Panic Safety

All runtime crates enforce `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing, clippy::todo, clippy::unimplemented, clippy::dbg_macro)]` and compile with `panic = "unwind"` so actor boundaries (`catch_unwind` + `JoinHandle::is_panic()`) contain and log faults without dropping attached `tmux` sessions.

## Usage

```bash
# Build & test
cargo test --workspace
cargo clippy --workspace --lib --bins -- -D warnings
cargo build --release

# Run reproducible live tmux benchmark
./target/release/muxpilot bench --iters 300 --json-out benchmarks/results/latest.json

# Run as MCP stdio server (14 default tools)
./target/release/muxpilot mcp

# Run with opt-in advanced tools + Python plugin
./target/release/muxpilot --plugin-socket /tmp/mp-plugins.sock mcp --advanced \
  --plugin smart_reducer:plugins/examples/smart_reducer.py
```

## MCP Client Config Example

```json
{
  "mcpServers": {
    "muxpilot": {
      "command": "/home/antigravity/muxpilot/target/release/muxpilot",
      "args": ["mcp"]
    }
  }
}
```
