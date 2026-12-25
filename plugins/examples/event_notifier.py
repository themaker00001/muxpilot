"""Example Python plugin: logs OSC 133 command completion events."""

from __future__ import annotations

import asyncio
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python-sdk"))

from muxpilot_sdk import MuxPilotPlugin  # noqa: E402

plugin = MuxPilotPlugin(name="event_notifier")
EVENTS_SEEN: list[dict] = []


@plugin.on("osc133")
def on_osc133(data: dict) -> None:
    EVENTS_SEEN.append(data)
    if len(EVENTS_SEEN) > 200:
        del EVENTS_SEEN[:-200]


@plugin.method("summary")
def summary(_params: dict) -> dict:
    return {"events_seen": len(EVENTS_SEEN), "latest": EVENTS_SEEN[-5:]}


if __name__ == "__main__":
    asyncio.run(plugin.run())
