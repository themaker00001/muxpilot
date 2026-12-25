"""Example Python plugin: custom pytest/log reducer callable via plugin_call."""

from __future__ import annotations

import asyncio
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python-sdk"))

from muxpilot_sdk import MuxPilotPlugin  # noqa: E402

plugin = MuxPilotPlugin(name="smart_reducer")


@plugin.method("reduce")
def reduce_text(params: dict) -> dict:
    """Fold verbose PASSED lines while preserving every failure and summary."""
    text = str(params.get("text", ""))
    lines = text.splitlines()
    kept: list[str] = []
    passed = 0
    for line in lines:
        if " PASSED" in line and "FAILED" not in line:
            passed += 1
            continue
        if passed:
            kept.append(f"... [plugin folded {passed} PASSED lines] ...")
            passed = 0
        kept.append(line)
    if passed:
        kept.append(f"... [plugin folded {passed} PASSED lines] ...")
    out = "\n".join(kept)
    return {
        "text": out,
        "raw_chars": len(text),
        "reduced_chars": len(out),
    }


@plugin.method("ping")
def ping(_params: dict) -> dict:
    return {"ok": True, "plugin": plugin.name}


if __name__ == "__main__":
    asyncio.run(plugin.run())
