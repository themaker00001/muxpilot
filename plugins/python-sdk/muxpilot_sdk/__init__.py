"""Zero-dependency async Python SDK for out-of-process muxpilot plugins."""

from __future__ import annotations

import asyncio
import json
import os
from typing import Any, Awaitable, Callable

Handler = Callable[[dict[str, Any]], Awaitable[Any] | Any]


MAX_FRAME_BYTES = 1024 * 1024


class MuxPilotPlugin:
    """Connects to the Rust muxpilot core over a Unix-domain NDJSON socket."""

    def __init__(
        self,
        name: str | None = None,
        socket_path: str | None = None,
        token: str | None = None,
    ) -> None:
        self.name = name or os.environ.get("MUXPILOT_PLUGIN_NAME", "unnamed_plugin")
        self.socket_path = socket_path or os.environ.get("MUXPILOT_PLUGIN_SOCKET", "")
        self.token = token if token is not None else os.environ.get("MUXPILOT_PLUGIN_TOKEN", "")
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
        encoded = (json.dumps({"event": event, "data": data}) + "\n").encode("utf-8")
        if len(encoded) > MAX_FRAME_BYTES:
            raise ValueError(f"event frame exceeds {MAX_FRAME_BYTES} byte limit")
        writer.write(encoded)
        await writer.drain()

    async def run(self) -> None:
        if not self.socket_path:
            raise RuntimeError("MUXPILOT_PLUGIN_SOCKET is not set")

        reader, writer = await asyncio.open_unix_connection(
            self.socket_path, limit=MAX_FRAME_BYTES
        )
        hello_payload: dict[str, Any] = {"hello": self.name}
        if self.token:
            hello_payload["token"] = self.token
        hello = json.dumps(hello_payload) + "\n"
        writer.write(hello.encode("utf-8"))
        await writer.drain()

        try:
            while True:
                try:
                    raw = await reader.readline()
                except (asyncio.LimitOverrunError, ValueError):
                    break
                if not raw:
                    break
                if len(raw) > MAX_FRAME_BYTES:
                    break
                try:
                    msg = json.loads(raw.decode("utf-8"))
                except (UnicodeDecodeError, json.JSONDecodeError):
                    continue
                if not isinstance(msg, dict):
                    continue
                if "id" in msg and "method" in msg:
                    req_id = msg["id"]
                    handler = self._methods.get(msg["method"])
                    if handler is None:
                        reply: dict[str, Any] = {
                            "id": req_id,
                            "error": f"unknown method: {msg['method']}",
                        }
                    else:
                        try:
                            params = msg.get("params") or {}
                            if asyncio.iscoroutinefunction(handler):
                                out = await handler(params)
                            else:
                                out = await asyncio.to_thread(handler, params)
                                if asyncio.iscoroutine(out):
                                    out = await out
                            reply = {"id": req_id, "result": out}
                        except Exception as exc:  # noqa: BLE001 - isolate plugin errors
                            reply = {"id": req_id, "error": str(exc)}
                    try:
                        encoded = (json.dumps(reply) + "\n").encode("utf-8")
                    except TypeError as exc:
                        encoded = (
                            json.dumps(
                                {"id": req_id, "error": f"non-serializable result: {exc}"}
                            )
                            + "\n"
                        ).encode("utf-8")
                    if len(encoded) > MAX_FRAME_BYTES:
                        encoded = (
                            json.dumps(
                                {
                                    "id": req_id,
                                    "error": f"response exceeds {MAX_FRAME_BYTES} byte limit",
                                }
                            )
                            + "\n"
                        ).encode("utf-8")
                    writer.write(encoded)
                    await writer.drain()
                elif "event" in msg:
                    handler = self._events.get(msg["event"])
                    if handler is not None:
                        try:
                            data = msg.get("data") or {}
                            if asyncio.iscoroutinefunction(handler):
                                await handler(data)
                            else:
                                out = await asyncio.to_thread(handler, data)
                                if asyncio.iscoroutine(out):
                                    await out
                        except Exception:  # noqa: BLE001 - keep plugin alive on event error
                            pass
        finally:
            writer.close()
            await writer.wait_closed()
