import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from agent_cluster.profiles import ProfileRegistry
from agent_cluster.runtime import LeaderRuntime
from agent_cluster.store import StateStore


SPEC = {
    "goal": "Inspect behavior",
    "scope": ["source"],
    "forbidden": ["Do not edit"],
    "inputs": ["checkout"],
    "deliverable": "Evidence",
    "acceptance": ["Cite sources"],
    "stop_and_report": ["Missing source"],
}


def charter(policy="close_after_test"):
    return {
        "outcome": "Exercise the runtime",
        "non_goals": [],
        "principles": ["Keep the test bounded"],
        "invariants": ["Do not close pre-existing panes"],
        "decision_rights": {
            "leader_can": ["Run local tests"],
            "human_must_decide": ["External actions"],
        },
        "success": ["The expected state is persisted"],
        "stop_conditions": ["The owned pane cannot be identified"],
        "cleanup": {
            "worker_panes": policy,
            "temporary_outputs": "Remove after evidence capture",
            "worktrees": "Retain unless removal is approved",
        },
    }


class FakeHerdr:
    socket_path = Path("/tmp/fake-herdr.sock")

    def __init__(self):
        self.live = {}
        self.prompts = []
        self.closed = []

    def ping(self):
        return {"version": "test", "protocol": 19}

    def compatibility(self):
        return {"version": "test", "protocol": 19, "schema_version": 1, "schema_hash": "test"}

    def pane_split(self, **kwargs):
        return {"pane_id": "p1"}

    def agent_start(self, *, name, pane_id, kind, timeout_ms=60000):
        self.live[pane_id] = {"pane_id": pane_id, "name": name, "agent_status": "idle"}
        return self.live[pane_id]

    def agent_prompt(self, target, text):
        self.prompts.append((target, text))
        for agent in self.live.values():
            if agent["name"] == target or agent["pane_id"] == target:
                agent["agent_status"] = "working"
                return agent
        raise AssertionError("agent missing")

    def agents(self):
        return list(self.live.values())

    def agent_read(self, target, lines=240):
        profile = ProfileRegistry([]).load().get("task", "explore@1.0.0")
        text = "\n".join(f"## {section['heading']}\nNone\n" for section in profile.manifest["report_sections"])
        return {"text": text, "truncated": False}

    def agent_get(self, target):
        for agent in self.live.values():
            if agent["name"] == target or agent["pane_id"] == target:
                return agent
        raise AssertionError("agent missing")

    def pane_close(self, pane_id):
        self.closed.append(pane_id)
        self.live.pop(pane_id, None)


class RuntimeTests(unittest.TestCase):
    def test_create_dispatch_collect_and_cleanup(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(
            os.environ, {"HERDR_PANE_ID": "leader-pane", "HERDR_WORKSPACE_ID": "workspace"}
        ):
            state = StateStore(Path(directory) / "state")
            profiles = ProfileRegistry([]).load()
            herdr = FakeHerdr()
            runtime = LeaderRuntime(state=state, profiles=profiles, herdr=herdr)
            run = runtime.create_run(
                leader_profile="software-delivery@1.0.0",
                charter=charter(),
                workspace=Path(directory),
                cleanup_policy="close_after_test",
            )
            task = runtime.dispatch_task(
                run=run, task_profile="explore@1.0.0", spec=SPEC,
                name="explorer", direction="right",
            )
            worker = run.worker(task["worker_id"])
            herdr.live[worker["pane_id"]]["agent_status"] = "done"
            runtime.reconcile(run)
            self.assertEqual(run.task(task["task_id"])["status"], "completed")
            pending_kinds = {message["kind"] for message in run.messages(True)}
            self.assertIn("result_ready", pending_kinds)
            cleanup = runtime.cleanup(run)
            self.assertEqual(cleanup["cleanup"][0]["status"], "closed")
            self.assertEqual(herdr.closed, ["p1"])
            evidence = cleanup["cleanup"][0]["evidence"]
            self.assertTrue((run.path / evidence["metadata"]).is_file())
            self.assertTrue((run.path / evidence["transcript"]).is_file())

    def test_retain_policy_needs_force(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(
            os.environ, {"HERDR_PANE_ID": "leader-pane", "HERDR_WORKSPACE_ID": "workspace"}
        ):
            state = StateStore(Path(directory) / "state")
            profiles = ProfileRegistry([]).load()
            herdr = FakeHerdr()
            runtime = LeaderRuntime(state=state, profiles=profiles, herdr=herdr)
            run = runtime.create_run(
                leader_profile="software-delivery@1.0.0", charter=charter("retain_for_takeover"),
                workspace=Path(directory), cleanup_policy="retain_for_takeover",
            )
            task = runtime.dispatch_task(
                run=run, task_profile="explore@1.0.0", spec=SPEC,
                name="explorer", direction="right",
            )
            retained = runtime.cleanup(run)
            self.assertEqual(retained["cleanup"][0]["status"], "retained")
            self.assertEqual(herdr.closed, [])
            forced = runtime.cleanup(run, force=True)
            self.assertEqual(forced["cleanup"][0]["status"], "closed")


if __name__ == "__main__":
    unittest.main()
