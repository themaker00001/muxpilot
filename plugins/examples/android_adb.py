"""Opt-in Android ADB plugin for muxpilot (no root — official Wireless Debugging / ADB).

Connects out-of-process over muxpilot's Unix-socket NDJSON plugin bus and exposes:
  - device_status   : connected devices, battery level, current foreground app
  - open_app        : launch an app by Android package name
  - ui_tree         : compact, token-folded dump of visible UI nodes with center coords
  - ui_inspect      : ui_tree + SHA-256 screen digest (lock anchor for safe taps)
  - tap_locked      : tap (x, y) ONLY if current UI tree SHA-256 digest matches
  - tap / swipe     : direct input gestures (explicit opt-in calls)
  - type_text       : type text into the focused field
  - keyevent        : press Android keyevent (e.g. KEYCODE_HOME, KEYCODE_BACK)
  - logcat_tail     : read recent logcat lines (bounded)
"""

from __future__ import annotations

import asyncio
import hashlib
import json
import os
import re
import subprocess
import sys
import xml.etree.ElementTree as ET
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python-sdk"))

from muxpilot_sdk import MuxPilotPlugin  # noqa: E402

_PKG_RE = re.compile(r"^[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)+$")
_KEY_RE = re.compile(r"^(?:KEYCODE_[A-Z0-9_]+|\d+)$")
_BOUNDS_RE = re.compile(r"^\[(\d+),(\d+)\]\[(\d+),(\d+)\]$")
_SERIAL_RE = re.compile(r"^[A-Za-z0-9._:-]+$")

plugin = MuxPilotPlugin(name="android_adb")


def _adb_serial_args() -> list[str]:
    serial = os.environ.get("MUXPILOT_ADB_SERIAL", "").strip()
    if not serial:
        return []
    if not _SERIAL_RE.match(serial):
        raise ValueError(f"invalid MUXPILOT_ADB_SERIAL: {serial!r}")
    return ["-s", serial]


def _run_adb(args: list[str], timeout: int = 10) -> str:
    cmd = ["adb", *_adb_serial_args(), *args]
    proc = subprocess.run(
        cmd,
        capture_output=True,
        text=True,
        timeout=timeout,
        check=False,
    )
    if proc.returncode != 0:
        err = (proc.stderr or proc.stdout).strip() or f"adb exited {proc.returncode}"
        raise RuntimeError(err)
    return proc.stdout


