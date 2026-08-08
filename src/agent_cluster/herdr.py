from __future__ import annotations

import json
import os
import random
import select
import socket
import subprocess
import time
from pathlib import Path
from typing import Any, Callable, Iterator

from .models import new_id
from .models import canonical_hash


class HerdrError(RuntimeError):
    def __init__(self, message: str, code: str | None = None) -> None:
        super().__init__(message)
        self.code = code


def discover_socket(explicit: Path | None = None) -> Path:
    if explicit is not None:
        return explicit.expanduser().resolve()
    override = os.environ.get("HERDR_SOCKET_PATH")
    if override:
        return Path(override).expanduser().resolve()
    process = subprocess.run(
        ["herdr", "status", "server", "--json"],
        check=False,
        capture_output=True,
        text=True,
    )
    if process.returncode != 0:
        raise HerdrError(process.stderr.strip() or "cannot discover Herdr socket")
    status = json.loads(process.stdout)
    if not status.get("running") or not status.get("socket"):
        raise HerdrError("Herdr server is not running")
    return Path(status["socket"]).expanduser().resolve()


class HerdrClient:
    def __init__(self, socket_path: Path | None = None, timeout: float = 30.0) -> None:
        self.socket_path = discover_socket(socket_path)
        self.timeout = timeout

    def _connect(self) -> socket.socket:
        connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        connection.settimeout(self.timeout)
        connection.connect(str(self.socket_path))
        return connection

    def request(self, method: str, params: dict[str, Any] | None = None) -> dict[str, Any]:
        request_id = new_id("req")
        request = {"id": request_id, "method": method, "params": params or {}}
        with self._connect() as connection:
            stream = connection.makefile("rwb")
            stream.write(json.dumps(request, separators=(",", ":")).encode("utf-8") + b"\n")
            stream.flush()
            line = stream.readline()
        if not line:
            raise HerdrError(f"empty Herdr response for {method}")
        response = json.loads(line)
        if "error" in response:
            error = response["error"]
            raise HerdrError(error.get("message", "Herdr request failed"), error.get("code"))
        if response.get("id") != request_id:
            raise HerdrError(f"mismatched Herdr response id for {method}")
        return response["result"]

    def ping(self) -> dict[str, Any]:
        return self.request("ping")

    def snapshot(self) -> dict[str, Any]:
        return self.request("session.snapshot")["snapshot"]

    def compatibility(self) -> dict[str, Any]:
        ping = self.ping()
        process = subprocess.run(
            ["herdr", "api", "schema", "--json"],
            check=False,
            capture_output=True,
            text=True,
        )
        if process.returncode != 0:
            raise HerdrError(process.stderr.strip() or "cannot inspect Herdr API schema")
        schema = json.loads(process.stdout)
        if schema.get("protocol") != ping.get("protocol"):
            raise HerdrError(
                f"Herdr API protocol mismatch: server={ping.get('protocol')} client={schema.get('protocol')}"
            )
        return {
            "version": ping.get("version"),
            "protocol": ping.get("protocol"),
            "capabilities": ping.get("capabilities"),
            "schema_version": schema.get("schema_version"),
            "schema_hash": canonical_hash(schema),
        }

    def agents(self) -> list[dict[str, Any]]:
        return self.request("agent.list")["agents"]

    def agent_get(self, target: str) -> dict[str, Any]:
        return self.request("agent.get", {"target": target})["agent"]

    def agent_read(self, target: str, lines: int = 240) -> dict[str, Any]:
        return self.request(
            "agent.read",
            {"target": target, "source": "recent_unwrapped", "format": "text", "lines": lines, "strip_ansi": True},
        )["read"]

    def pane_split(self, *, target_pane_id: str, direction: str, cwd: str) -> dict[str, Any]:
        return self.request(
            "pane.split",
            {"target_pane_id": target_pane_id, "direction": direction, "cwd": cwd, "focus": False, "env": {}},
        )["pane"]

    def agent_start(self, *, name: str, pane_id: str, kind: str = "codex", timeout_ms: int = 60000) -> dict[str, Any]:
        shell_deadline = time.monotonic() + 5.0
        while True:
            try:
                started = self.request(
                    "agent.start",
                    {"name": name, "kind": kind, "pane_id": pane_id, "timeout_ms": timeout_ms, "args": []},
                )["agent"]
                break
            except HerdrError as error:
                transient = error.code in {"agent_target_unavailable", "pane_not_ready"} or "not an available shell" in str(error)
                if not transient or time.monotonic() >= shell_deadline:
                    raise
                time.sleep(0.1)
        if not started.get("launch_pending"):
            return started
        ready_deadline = time.monotonic() + timeout_ms / 1000
        expected_terminal_id = started.get("terminal_id")
        while time.monotonic() < ready_deadline:
            # agent.get performs Herdr's managed-launch reconciliation; agent.list is
            # only a snapshot and can leave launch_pending unchanged indefinitely.
            try:
                live = self.agent_get(name)
            except HerdrError:
                try:
                    live = self.agent_get(pane_id)
                except HerdrError:
                    time.sleep(0.1)
                    continue
            if live.get("terminal_id") != expected_terminal_id or live.get("name") != name:
                raise HerdrError(f"agent {name} lost ownership of pane {pane_id}", "agent_name_not_found")
            if live.get("interactive_ready"):
                return live
            if not live.get("launch_pending", False):
                raise HerdrError(
                    f"agent {name} exited before becoming interactive",
                    "agent_start_failed",
                )
            time.sleep(0.1)
        raise HerdrError(f"agent {name} did not become interactive before timeout", "agent_start_timeout")

    def agent_prompt(self, target: str, text: str) -> dict[str, Any]:
        return self.request("agent.prompt", {"target": target, "text": text})["agent"]

    def pane_close(self, pane_id: str) -> None:
        self.request("pane.close", {"pane_id": pane_id})

    def subscribe_once(
        self,
        subscriptions: list[dict[str, Any]],
        *,
        stop: Callable[[], bool],
        poll_timeout: float = 1.0,
    ) -> Iterator[dict[str, Any]]:
        request_id = new_id("sub")
        request = {"id": request_id, "method": "events.subscribe", "params": {"subscriptions": subscriptions}}
        with self._connect() as connection:
            connection.sendall(json.dumps(request, separators=(",", ":")).encode("utf-8") + b"\n")
            connection.setblocking(False)
            buffer = b""
            acknowledged = False
            while not stop():
                readable, _, _ = select.select([connection], [], [], poll_timeout)
                if not readable:
                    continue
                chunk = connection.recv(65536)
                if not chunk:
                    raise HerdrError("Herdr subscription disconnected")
                buffer += chunk
                while b"\n" in buffer:
                    line, buffer = buffer.split(b"\n", 1)
                    if not line.strip():
                        continue
                    value = json.loads(line)
                    if not acknowledged:
                        if value.get("id") != request_id or value.get("result", {}).get("type") != "subscription_started":
                            raise HerdrError("invalid Herdr subscription acknowledgement")
                        acknowledged = True
                    else:
                        yield value

    def subscribe_reconnecting(
        self,
        subscriptions: list[dict[str, Any]],
        *,
        stop: Callable[[], bool],
        on_reconnect: Callable[[], None],
    ) -> Iterator[dict[str, Any]]:
        delay = 0.5
        first = True
        while not stop():
            try:
                if not first:
                    on_reconnect()
                first = False
                yield from self.subscribe_once(subscriptions, stop=stop)
                delay = 0.5
            except (HerdrError, OSError, json.JSONDecodeError):
                if stop():
                    return
                time.sleep(delay + random.random() * min(delay, 1.0))
                delay = min(delay * 2, 30.0)
