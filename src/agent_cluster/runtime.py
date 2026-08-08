from __future__ import annotations

import json
import os
import time
from pathlib import Path
from typing import Any

from .contracts import decision_requested, parse_report, render_task, report_candidates, validate_charter
from .herdr import HerdrClient, HerdrError
from .models import new_id, utc_now
from .profiles import Profile, ProfileRegistry
from .store import RunStore, StateStore, atomic_write_json


SETTLED = {"completed", "result_invalid", "failed", "worker_exited", "blocked", "timed_out"}


def protocol_for(run: RunStore, task: dict[str, Any] | None = None) -> dict[str, Any]:
    manifest = json.loads((run.path / "protocol/manifest.json").read_text(encoding="utf-8"))
    protocol: dict[str, Any] = {"leader": manifest["leader"]}
    if task:
        protocol["task"] = {"ref": task["task_profile"], "digest": task["task_profile_digest"]}
    return protocol


class LeaderRuntime:
    def __init__(self, *, state: StateStore, profiles: ProfileRegistry, herdr: HerdrClient) -> None:
        self.state = state
        self.profiles = profiles
        self.herdr = herdr

    def create_run(
        self,
        *,
        leader_profile: str,
        charter: dict[str, Any],
        workspace: Path,
        cleanup_policy: str,
    ) -> RunStore:
        leader = self.profiles.get("leader", leader_profile)
        validate_charter(leader, charter)
        charter_policy = charter["cleanup"]["worker_panes"]
        if charter_policy != cleanup_policy:
            raise ValueError(
                f"cleanup policy mismatch: charter={charter_policy} command={cleanup_policy}"
            )
        compatibility = self.herdr.compatibility()
        run = self.state.create_run(
            leader_snapshot=leader.snapshot(),
            charter=charter,
            workspace=workspace,
            cleanup_policy=cleanup_policy,
            herdr={
                **compatibility,
                "socket": str(self.herdr.socket_path),
                "workspace_id": os.environ.get("HERDR_WORKSPACE_ID"),
                "leader_pane_id": os.environ.get("HERDR_PANE_ID"),
            },
        )
        return run

    def dispatch_task(
        self,
        *,
        run: RunStore,
        task_profile: str,
        spec: dict[str, Any],
        name: str,
        direction: str,
        kind: str = "codex",
    ) -> dict[str, Any]:
        profile = self.profiles.get("task", task_profile)
        leader_snapshot = json.loads((run.path / "protocol/leader-profile.json").read_text(encoding="utf-8"))
        if task_profile not in leader_snapshot["manifest"].get("allowed_tasks", []):
            raise ValueError(f"task profile {task_profile} is not allowed by the run leader")
        prompt = render_task(profile, spec)
        run_value = run.run()
        leader_pane = run_value["herdr"].get("leader_pane_id")
        if not leader_pane:
            raise ValueError("run has no leader pane id")
        task_id = new_id("task")
        worker_id = new_id("worker")
        agent_name = _agent_name(name, task_id)
        now = utc_now()
        task = {
            "schema_version": 1, "task_id": task_id, "worker_id": worker_id, "task_profile": task_profile,
            "task_profile_digest": profile.digest, "status": "created", "spec": spec,
            "created_at": now, "updated_at": now,
        }
        with run.lock():
            run.save_task_profile(profile.snapshot())
            task["prompt_path"] = run.save_prompt(task_id, prompt)
            run.save_task(task)
            pane = self.herdr.pane_split(
                target_pane_id=leader_pane, direction=direction, cwd=run_value["workspace"]
            )
            worker = {
                "schema_version": 1, "worker_id": worker_id, "task_id": task_id, "agent_name": agent_name,
                "agent_kind": kind, "pane_id": pane["pane_id"], "owned_by_run": True,
                "status": "created", "observed_working": False, "cleanup_status": "pending", "created_at": now, "updated_at": now,
            }
            run.save_worker(worker)
            try:
                self.herdr.agent_start(name=agent_name, pane_id=pane["pane_id"], kind=kind)
                worker.update(status="idle", updated_at=utc_now())
                run.save_worker(worker)
                self.herdr.agent_prompt(pane["pane_id"], prompt)
                worker.update(status="dispatched", updated_at=utc_now())
                task.update(status="dispatched", updated_at=utc_now())
                run.save_worker(worker)
                run.save_task(task)
                run.update_run(status="running")
                self._message(run, task, "worker_started", {"pane_id": pane["pane_id"], "agent_name": agent_name}, automatic=True)
            except Exception:
                worker.update(status="failed", updated_at=utc_now())
                task.update(status="failed", updated_at=utc_now())
                run.save_worker(worker)
                run.save_task(task)
                self._message(run, task, "prompt_failed", {"pane_id": pane["pane_id"]})
                raise
        return task

    def follow_up(self, run: RunStore, task_id: str, text: str) -> dict[str, Any]:
        with run.lock():
            task = run.task(task_id)
            worker = run.worker(task["worker_id"])
            suffix = f"followup-{int(time.time())}"
            path = run.save_prompt(task_id, text, suffix)
            self.herdr.agent_prompt(worker["pane_id"], text)
            task.update(status="dispatched", updated_at=utc_now(), last_follow_up_path=path)
            worker.update(status="dispatched", updated_at=utc_now())
            run.save_task(task)
            run.save_worker(worker)
            return task

    def reconcile(self, run: RunStore) -> None:
        live = {agent["pane_id"]: agent for agent in self.herdr.agents()}
        for worker in run.workers():
            if not worker.get("owned_by_run"):
                continue
            task = run.task(worker["task_id"])
            agent = live.get(worker["pane_id"])
            if agent is None and worker["status"] not in SETTLED:
                worker.update(status="worker_exited", updated_at=utc_now())
                task.update(status="worker_exited", updated_at=utc_now())
                run.save_worker(worker)
                run.save_task(task)
                self._message(run, task, "worker_exited", {"pane_id": worker["pane_id"]})
                continue
            if agent is not None:
                self._apply_agent_status(run, task, worker, agent.get("agent_status", "unknown"))

    def watch(self, run: RunStore, timeout: float = 300.0) -> dict[str, Any]:
        started = time.monotonic()
        with run.lock():
            self.reconcile(run)
            if self._all_settled(run):
                return self.summary(run)
            subscriptions: list[dict[str, Any]] = [{"type": "pane.closed"}, {"type": "pane.exited"}]
            subscriptions.extend(
                {"type": "pane.agent_status_changed", "pane_id": worker["pane_id"]}
                for worker in run.workers() if worker.get("owned_by_run")
            )
            stop = lambda: self._all_settled(run) or (timeout > 0 and time.monotonic() - started >= timeout)
            for event in self.herdr.subscribe_reconnecting(
                subscriptions,
                stop=stop,
                on_reconnect=lambda: self.reconcile(run),
            ):
                run.append_event(event)
                self._apply_event(run, event)
                if stop():
                    break
            if timeout > 0 and time.monotonic() - started >= timeout and not self._all_settled(run):
                for task in run.tasks():
                    if task["status"] not in SETTLED:
                        task.update(status="timed_out", updated_at=utc_now())
                        run.save_task(task)
                        self._message(run, task, "wait_timed_out", {})
            run.update_run(status="settled" if self._all_settled(run) else "running")
            return self.summary(run)

    def cleanup(self, run: RunStore, *, force: bool = False) -> dict[str, Any]:
        results: list[dict[str, Any]] = []
        with run.lock():
            policy = run.run()["cleanup_policy"]
            for worker in run.workers():
                if not worker.get("owned_by_run") or worker.get("cleanup_status") == "closed":
                    continue
                task = run.task(worker["task_id"])
                should_retain = policy == "retain_for_takeover" or (
                    policy == "close_on_success" and task["status"] != "completed"
                )
                if should_retain and not force:
                    worker.update(cleanup_status="retained", updated_at=utc_now())
                    run.save_worker(worker)
                    results.append({"worker_id": worker["worker_id"], "pane_id": worker["pane_id"], "status": "retained"})
                    continue
                agent: dict[str, Any] | None = None
                read: dict[str, Any] | None = None
                capture_errors: list[str] = []
                try:
                    agent = self.herdr.agent_get(worker["pane_id"])
                except (HerdrError, OSError) as error:
                    capture_errors.append(f"agent.get: {error}")
                try:
                    read = self.herdr.agent_read(worker["pane_id"], lines=1000)
                except (HerdrError, OSError) as error:
                    capture_errors.append(f"agent.read: {error}")
                evidence = run.save_cleanup_evidence(
                    worker["worker_id"], agent=agent, read=read, errors=capture_errors
                )
                try:
                    self.herdr.pane_close(worker["pane_id"])
                    outcome = "closed"
                except HerdrError as error:
                    if error.code == "pane_not_found" and worker["pane_id"] not in {agent["pane_id"] for agent in self.herdr.agents()}:
                        outcome = "closed"
                    else:
                        outcome = "cleanup_failed"
                worker.update(cleanup_status=outcome, updated_at=utc_now())
                run.save_worker(worker)
                self._message(
                    run,
                    task,
                    "cleanup_completed" if outcome == "closed" else "cleanup_failed",
                    {"pane_id": worker["pane_id"], "evidence": evidence},
                    automatic=outcome == "closed",
                )
                results.append({"worker_id": worker["worker_id"], "pane_id": worker["pane_id"], "status": outcome, "evidence": evidence})
            statuses = {item["status"] for item in results}
            run_status = "retained" if statuses and statuses <= {"retained"} else "cleaned" if statuses <= {"closed"} else "cleanup_failed"
            run.update_run(status=run_status)
        return {"run_id": run.run_id, "cleanup": results}

    def summary(self, run: RunStore) -> dict[str, Any]:
        return {"run": run.run(), "tasks": run.tasks(), "workers": run.workers(), "pending_messages": run.messages(True)}

    def _apply_event(self, run: RunStore, event: dict[str, Any]) -> None:
        kind = event.get("event")
        data = event.get("data", {})
        pane_id = data.get("pane_id")
        worker = next((item for item in run.workers() if item.get("pane_id") == pane_id), None)
        if worker is None:
            return
        task = run.task(worker["task_id"])
        if kind == "pane.agent_status_changed":
            self._apply_agent_status(run, task, worker, data.get("agent_status", "unknown"))
        elif kind in {"pane.closed", "pane.exited"}:
            worker.update(status="worker_exited", updated_at=utc_now())
            task.update(status="worker_exited", updated_at=utc_now())
            run.save_worker(worker)
            run.save_task(task)
            self._message(run, task, "worker_exited", {"pane_id": pane_id})

    def _apply_agent_status(self, run: RunStore, task: dict[str, Any], worker: dict[str, Any], status: str) -> None:
        if status in {"idle", "done"} and task["status"] not in {"completed", "result_invalid"}:
            if status == "done" or worker.get("observed_working"):
                self._collect_report(run, task, worker, allow_invalid=True)
            else:
                self._collect_report(run, task, worker, allow_invalid=False)
            return
        mapped = "working" if status == "working" else "blocked" if status == "blocked" else worker["status"]
        if mapped != worker["status"]:
            if mapped == "working":
                worker["observed_working"] = True
            worker.update(status=mapped, updated_at=utc_now())
            task.update(status=mapped, updated_at=utc_now())
            run.save_worker(worker)
            run.save_task(task)
            self._message(run, task, f"worker_{mapped}", {"agent_status": status}, automatic=mapped == "working")

    def _collect_report(self, run: RunStore, task: dict[str, Any], worker: dict[str, Any], *, allow_invalid: bool) -> None:
        profile = self.profiles.get("task", task["task_profile"])
        read = self.herdr.agent_read(worker["pane_id"])
        text = read["text"]
        report, diagnostics, candidate = _best_report(profile, text)
        if not diagnostics["valid"] and not allow_invalid:
            return
        markdown_path, report_path = run.save_report(task["task_id"], candidate, report, diagnostics)
        status = "completed" if diagnostics["valid"] else "result_invalid"
        task.update(status=status, updated_at=utc_now(), report_path=report_path, transcript_truncated=read.get("truncated", False))
        worker.update(status=status, updated_at=utc_now())
        run.save_task(task)
        run.save_worker(worker)
        kind = "result_ready" if status == "completed" else "result_invalid"
        self._message(run, task, kind, {"markdown_path": markdown_path, "report_path": report_path, "validation": diagnostics})
        if diagnostics["valid"] and decision_requested(profile, report):
            self._message(run, task, "human_decision_required", {"report_path": report_path}, explicit=True)

    def _message(self, run: RunStore, task: dict[str, Any], kind: str, payload: dict[str, Any], automatic: bool = False, explicit: bool = False) -> dict[str, Any]:
        leader_snapshot = json.loads((run.path / "protocol/leader-profile.json").read_text(encoding="utf-8"))
        policy = leader_snapshot["manifest"]["message_policy"]
        automatic = automatic or kind in policy["automatic_ack_kinds"]
        explicit = explicit or kind in policy["explicit_ack_kinds"]
        message = run.create_message(
            kind=kind, sender=f"worker.{task['worker_id']}" if kind.startswith(("worker_", "result", "human_")) else "runtime",
            recipient="leader", protocol=protocol_for(run, task), task_id=task["task_id"], worker_id=task["worker_id"],
            payload=payload, requires_explicit_ack=explicit,
        )
        if automatic:
            run.ack_message(message["id"], automatic=True)
        return message

    @staticmethod
    def _all_settled(run: RunStore) -> bool:
        tasks = run.tasks()
        return bool(tasks) and all(task["status"] in SETTLED for task in tasks)


def _agent_name(name: str, task_id: str) -> str:
    normalized = "".join(character if character.isalnum() or character in "_-" else "_" for character in name.lower())
    normalized = normalized.lstrip("0123456789_") or "worker"
    suffix = task_id[-6:]
    return f"{normalized[:25]}_{suffix}"[:32]


def _best_report(profile: Profile, transcript: str) -> tuple[dict[str, Any], dict[str, Any], str]:
    last: tuple[dict[str, Any], dict[str, Any], str] | None = None
    for candidate in report_candidates(profile, transcript):
        report, diagnostics = parse_report(profile, candidate)
        last = (report, diagnostics, candidate)
        if diagnostics["valid"]:
            return last
    assert last is not None
    return last