def parse_ui_tree(xml_text: str, max_nodes: int = 120) -> list[dict[str, Any]]:
    """Parse Android uiautomator XML into compact, high-signal UI nodes."""
    root = ET.fromstring(xml_text)
    nodes: list[dict[str, Any]] = []
    for elem in root.iter("node"):
        text = (elem.attrib.get("text") or "").strip()
        desc = (elem.attrib.get("content-desc") or "").strip()
        res_id = (elem.attrib.get("resource-id") or "").strip()
        clickable = elem.attrib.get("clickable") == "true"
        bounds_raw = elem.attrib.get("bounds") or ""

        # Drop pure layout containers with no label or click action (saves tokens).
        if not (text or desc or clickable or res_id):
            continue

        entry: dict[str, Any] = {}
        if text:
            entry["text"] = text
        if desc:
            entry["desc"] = desc
        if res_id:
            entry["id"] = res_id.rsplit("/", 1)[-1]
        if clickable:
            entry["clickable"] = True

        m = _BOUNDS_RE.match(bounds_raw)
        if m:
            x1, y1, x2, y2 = (int(g) for g in m.groups())
            entry["center"] = [(x1 + x2) // 2, (y1 + y2) // 2]

        nodes.append(entry)
        if len(nodes) >= max_nodes:
            break
    return nodes


def compute_ui_digest(nodes: list[dict[str, Any]]) -> str:
    canonical = json.dumps(nodes, sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def _escape_adb_input_text(text: str) -> str:
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in text):
        raise ValueError("input text must not contain control characters")
    out: list[str] = []
    for ch in text:
        if ch == " ":
            out.append("%s")
        elif ch in ("\\", "'", '"', "`", "$", "&", "|", ";", "(", ")", "<", ">", "*", "?", "[", "]", "{", "}", "~", "#", "!"):
            out.append("\\" + ch)
        else:
            out.append(ch)
    return "".join(out)


def _dump_ui_nodes(max_nodes: int = 120) -> list[dict[str, Any]]:
    import uuid

    tmp_xml = f"/data/local/tmp/mp_ui_{os.getpid()}_{uuid.uuid4().hex[:8]}.xml"
    try:
        _run_adb(["shell", "rm", "-f", tmp_xml])
        dump_out = _run_adb(["shell", "uiautomator", "dump", tmp_xml])
        if "ERROR:" in dump_out or "UI hierchary dumped to:" not in dump_out:
            raise RuntimeError(f"uiautomator dump failed: {dump_out.strip()}")
        xml_text = _run_adb(["shell", "cat", tmp_xml])
        return parse_ui_tree(xml_text, max_nodes=max_nodes)
    finally:
        try:
            _run_adb(["shell", "rm", "-f", tmp_xml])
        except Exception:  # noqa: BLE001 - best-effort temp cleanup
            pass


def _as_int(value: Any, name: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"{name} must be an integer")
    if value < 0 or value > 20_000:
        raise ValueError(f"{name} out of valid screen range: {value}")
    return value


def _as_max_nodes(value: Any) -> int:
    if value is None:
        return 120
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError("max_nodes must be an integer")
    return max(1, min(value, 300))


@plugin.method("device_status")
def device_status(_params: dict[str, Any]) -> dict[str, Any]:
    devices_raw = _run_adb(["devices"])
    devices = [
        line.split("\t")[0]
        for line in devices_raw.splitlines()[1:]
        if "\t" in line and line.split("\t", 1)[1].strip() == "device"
    ]
    battery_raw = _run_adb(["shell", "dumpsys", "battery"])
    level = None
    for line in battery_raw.splitlines():
        if line.strip().startswith("level:"):
            try:
                level = int(line.split(":", 1)[1].strip())
            except ValueError:
                pass
    focus_raw = _run_adb(["shell", "dumpsys", "window", "displays"])
    fg = None
    for line in focus_raw.splitlines():
        if "mCurrentFocus=" in line:
            fg = line.strip()
            break
    return {"devices": devices, "battery_level": level, "foreground": fg}


@plugin.method("open_app")
def open_app(params: dict[str, Any]) -> dict[str, Any]:
    package = str(params.get("package", "")).strip()
    if not _PKG_RE.match(package):
        raise ValueError(f"invalid Android package name: {package!r}")
    out = _run_adb(["shell", "monkey", "-p", package, "-c", "android.intent.category.LAUNCHER", "1"])
    return {"package": package, "launched": True, "detail": out.strip()}


@plugin.method("ui_tree")
def ui_tree(params: dict[str, Any]) -> dict[str, Any]:
    max_nodes = _as_max_nodes(params.get("max_nodes"))
    nodes = _dump_ui_nodes(max_nodes=max_nodes)
    return {"count": len(nodes), "max_nodes": max_nodes, "nodes": nodes}


@plugin.method("ui_inspect")
def ui_inspect(params: dict[str, Any]) -> dict[str, Any]:
    max_nodes = _as_max_nodes(params.get("max_nodes"))
    nodes = _dump_ui_nodes(max_nodes=max_nodes)
    return {
        "count": len(nodes),
        "max_nodes": max_nodes,
        "digest": compute_ui_digest(nodes),
        "nodes": nodes,
    }


@plugin.method("tap_locked")
def tap_locked(params: dict[str, Any]) -> dict[str, Any]:
    expected = str(params.get("digest", "")).strip()
    if not expected:
        raise ValueError("missing required argument: digest")
    x = _as_int(params.get("x"), "x")
    y = _as_int(params.get("y"), "y")
    max_nodes = _as_max_nodes(params.get("max_nodes"))
    nodes = _dump_ui_nodes(max_nodes=max_nodes)
    actual = compute_ui_digest(nodes)
    if actual != expected:
        raise RuntimeError(
            f"ui digest mismatch: screen changed before tap (expected {expected}, actual {actual})"
        )
    _run_adb(["shell", "input", "tap", str(x), str(y)])
    return {"tapped": [x, y], "digest": actual}


@plugin.method("tap")
def tap(params: dict[str, Any]) -> dict[str, Any]:
    x = _as_int(params.get("x"), "x")
    y = _as_int(params.get("y"), "y")
    _run_adb(["shell", "input", "tap", str(x), str(y)])
    return {"tapped": [x, y]}


@plugin.method("swipe")
def swipe(params: dict[str, Any]) -> dict[str, Any]:
    x1 = _as_int(params.get("x1"), "x1")
    y1 = _as_int(params.get("y1"), "y1")
    x2 = _as_int(params.get("x2"), "x2")
    y2 = _as_int(params.get("y2"), "y2")
    duration_ms = max(50, min(int(params.get("duration_ms", 250)), 5000))
    _run_adb(["shell", "input", "swipe", str(x1), str(y1), str(x2), str(y2), str(duration_ms)])
    return {"swiped": [x1, y1, x2, y2], "duration_ms": duration_ms}


@plugin.method("type_text")
def type_text(params: dict[str, Any]) -> dict[str, Any]:
    raw = str(params.get("text", ""))
    if not raw:
        raise ValueError("missing required argument: text")
    escaped = _escape_adb_input_text(raw)
    _run_adb(["shell", "input", "text", escaped])
    return {"typed_chars": len(raw)}


@plugin.method("keyevent")
def keyevent(params: dict[str, Any]) -> dict[str, Any]:
    code = str(params.get("code", "")).strip()
    if not _KEY_RE.match(code):
        raise ValueError(f"invalid keyevent code: {code!r}")
    _run_adb(["shell", "input", "keyevent", code])
    return {"keyevent": code}


@plugin.method("logcat_tail")
def logcat_tail(params: dict[str, Any]) -> dict[str, Any]:
    lines = max(1, min(int(params.get("lines", 50)), 500))
    raw = _run_adb(["logcat", "-d", "-t", str(lines)])
    return {"lines": raw.splitlines()}


if __name__ == "__main__":
    asyncio.run(plugin.run())
