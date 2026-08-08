from __future__ import annotations

import fcntl
import json
import os
import tempfile
from contextlib import contextmanager
from pathlib import Path
from typing import Any, Iterator

from .models import message_envelope, new_id, utc_now


class StoreError(RuntimeError):
    pass


def default_state_root() -> Path:
    base = Path(os.environ.get("XDG_STATE_HOME", Path.home() / ".local" / "state"))
    return base / "agent-cluster"


def atomic_write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    descriptor, temporary = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    temporary_path = Path(temporary)
    try:
        os.fchmod(descriptor, 0o600)
        with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temporary_path, path)
        directory_fd = os.open(path.parent, os.O_RDONLY)
        try:
            os.fsync(directory_fd)
        finally:
            os.close(directory_fd)
    except Exception:
        temporary_path.unlink(missing_ok=True)
        raise


def atomic_write_json(path: Path, value: Any) -> None:
    atomic_write_text(path, json.dumps(value, ensure_ascii=False, indent=2, sort_keys=True) + "\n")


def read_json(path: Path) -> dict[str, Any]:
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError as error:
        raise StoreError(f"state file not found: {path}") from error
    if not isinstance(value, dict):
        raise StoreError(f"expected JSON object: {path}")
    return value


class StateStore:
    def __init__(self, root: Path | None = None) -> None:
        self.root = (root or default_state_root()).expanduser().resolve()
        self.runs_root = self.root / "runs"

    def create_run(
        self,
        *,
        leader_snapshot: dict[str, Any],
        charter: dict[str, Any],
        workspace: Path,
        cleanup_policy: str,
        herdr: dict[str, Any],
    ) -> "RunStore":
        run_id = new_id("run")
        run = RunStore(self, run_id)
        run.initialize(
            leader_snapshot=leader_snapshot,
            charter=charter,
            workspace=workspace,
            cleanup_policy=cleanup_policy,
            herdr=herdr,
        )
        return run

    def open_run(self, run_id: str) -> "RunStore":
        run = RunStore(self, run_id)
        if not run.path.is_dir():
            raise StoreError(f"run not found: {run_id}")
        return run

    def list_runs(self) -> list[dict[str, Any]]:
        if not self.runs_root.exists():
            return []
        return [read_json(path / "run.json") for path in sorted(self.runs_root.iterdir()) if path.is_dir()]


