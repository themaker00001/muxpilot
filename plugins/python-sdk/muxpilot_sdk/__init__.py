"""Zero-dependency async Python SDK for out-of-process muxpilot plugins."""

from __future__ import annotations

import asyncio
import json
import os
from typing import Any, Awaitable, Callable

Handler = Callable[[dict[str, Any]], Awaitable[Any] | Any]


class MuxPilotPlugin:
    """Connects to the Rust muxpilot core over a Unix-domain NDJSON socket."""

    def __init__(self, name: str | None = None, socket_path: str | None = None) -> None:
        self.name = name or os.environ.get("MUXPILOT_PLUGIN_NAME", "unnamed_plugin")
        self.socket_path = socket_path or os.environ.get("MUXPILOT_PLUGIN_SOCKET", "")
        self._methods: dict[str, Handler] = {}
        self._events: dict[str, Handler] = {}

    def method(self, method_name: str) -> Callable[[Handler], Handler]:
        """Register an RPC method callable from Rust (`plugin_call`)."""

        def decorator(fn: Handler) -> Handler:
            self._methods[method_name] = fn
            return fn

        return decorator

    def on(self, event_name: str) -> Callable[[Handler], Handler]:
        """Register a handler for fire-and-forget events (`osc133`, etc.)."""

        def decorator(fn: Handler) -> Handler:
            self._events[event_name] = fn
            return fn

        return decorator

    async def emit(self, writer: asyncio.StreamWriter, event: str, data: Any) -> None:
        """Send a structured event back to the Rust flight recorder."""
        line = json.dumps({"event": event, "data": data}) + "\n"
        writer.write(line.encode("utf-8"))
        await writer.drain()

    async def run(self) -> None:
        if not self.socket_path:
            raise RuntimeError("MUXPILOT_PLUGIN_SOCKET is not set")

        reader, writer = await asyncio.open_unix_connection(self.socket_path)
        hello = json.dumps({"hello": self.name}) + "\n"
        writer.write(hello.encode("utf-8"))
        await writer.drain()

        try:
            while True:
                raw = await reader.readline()
                if not raw:
                    break
                msg = json.loads(raw.decode("utf-8"))
                if "id" in msg and "method" in msg:
                    req_id = msg["id"]
                    handler = self._methods.get(msg["method"])
                    if handler is None:
                        reply = {"id": req_id, "error": f"unknown method: {msg['method']}"}
                    else:
                        try:
                            out = handler(msg.get("params") or {})
                            if asyncio.iscoroutine(out):
                                out = await out
                            reply = {"id": req_id, "result": out}
                        except Exception as exc:  # noqa: BLE001 - isolate plugin errors
                            reply = {"id": req_id, "error": str(exc)}
                    writer.write((json.dumps(reply) + "\n").encode("utf-8"))
                    await writer.drain()
                elif "event" in msg:
                    handler = self._events.get(msg["event"])
                    if handler is not None:
                        out = handler(msg.get("data") or {})
                        if asyncio.iscoroutine(out):
                            await out
        finally:
            writer.close()
            await writer.wait_closed()
