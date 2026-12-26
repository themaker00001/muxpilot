(() => {
  const STAGES = {
    clients: {
      crate: "crates/muxpilot-mcp · crates/muxpilot-cli · web.rs",
      title: "Unified Frontends: MCP, CLI & Tablet Companion",
      desc: "All clients drive the same MuxPilotEngine core. The MCP stdio adapter keeps context overhead lean with 14 default tools (plus opt-in tmux_raw and plugin_call), while muxpilot web serves a responsive tablet monitor with optional bearer auth.",
      fault: "Typed JSON-RPC and HTTP errors — malformed requests never stall the tmux pipe.",
      guarantee: "Identical behavior across Claude Code, Antigravity CLI, scripts, and tablet browsers.",
      wireLabel: "wire · stdio JSON-RPC 2.0",
      wire: `{
  "jsonrpc": "2.0",
  "id": 3,
  "method": "tools/call",
  "params": {
    "name": "pane_exec",
    "arguments": { "slot": 1, "command": "cargo test" }
  }
}`,
    },
    engine: {
      crate: "crates/muxpilot-core/src/engine.rs · platform.rs",
      title: "MuxPilotEngine: Slots, Ownership & Kernel Readiness",
      desc: "Assigns ergonomic slots (split, window, or borrowed) tagged with @muxpilot_owner so human panes are never clobbered. Before typing, Linux /proc and tcgetattr confirm the shell line editor is ready and not swallowing input.",
      fault: "Per-pane send locks serialize writes and enforce SHA-256 approval digests.",
      guarantee: "Borrowed user panes release with zero keys sent; symbolic C-c bypasses readiness guards.",
      wireLabel: "kernel · tcgetattr + /proc/<fg_pgid>/comm",
      wire: `{
  "pane_id": "%1",
  "slot": 1,
  "tty": {
    "foreground_comm": "bash",
    "foreground_is_shell": true,
    "canonical": false,
    "echo": true,
    "line_editor_active": true
  },
  "owner": "mp-48210"
}`,
    },
    control: {
      crate: "crates/muxpilot-proto · crates/muxpilot-core/src/control.rs",
      title: "Pure Control Mode (tmux -C) + SSH ControlMaster",
      desc: "One persistent pipe replaces per-command CLI forks (41.18x faster p50 on tmux 3.4). Attaches with -f ignore-size so your tablet viewport never shrinks, activates pause-after flow control, and transparently tunnels over multiplexed SSH.",
      fault: "FIFO correlation skips tmux's initial flags=0 attach block; catch_unwind isolates decoder faults.",
      guarantee: "Auto-adapts from tmux 3.2 through 3.8a+ (including the tmux 3.5a new-window rewrite).",
      wireLabel: "wire · tmux -C stdout stream",
      wire: `%begin 1798186177 268 0
%end 1798186177 268 0
%session-changed $0 muxpilot
%output %1 hello-muxpilot\\015\\012
%pause %1
%continue %1`,
    },
    vt: {
      crate: "crates/muxpilot-vt/src/emulator.rs · state.rs",
      title: "Bounded VT Ring Buffer & Race-Free OSC 133",
      desc: "Alacritty's vte parser feeds a bounded 5,000-line ring buffer with monotonic seq cursors, alternate-screen detection (?1049h), and a monotonic osc133_finished_count counter so fast commands emitting D;0 + A + B together never race.",
      fault: "50k-line floods stay hard-capped in RAM; pane panics reset only that buffer via capture-pane.",
      guarantee: "Subshell-proof bash/zsh/fish hooks return exact exit codes even for (exit 42).",
      wireLabel: "stream · OSC 133 markers + semantic state",
      wire: `ESC ] 133 ; A BEL  -> prompt drawn
ESC ] 133 ; B BEL  -> input line ready
ESC ] 133 ; C BEL  -> command started
ESC ] 133 ; D ; 42 BEL -> finished (exit_code = 42, count++)

semantic = { "kind": "idle_shell", "last_exit_code": 42 }`,
    },
    redact: {
      crate: "crates/muxpilot-vt/src/fold.rs · redact.rs",
      title: "Token-Budgeted Folding & Secret Redaction",
      desc: "Reads return only lines newer than since_seq, stripping spinner noise, resolving bare carriage returns, collapsing duplicates, and folding passing test runs while preserving every failure and stack trace. Secrets are masked before leaving the daemon.",
      fault: "Idempotent regex scrubber guarantees redacted markers are never double-rewritten.",
      guarantee: "40.15x smaller context on noisy test runs (3,132 -> 78 approx tokens).",
      wireLabel: "output · folded + redacted delta",
      wire: `... [folded 150 passing test/ok lines] ...
test core::suite_b::regression_check ... FAILED
assertion \`left == right\` failed: expected 200, got 500
... [folded 150 passing test/ok lines] ...
API_KEY=[REDACTED:env_secret]`,
    },
    plugins: {
      crate: "crates/muxpilot-core/src/plugins.rs · plugins/python-sdk",
      title: "Out-of-Process Python Plugins (Zero Core Coupling)",
      desc: "No embedded GIL or libpython bloat: plugins connect over a Unix-domain NDJSON socket with an async Python SDK. Build custom log reducers, webhook alerts, or Android Termux notifications.",
      fault: "Supervisor watchdog restarts crashed plugins with backoff; RPC timeouts never block tmux -C.",
      guarantee: "Core Rust engine keeps streaming even if every plugin exits.",
      wireLabel: "ipc · Unix socket NDJSON",
      wire: `-> {"hello":"termux_notifier"}
<- {"event":"osc133","data":{"pane_id":"%1","event":{"mark":"command_finished","exit_code":42}}}
<- {"id":7,"method":"alerts","params":{}}
-> {"id":7,"result":{"count":1,"alerts":[{"pane_id":"%1","exit_code":42,"channel":"termux-notification"}]}}`,
    },
  };

  const pipelineButtons = document.querySelectorAll(".stage");
  const detailCrate = document.getElementById("detail-crate");
  const detailTitle = document.getElementById("detail-title");
  const detailDesc = document.getElementById("detail-desc");
  const detailFault = document.getElementById("detail-fault");
  const detailGuarantee = document.getElementById("detail-guarantee");
  const detailWireLabel = document.getElementById("detail-wire-label");
  const detailWire = document.querySelector("#detail-wire code");

  function setStage(key) {
    const data = STAGES[key];
    if (!data) return;
    pipelineButtons.forEach((btn) => {
      const active = btn.dataset.stage === key;
      btn.classList.toggle("is-active", active);
      btn.setAttribute("aria-selected", String(active));
    });
    detailCrate.textContent = data.crate;
    detailTitle.textContent = data.title;
    detailDesc.textContent = data.desc;
    detailFault.textContent = data.fault;
    detailGuarantee.textContent = data.guarantee;
    detailWireLabel.textContent = data.wireLabel;
    detailWire.textContent = data.wire;
  }

  pipelineButtons.forEach((btn) => {
    btn.addEventListener("click", () => setStage(btn.dataset.stage));
  });
  setStage("clients");

  // --- Interactive Token Folder & Secret Redactor Playground ---
  const pgInput = document.getElementById("pg-input");
  const pgOutput = document.getElementById("pg-output");
  const pgRawStats = document.getElementById("pg-raw-stats");
  const pgOutStats = document.getElementById("pg-out-stats");
  const pgFold = document.getElementById("pg-fold");
  const pgRedact = document.getElementById("pg-redact");

  function buildTestSample() {
    const lines = [];
    for (let i = 0; i < 40; i += 1) {
      lines.push(`test core::suite_a::test_case_${String(i).padStart(3, "0")} ... ok`);
    }
    lines.push("⠋");
    lines.push("progress 20%\rprogress 65%\rprogress 100%");
    lines.push("retrying socket");
    lines.push("retrying socket");
    lines.push("retrying socket");
    lines.push("test core::suite_b::regression_check ... FAILED");
    lines.push("assertion `left == right` failed: expected 200, got 500");
    for (let i = 40; i < 80; i += 1) {
      lines.push(`test core::suite_c::test_case_${String(i).padStart(3, "0")} ... ok`);
    }
    lines.push("test result: FAILED. 80 passed; 1 failed; 0 ignored");
    return lines.join("\n");
  }

  function buildSecretSample() {
    const fakeAws = "AKIA" + "IOSFODNN7EXAMPLE";
    const fakeGh = "ghp_" + "x".repeat(36);
    const fakeDb = "postgres://admin:" + "s3cr3tP4ss" + "@db.internal/app";
    return [
      "Deploying build #418...",
      `export AWS_ACCESS_KEY_ID=${fakeAws}`,
      `GITHUB_TOKEN=${fakeGh}`,
      `DATABASE_URL=${fakeDb}`,
      "API_KEY=demoSecretValue99999",
      "INFO health check passed (200 OK)",
    ].join("\n");
  }

  function isSpinner(trimmed) {
    if (!trimmed) return false;
    if (["|", "/", "-", "\\"].includes(trimmed)) return true;
    return /^[\u2800-\u28ff\s]+$/.test(trimmed);
  }

  function isHighSignal(trimmed) {
    const l = trimmed.toLowerCase();
    return (
      l.includes("error") ||
      l.includes("failed") ||
      l.includes("failure") ||
      l.includes("panic") ||
      l.includes("exception") ||
      l.includes("warning:") ||
      l.includes("test result:") ||
      l.includes("assertion")
    );
  }

  function isPassing(trimmed) {
    return (
      (trimmed.startsWith("test ") && trimmed.endsWith("... ok")) ||
      trimmed.startsWith("✓ ") ||
      trimmed.startsWith("PASS ") ||
      trimmed.startsWith("ok\t") ||
      trimmed.startsWith("ok  ") ||
      (trimmed.includes(" PASSED") && !trimmed.includes("FAILED")) ||
      trimmed.startsWith("Compiling ") ||
      trimmed.startsWith("Downloaded ")
    );
  }

  function foldLines(text) {
    const rawLines = text.split("\n");
    const out = [];
    let passRun = [];
    let dupLine = null;
    let dupCount = 0;

    const flushDup = () => {
      if (dupLine !== null) {
        out.push(dupCount > 1 ? `${dupLine} [×${dupCount}]` : dupLine);
        dupLine = null;
        dupCount = 0;
      }
    };

    const flushPass = () => {
      if (passRun.length >= 4) {
        out.push(`... [folded ${passRun.length} passing test/ok lines] ...`);
      } else {
        out.push(...passRun);
      }
      passRun = [];
    };

    for (const raw of rawLines) {
      const cleaned = raw.includes("\r")
        ? raw.split("\r").filter(Boolean).pop() || ""
        : raw;
      const trimmed = cleaned.trim();
      if (isSpinner(trimmed)) continue;

      if (isPassing(trimmed) && !isHighSignal(trimmed)) {
        flushDup();
        passRun.push(cleaned);
        continue;
      }
      if (passRun.length) flushPass();

      if (dupLine === cleaned) {
        dupCount += 1;
      } else {
        flushDup();
        dupLine = cleaned;
        dupCount = 1;
      }
    }
    flushPass();
    flushDup();
    return out.join("\n");
  }

  function redactSecrets(input) {
    let text = input;
    let count = 0;
    const rules = [
      { name: "aws_key", re: /\b(?:AKIA|ASIA)[0-9A-Z]{16}\b/g, prefix: false },
      { name: "github_token", re: /\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,255}\b/g, prefix: false },
      { name: "anthropic_or_openai_key", re: /\bsk-(?:ant-)?[A-Za-z0-9_-]{20,255}\b/g, prefix: false },
      { name: "url_password", re: /([a-z][a-z0-9+.-]*:\/\/[^:\s/@]+:)([^@\s/]{4,})@/gi, prefix: true, url: true },
      {
        name: "env_secret",
        re: /\b([A-Z0-9_]*(?:API_KEY|SECRET|ACCESS_TOKEN|AUTH_TOKEN|PASSWORD|PRIVATE_TOKEN|CLIENT_SECRET)\s*[:=]\s*["']?)([^\s"',;]{6,})/gi,
        prefix: true,
      },
    ];
    for (const r of rules) {
      text = text.replace(r.re, (match, g1, g2) => {
        if (!r.prefix) {
          count += 1;
          return `[REDACTED:${r.name}]`;
        }
        if (String(g2).startsWith("[REDACTED:")) return match;
        count += 1;
        return r.url ? `${g1}[REDACTED:${r.name}]@` : `${g1}[REDACTED:${r.name}]`;
      });
    }
    return { text, count };
  }

  function updatePlayground() {
    const raw = pgInput.value;
    let result = raw;
    if (pgFold.checked) result = foldLines(result);
    let redacted = 0;
    if (pgRedact.checked) {
      const scrubbed = redactSecrets(result);
      result = scrubbed.text;
      redacted = scrubbed.count;
    }
    const rawTok = Math.ceil(raw.length / 4);
    const outTok = Math.ceil(result.length / 4);
    const ratio = result.length > 0 ? (raw.length / result.length).toFixed(2) : "1.00";
    pgRawStats.textContent = `${raw.length} B · ~${rawTok} tok`;
    pgOutStats.textContent = `${result.length} B · ~${outTok} tok · ${ratio}× · ${redacted} redacted`;
    pgOutput.textContent = result;
  }

  pgInput.value = buildTestSample();
  pgInput.addEventListener("input", updatePlayground);
  pgFold.addEventListener("change", updatePlayground);
  pgRedact.addEventListener("change", updatePlayground);
  document.getElementById("pg-load-tests").addEventListener("click", () => {
    pgInput.value = buildTestSample();
    updatePlayground();
  });
  document.getElementById("pg-load-secrets").addEventListener("click", () => {
    pgInput.value = buildSecretSample();
    updatePlayground();
  });
  updatePlayground();

  // --- SHA-256 Approval Digest Simulator ---
  const BASE_SCREEN = `$ deploy-prod --region ap-south-1
Pending action: Restart api-worker (2 replicas)
Do you want to proceed? [y/N]`;
  const MUTATED_SCREEN = `$ deploy-prod --region ap-south-1
Pending action: DROP DATABASE production; --force
Do you want to proceed? [y/N]`;

  const simScreen = document.querySelector("#sim-screen code");
  const simCaptured = document.getElementById("sim-captured");
  const simCurrent = document.getElementById("sim-current");
  const simDecision = document.getElementById("sim-decision");
  const simLockState = document.getElementById("sim-lock-state");
  const simApprove = document.getElementById("sim-approve");

  let currentText = BASE_SCREEN;
  let capturedDigest = null;

  async function sha256Hex(str) {
    if (window.crypto && window.crypto.subtle) {
      const buf = new TextEncoder().encode(str);
      const hash = await window.crypto.subtle.digest("SHA-256", buf);
      return Array.from(new Uint8Array(hash))
        .map((b) => b.toString(16).padStart(2, "0"))
        .join("");
    }
    let h = 2166136261;
    for (let i = 0; i < str.length; i += 1) {
      h ^= str.charCodeAt(i);
      h = Math.imul(h, 16777619);
    }
    return (h >>> 0).toString(16).padStart(8, "0").repeat(8);
  }

  async function refreshSimCurrent() {
    simCurrent.textContent = await sha256Hex(currentText);
  }

  document.getElementById("sim-inspect").addEventListener("click", async () => {
    capturedDigest = await sha256Hex(currentText);
    simCaptured.textContent = capturedDigest;
    simCurrent.textContent = capturedDigest;
    simApprove.disabled = false;
    simLockState.textContent = "digest locked";
    simDecision.className = "decision-box";
    simDecision.innerHTML = "Digest locked. Try approving now, or click <strong>Mutate screen</strong> first.";
  });

  document.getElementById("sim-mutate").addEventListener("click", async () => {
    currentText = MUTATED_SCREEN;
    simScreen.textContent = currentText;
    await refreshSimCurrent();
    simLockState.textContent = "screen changed";
  });

  simApprove.addEventListener("click", async () => {
    const actual = await sha256Hex(currentText);
    simCurrent.textContent = actual;
    if (capturedDigest && actual === capturedDigest) {
      simDecision.className = "decision-box is-ok";
      simDecision.textContent = "Approved once — SHA-256 matched under per-pane send lock. Sent 'y' + Enter.";
      simLockState.textContent = "sent";
    } else {
      simDecision.className = "decision-box is-err";
      simDecision.textContent = "ApprovalDigestMismatch — screen changed since inspect. Keystroke blocked; nothing sent.";
      simLockState.textContent = "blocked";
    }
    simApprove.disabled = true;
  });

  document.getElementById("sim-reset").addEventListener("click", async () => {
    currentText = BASE_SCREEN;
    capturedDigest = null;
    simScreen.textContent = currentText;
    simCaptured.textContent = "—";
    await refreshSimCurrent();
    simApprove.disabled = true;
    simLockState.textContent = "unlocked";
    simDecision.className = "decision-box";
    simDecision.innerHTML = "Click <strong>1. Inspect &amp; capture SHA-256</strong> to begin.";
  });
  refreshSimCurrent();

  // --- Integration Tabs ---
  const TABS = {
    mcp: {
      title: "Claude Code / Cursor / Codex / Antigravity MCP config",
      code: `{
  "mcpServers": {
    "muxpilot": {
      "command": "/absolute/path/to/muxpilot/target/release/muxpilot",
      "args": [
        "mcp",
        "--plugin-socket", "/tmp/muxpilot-plugins.sock",
        "--advanced",
        "--plugin", "smart_reducer:/path/to/muxpilot/plugins/examples/smart_reducer.py"
      ]
    }
  }
}`,
      note: "Omit --advanced and --plugin for the leanest 14-tool default MCP surface.",
    },
    cli: {
      title: "One-line install, doctor, self-register & CLI (v0.2.0)",
      code: `# Prebuilt release binary with SHA-256 verification
curl -fsSL https://raw.githubusercontent.com/themaker00001/muxpilot/main/scripts/install.sh | bash

# Verify tmux, ssh, python3, optional adb, and config.toml
muxpilot doctor

# Auto-register with Claude Code, Cursor, Codex, or Antigravity (.bak backup created)
muxpilot register --client claude

# Run commands locally or via a named target in ~/.config/muxpilot/config.toml
muxpilot exec --slot 1 "cargo test"
muxpilot --target homelab info
muxpilot bench --iters 300`,
      note: "Slots rehydrate automatically across reconnects via @muxpilot_owner / @muxpilot_slot pane options.",
    },
    ssh: {
      title: "Remote Linux server or Android Termux over SSH ControlMaster",
      code: `# Remote Linux server over a single multiplexed SSH + tmux -C pipe
./target/release/muxpilot --ssh-host dev@my-server info

# Android Termux running sshd on port 8022
./target/release/muxpilot \\
  --ssh-host u0_a123@100.64.0.9 \\
  --ssh-opt=-p --ssh-opt=8022 \\
  exec "ls -la"

# Cross-compile static ARM64 binary for Termux
./scripts/build-termux.sh aarch64-unknown-linux-musl`,
      note: "Validates SSH host names against option injection and strictly POSIX-quotes all remote tmux args.",
    },
    web: {
      title: "Responsive Tablet Companion Bridge (HTTP/1.1 + Live SSE + Bearer Auth)",
      code: `# Safe loopback default
./target/release/muxpilot web --bind 127.0.0.1:7878

# LAN / Tailscale access protected by bearer token
MUXPILOT_WEB_TOKEN="replace-with-strong-secret" \\
  ./target/release/muxpilot web --bind 0.0.0.0:7878`,
      note: "Streams live folded/redacted output over GET /api/stream (Server-Sent Events), triggers C-c, and locks approvals with SHA-256.",
    },
    python: {
      title: "Crash-isolated Python plugins (including opt-in android_adb.py)",
      code: `import asyncio
from muxpilot_sdk import MuxPilotPlugin

plugin = MuxPilotPlugin(name="termux_notifier")

@plugin.on("osc133")
def on_osc133(data: dict) -> None:
    ev = data.get("event", {})
    if ev.get("mark") == "command_finished" and ev.get("exit_code") not in (None, 0):
        print(f"Pane {data['pane_id']} failed with exit {ev['exit_code']}")

@plugin.method("ping")
def ping(_params: dict) -> dict:
    return {"ok": True}

asyncio.run(plugin.run())`,
      note: "Includes smart_reducer.py, event_notifier.py, termux_notifier.py, and opt-in android_adb.py (Wireless Debugging + SHA-256 tap_locked).",
    },
  };

  const tabButtons = document.querySelectorAll(".tab");
  const codeTitle = document.getElementById("code-title");
  const codeBlock = document.querySelector("#code-block code");
  const codeNote = document.getElementById("code-note");
  const copyBtn = document.getElementById("copy-code");

  function setTab(key) {
    const item = TABS[key];
    if (!item) return;
    tabButtons.forEach((b) => {
      const active = b.dataset.tab === key;
      b.classList.toggle("is-active", active);
      b.setAttribute("aria-selected", String(active));
    });
    codeTitle.textContent = item.title;
    codeBlock.textContent = item.code;
    codeNote.textContent = item.note;
    copyBtn.textContent = "Copy";
  }

  tabButtons.forEach((btn) => {
    btn.addEventListener("click", () => setTab(btn.dataset.tab));
  });
  setTab("mcp");

  copyBtn.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(codeBlock.textContent);
      copyBtn.textContent = "Copied";
      setTimeout(() => {
        copyBtn.textContent = "Copy";
      }, 1500);
    } catch {
      copyBtn.textContent = "Select manually";
    }
  });
})();