class RunStore:
    SUBDIRECTORIES = (
        "protocol/task-profiles",
        "tasks",
        "workers",
        "prompts",
        "reports",
        "inbox/pending",
        "inbox/processed",
        "events",
        "logs",
    )

    def __init__(self, state: StateStore, run_id: str) -> None:
        if not run_id.startswith("run_") or "/" in run_id or ".." in run_id:
            raise StoreError(f"invalid run id: {run_id}")
        self.state = state
        self.run_id = run_id
        self.path = state.runs_root / run_id

    def initialize(
        self,
        *,
        leader_snapshot: dict[str, Any],
        charter: dict[str, Any],
        workspace: Path,
        cleanup_policy: str,
        herdr: dict[str, Any],
    ) -> None:
        self.path.mkdir(parents=True, mode=0o700)
        os.chmod(self.path, 0o700)
        for relative in self.SUBDIRECTORIES:
            directory = self.path / relative
            directory.mkdir(parents=True, mode=0o700)
            os.chmod(directory, 0o700)
        now = utc_now()
        atomic_write_json(self.path / "charter.json", charter)
        atomic_write_json(self.path / "protocol/leader-profile.json", leader_snapshot)
        atomic_write_json(
            self.path / "protocol/manifest.json",
            {"schema_version": 1, "leader": {"id": leader_snapshot["id"], "version": leader_snapshot["version"], "digest": leader_snapshot["digest"]}, "tasks": {}},
        )
        atomic_write_json(
            self.path / "run.json",
            {
                "schema_version": 1,
                "run_id": self.run_id,
                "status": "created",
                "workspace": str(workspace.resolve()),
                "created_at": now,
                "updated_at": now,
                "cleanup_policy": cleanup_policy,
                "herdr": herdr,
            },
        )

    @contextmanager
    def lock(self) -> Iterator[None]:
        lock_path = self.path / "run.lock"
        descriptor = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o600)
        try:
            try:
                fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError as error:
                raise StoreError(f"run is already being modified: {self.run_id}") from error
            yield
        finally:
            fcntl.flock(descriptor, fcntl.LOCK_UN)
            os.close(descriptor)

    def run(self) -> dict[str, Any]:
        return read_json(self.path / "run.json")

    def update_run(self, **changes: Any) -> dict[str, Any]:
        value = self.run()
        value.update(changes)
        value["updated_at"] = utc_now()
        atomic_write_json(self.path / "run.json", value)
        return value

    def save_task_profile(self, snapshot: dict[str, Any]) -> None:
        ref = f"{snapshot['id']}@{snapshot['version']}"
        atomic_write_json(self.path / "protocol/task-profiles" / f"{ref}.json", snapshot)
        manifest = read_json(self.path / "protocol/manifest.json")
        manifest["tasks"][ref] = snapshot["digest"]
        atomic_write_json(self.path / "protocol/manifest.json", manifest)

    def save_task(self, task: dict[str, Any]) -> None:
        atomic_write_json(self.path / "tasks" / f"{task['task_id']}.json", task)

    def task(self, task_id: str) -> dict[str, Any]:
        return read_json(self.path / "tasks" / f"{task_id}.json")

    def tasks(self) -> list[dict[str, Any]]:
        return [read_json(path) for path in sorted((self.path / "tasks").glob("task_*.json"))]

    def save_worker(self, worker: dict[str, Any]) -> None:
        atomic_write_json(self.path / "workers" / f"{worker['worker_id']}.json", worker)

    def worker(self, worker_id: str) -> dict[str, Any]:
        return read_json(self.path / "workers" / f"{worker_id}.json")

    def workers(self) -> list[dict[str, Any]]:
        return [read_json(path) for path in sorted((self.path / "workers").glob("worker_*.json"))]

    def save_prompt(self, task_id: str, prompt: str, suffix: str = "initial") -> str:
        relative = Path("prompts") / f"{task_id}.{suffix}.md"
        atomic_write_text(self.path / relative, prompt)
        return str(relative)

    def save_report(self, task_id: str, markdown: str, report: dict[str, Any], diagnostics: dict[str, Any]) -> tuple[str, str]:
        markdown_relative = Path("reports") / f"{task_id}.md"
        json_relative = Path("reports") / f"{task_id}.json"
        atomic_write_text(self.path / markdown_relative, markdown)
        atomic_write_json(self.path / json_relative, {"report": report, "validation": diagnostics})
        return str(markdown_relative), str(json_relative)

    def save_cleanup_evidence(
        self,
        worker_id: str,
        *,
        agent: dict[str, Any] | None,
        read: dict[str, Any] | None,
        errors: list[str],
    ) -> dict[str, str]:
        metadata_relative = Path("logs") / f"{worker_id}.cleanup.json"
        paths = {"metadata": str(metadata_relative)}
        if read is not None:
            transcript_relative = Path("logs") / f"{worker_id}.cleanup-transcript.txt"
            atomic_write_text(self.path / transcript_relative, str(read.get("text", "")))
            paths["transcript"] = str(transcript_relative)
        atomic_write_json(
            self.path / metadata_relative,
            {"captured_at": utc_now(), "agent": agent, "read": _read_metadata(read), "errors": errors},
        )
        return paths

    def append_event(self, event: dict[str, Any]) -> None:
        path = self.path / "events/herdr.jsonl"
        line = json.dumps({"received_at": utc_now(), "event": event}, ensure_ascii=False, sort_keys=True) + "\n"
        descriptor = os.open(path, os.O_APPEND | os.O_CREAT | os.O_WRONLY, 0o600)
        try:
            os.write(descriptor, line.encode("utf-8"))
            os.fsync(descriptor)
        finally:
            os.close(descriptor)

    def create_message(self, **arguments: Any) -> dict[str, Any]:
        message = message_envelope(run_id=self.run_id, **arguments)
        atomic_write_json(self.path / "inbox/pending" / f"{message['id']}.json", message)
        return message

    def messages(self, pending: bool = True) -> list[dict[str, Any]]:
        directory = self.path / "inbox" / ("pending" if pending else "processed")
        return [read_json(path) for path in sorted(directory.glob("msg_*.json"))]

    def ack_message(self, message_id: str, resolution: str | None = None, automatic: bool = False) -> dict[str, Any]:
        source = self.path / "inbox/pending" / f"{message_id}.json"
        message = read_json(source)
        if message.get("requires_explicit_ack") and automatic:
            raise StoreError(f"message requires explicit acknowledgement: {message_id}")
        message["acknowledged_at"] = utc_now()
        message["resolution"] = resolution
        destination = self.path / "inbox/processed" / source.name
        atomic_write_json(destination, message)
        source.unlink()
        return message


def _read_metadata(read: dict[str, Any] | None) -> dict[str, Any] | None:
    if read is None:
        return None
    return {key: value for key, value in read.items() if key != "text"}
