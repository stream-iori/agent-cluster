from __future__ import annotations

import hashlib
import json
import uuid
from datetime import UTC, datetime
from typing import Any


LIFECYCLE_STATES = {
    "created",
    "assigned",
    "dispatched",
    "working",
    "blocked",
    "reported",
    "validating",
    "completed",
    "failed",
    "timed_out",
    "canceled",
    "worker_exited",
    "result_invalid",
    "cleanup_failed",
}


def utc_now() -> str:
    return datetime.now(UTC).isoformat().replace("+00:00", "Z")


def new_id(prefix: str) -> str:
    return f"{prefix}_{uuid.uuid4().hex}"


def canonical_hash(value: Any) -> str:
    encoded = json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(encoded.encode("utf-8")).hexdigest()


def message_envelope(
    *,
    run_id: str,
    kind: str,
    sender: str,
    recipient: str,
    protocol: dict[str, Any],
    task_id: str | None = None,
    worker_id: str | None = None,
    payload: dict[str, Any] | None = None,
    payload_ref: str | None = None,
    requires_explicit_ack: bool = False,
) -> dict[str, Any]:
    message_id = new_id("msg")
    return {
        "envelope_version": 1,
        "id": message_id,
        "run_id": run_id,
        "task_id": task_id,
        "worker_id": worker_id,
        "correlation_id": task_id or run_id,
        "kind": kind,
        "from": sender,
        "to": recipient,
        "created_at": utc_now(),
        "protocol": protocol,
        "payload": payload,
        "payload_ref": payload_ref,
        "requires_explicit_ack": requires_explicit_ack,
        "acknowledged_at": None,
        "resolution": None,
    }
