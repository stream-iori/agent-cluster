import json
import socket
import tempfile
import threading
import unittest
from pathlib import Path

from agent_cluster.herdr import HerdrClient, HerdrError


class FakeServer:
    def __init__(self, handler):
        self.temp = tempfile.TemporaryDirectory()
        self.path = Path(self.temp.name) / "herdr.sock"
        self.listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.listener.bind(str(self.path))
        self.listener.listen(1)
        self.thread = threading.Thread(target=self._serve, args=(handler,), daemon=True)
        self.thread.start()

    def _serve(self, handler):
        connection, _ = self.listener.accept()
        with connection:
            stream = connection.makefile("rwb")
            request = json.loads(stream.readline())
            handler(request, stream)

    def close(self):
        self.thread.join(timeout=2)
        self.listener.close()
        self.temp.cleanup()


class HerdrClientTests(unittest.TestCase):
    def test_ndjson_request(self):
        def handler(request, stream):
            self.assertEqual(request["method"], "ping")
            response = {"id": request["id"], "result": {"type": "pong", "version": "x", "protocol": 19}}
            stream.write(json.dumps(response).encode() + b"\n")
            stream.flush()

        server = FakeServer(handler)
        try:
            result = HerdrClient(server.path).ping()
            self.assertEqual(result["protocol"], 19)
        finally:
            server.close()

    def test_error_response(self):
        def handler(request, stream):
            stream.write(json.dumps({"id": request["id"], "error": {"code": "bad", "message": "failed"}}).encode() + b"\n")
            stream.flush()

        server = FakeServer(handler)
        try:
            with self.assertRaisesRegex(HerdrError, "failed"):
                HerdrClient(server.path).ping()
        finally:
            server.close()

    def test_subscription_ack_and_event(self):
        def handler(request, stream):
            stream.write(json.dumps({"id": request["id"], "result": {"type": "subscription_started"}}).encode() + b"\n")
            stream.write(json.dumps({"event": "pane.agent_status_changed", "data": {"pane_id": "p1", "agent_status": "done"}}).encode() + b"\n")
            stream.flush()

        server = FakeServer(handler)
        stop = False
        try:
            events = []
            for event in HerdrClient(server.path).subscribe_once(
                [{"type": "pane.agent_status_changed", "pane_id": "p1"}], stop=lambda: stop
            ):
                events.append(event)
                stop = True
            self.assertEqual(events[0]["data"]["agent_status"], "done")
        finally:
            server.close()


if __name__ == "__main__":
    unittest.main()
