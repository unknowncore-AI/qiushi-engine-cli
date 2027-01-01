"""A continued Step may finish more than one Run in the same directory."""
import io
import json
from contextlib import nullcontext
from unittest import TestCase
from unittest.mock import Mock, patch

from aros_research import history
from aros_research.client import HarnessError, HttpHarnessClient


class InspectionTests(TestCase):
    def test_snapshot_replays_the_same_command_after_the_receipt_stream_ends(self):
        client = HttpHarnessClient()
        interrupted = io.BytesIO(b"")
        interrupted.headers = {"Content-Type": "text/event-stream"}
        receipt = {"snapshot_id": "saved", "relative_path": "study"}
        recovered = io.BytesIO(
            b'event: snapshot\ndata: ' + json.dumps(receipt).encode("utf-8") + b"\n\n"
        )
        recovered.headers = {"Content-Type": "text/event-stream"}
        with patch.object(client, "_open", side_effect=[interrupted, recovered]) as opened:
            self.assertEqual(client.snapshot_workspace("study", "step-files:a"), receipt)
        self.assertEqual(opened.call_count, 2)
        self.assertEqual(opened.call_args_list[0], opened.call_args_list[1])

    def test_broken_http_chunk_reopens_only_the_same_snapshot_command(self):
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
        from threading import Thread

        requests = []
        saved = {"snapshot_id": "retained", "relative_path": "study"}

        class Host(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                requests.append((self.path, self.rfile.read(int(self.headers["Content-Length"]))))
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()
                if len(requests) % 2:
                    self.wfile.write(b"100\r\nevent: snapshot\ndata: {")
                    return
                result = {"snapshot": saved, "files": []} if self.path.endswith("/inspect") else saved
                data = b"event: snapshot\ndata: " + json.dumps(result).encode() + b"\n\n"
                self.wfile.write(b"%x\r\n%s\r\n0\r\n\r\n" % (len(data), data))

        with ThreadingHTTPServer(("127.0.0.1", 0), Host) as server:
            worker = Thread(target=server.serve_forever)
            worker.start()
            try:
                client = HttpHarnessClient(f"http://127.0.0.1:{server.server_port}", bearer_token="")
                self.assertEqual(client.inspect_workspace_snapshot("study", "inspect", ["a"]), (saved, []))
                self.assertEqual(client.restore_workspace("retained", "copy", "restore"), saved)
                self.assertEqual(client.snapshot_workspace("study", "save"), saved)
            finally:
                server.shutdown()
                worker.join()
        self.assertEqual(len(requests), 6)
        self.assertEqual(requests[::2], requests[1::2])
        self.assertEqual([path for path, _ in requests[::2]], [
            "/v1/workspace/snapshots/inspect", "/v1/workspace/snapshots/retained/restore",
            "/v1/workspace/snapshots"])


    def test_interrupted_inspection_never_switches_routes_after_admission(self):
        client = HttpHarnessClient()
        first = io.BytesIO(b"event: snapshot\ndata: {")
        first.headers = {"Content-Type": "text/event-stream"}
        missing = HarnessError(404, {"code": "http_error"})
        with patch.object(client, "_open", side_effect=[first, missing]) as opened, \
                patch.object(client, "snapshot_workspace") as fallback:
            with self.assertRaises(HarnessError) as failed:
                client.inspect_workspace_snapshot("study", "inspect-a", ["files"])
            self.assertIs(failed.exception, missing)
            self.assertEqual(opened.call_args_list[0], opened.call_args_list[1])
            fallback.assert_not_called()

    def test_no_replay_for_an_explicit_failure_or_an_unkeyed_snapshot(self):
        client = HttpHarnessClient()
        for key, data, status in [
            (None, b"", 502),
            ("stored", b'event: stream_error\ndata: {"code":"snapshot_interrupted","details":{"http_status":409}}\n\n', 409),
        ]:
            response = io.BytesIO(data)
            response.headers = {"Content-Type": "text/event-stream"}
            with patch.object(client, "_open", return_value=response) as opened:
                with self.assertRaises(HarnessError) as failure:
                    client.snapshot_workspace("study", key)
                opened.assert_called_once()
                self.assertEqual(failure.exception.status, status)

    def test_only_a_missing_route_uses_the_original_snapshot_request(self):
        client = HttpHarnessClient()
        receipt = {"snapshot_id": "saved", "relative_path": "study"}
        for status in (404, 405):
            missing = HarnessError(status, {"code": "http_error"})
            with patch.object(client, "_open", side_effect=missing), \
                    patch.object(client, "snapshot_workspace", return_value=receipt) as original:
                self.assertEqual(client.inspect_workspace_snapshot("study", "step-files:a", ["table"]),
                                 (receipt, None))
                original.assert_called_once_with("study", "step-files:a")
        stream = io.BytesIO(b'event: stream_error\ndata: {"code":"http_error","details":{"http_status":404}}\n\n')
        stream.headers = {"Content-Type": "text/event-stream"}
        with patch.object(client, "_open", side_effect=[HarnessError(404, {"code": "not_found"}), stream]), \
                patch.object(client, "snapshot_workspace") as original:
            for _ in range(2):
                with self.assertRaises(HarnessError):
                    client.inspect_workspace_snapshot("study", "step-files:a", ["table"])
            original.assert_not_called()


class CaptureTests(TestCase):
    def setUp(self):
        self.step = {"id": "step", "ordinal": 1, "role": "Agent1", "status": "running",
                     "run_id": "a", "checkpoint": '{"working_directory":"work"}'}
        self.service = Mock()
        self.service.store.require.side_effect = lambda table, key: (
            self.step if table == "research_steps" else {"working_directory": "work"})
        self.service.store.transaction.return_value = nullcontext()
        self.service.store.one.return_value = None
        self.service.gateway.capabilities.return_value = {"workspace_snapshots": True}
        self.service._pending_decisions.return_value = False
        self.service.db.execute.side_effect = self.persist
        self.receipts = {}
        self.enterContext(patch.object(history, "read_record", return_value={}))
        for name in ("result_text", "capture_execution_environments", "file_lock"):
            self.enterContext(patch.object(history, name, return_value=nullcontext()))

    def persist(self, sql, params):
        if "checkpoint" in params:
            self.step["checkpoint"] = params["checkpoint"]
        if "reference" in params:
            self.receipts[params["run"]] = json.loads(params["reference"])

    def capture(self):
        history.capture_run(self.service, {"kind": "core", "status": "completed", "session_id": "s",
            "step_id": "step", "id": self.step["run_id"], "snapshot": {}})

    def test_retry_reuses_its_receipt_but_a_continuation_gets_new_files(self):
        cache = {}
        self.service.gateway.snapshot_workspace.side_effect = lambda path, key: cache.setdefault(key, value)
        for run, value in (("a", "initial"), ("a", "retry"), ("b", "revised")):
            self.step["run_id"] = run
            self.capture()
        self.assertEqual(self.receipts, {"a": "initial", "b": "revised"})
        checkpoint = json.loads(self.step["checkpoint"])
        self.assertTrue(history.capture_matches(checkpoint["workspace_capture"]["command_id"], "b"))
        self.assertFalse(history.capture_matches(checkpoint["workspace_capture"]["command_id"], "a"))
        self.assertTrue(history.capture_matches(None, "b"))

    def test_late_success_does_not_clear_the_successor_error(self):
        def finish(path, key):
            self.step.update(run_id="b", checkpoint='{"workspace_snapshot_error":{"run_id":"b"}}')
            return "initial"
        self.service.gateway.snapshot_workspace.side_effect = finish
        self.capture()
        self.assertEqual(self.receipts, {"a": "initial"})
        self.assertEqual(json.loads(self.step["checkpoint"])["workspace_snapshot_error"]["run_id"], "b")
