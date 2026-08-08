import os
import tempfile
import unittest
from pathlib import Path

from agent_cluster.store import StateStore, StoreError


LEADER = {
    "kind": "leader",
    "id": "test",
    "version": "1.0.0",
    "digest": "abc",
    "manifest": {},
    "task_schema": None,
    "report_schema": None,
}


class StoreTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.state = StateStore(Path(self.temp.name))
        self.run = self.state.create_run(
            leader_snapshot=LEADER,
            charter={"outcome": "test"},
            workspace=Path(self.temp.name),
            cleanup_policy="close_after_test",
            herdr={"leader_pane_id": "p0"},
        )

    def tearDown(self):
        self.temp.cleanup()

    def test_run_state_and_permissions(self):
        self.assertEqual(self.run.run()["status"], "created")
        self.assertEqual(os.stat(self.run.path).st_mode & 0o777, 0o700)
        self.assertEqual(os.stat(self.run.path / "run.json").st_mode & 0o777, 0o600)

    def test_inbox_acknowledgement(self):
        message = self.run.create_message(
            kind="result_ready", sender="worker", recipient="leader", protocol={}, payload={}
        )
        self.assertEqual(len(self.run.messages(True)), 1)
        acknowledged = self.run.ack_message(message["id"], resolution="used")
        self.assertEqual(acknowledged["resolution"], "used")
        self.assertEqual(len(self.run.messages(True)), 0)
        self.assertEqual(len(self.run.messages(False)), 1)

    def test_explicit_message_cannot_be_automatically_acknowledged(self):
        message = self.run.create_message(
            kind="human_decision_required", sender="worker", recipient="leader", protocol={},
            payload={}, requires_explicit_ack=True,
        )
        with self.assertRaises(StoreError):
            self.run.ack_message(message["id"], automatic=True)

    def test_events_are_append_only_jsonl(self):
        self.run.append_event({"event": "one"})
        self.run.append_event({"event": "two"})
        lines = (self.run.path / "events/herdr.jsonl").read_text().splitlines()
        self.assertEqual(len(lines), 2)


if __name__ == "__main__":
    unittest.main()
