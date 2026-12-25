"""Example Python plugin: notifies Android Termux (or emits structured events) on command failures."""

from __future__ import annotations

import asyncio
import json
import os
import shutil
import subprocess
import sys
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python-sdk"))

from muxpilot_sdk import MuxPilotPlugin  # noqa: E402

plugin = MuxPilotPlugin(name="termux_notifier")
ALERTS: list[dict] = []


def _send_notification(title: str, content: str) -> str:
    if shutil.which("termux-notification"):
        subprocess.run(
            ["termux-notification", "--title", title, "--content", content],
            check=False,
        )
        return "termux-notification"

    webhook = os.environ.get("MUXPILOT_WEBHOOK_URL", "").strip()
    if webhook:
        req = urllib.request.Request(
            webhook,
            data=json.dumps({"title": title, "content": content}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=5):
            return "webhook"

    return "recorded"


@plugin.on("osc133")
def on_osc133(data: dict) -> None:
    event = data.get("event") or {}
    if event.get("mark") != "command_finished":
        return
    code = event.get("exit_code")
    if code in (None, 0):
        return
    pane_id = data.get("pane_id", "unknown")
    title = f"muxpilot: pane {pane_id} failed"
    body = f"Command exited with status {code}"
    channel = _send_notification(title, body)
    ALERTS.append({"pane_id": pane_id, "exit_code": code, "channel": channel})
    if len(ALERTS) > 100:
        del ALERTS[:-100]


@plugin.method("alerts")
def alerts(_params: dict) -> dict:
    return {"count": len(ALERTS), "alerts": ALERTS[-10:]}


if __name__ == "__main__":
    asyncio.run(plugin.run())
