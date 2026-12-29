"""Verify local service discovery, session operations, SSE streaming, and tree downloads."""
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import patch

from aros_sdk import ArosClient, discover_local_service


class _MockHostHandler(BaseHTTPRequestHandler):
    recorded: list[tuple[str, str, object]] = []

    def log_message(self, fmt, *args):
        return

    def do_GET(self):
        self.recorded.append(("GET", self.path, None))
        if self.path == "/health":
            self._send_json({"status": "ready"})
        elif self.path == "/v1/capabilities":
            self._send_json({"workspace_mode": "single", "workspace_root": "/study"})
        elif self.path.startswith("/v1/research/sessions/S1/messages?message_ids=m1"):
            self._send_json({
                "items": [{
                    "id": "m1",
                    "session_id": "S1",
                    "seq": 1,
                    "outputs": {
                        "files": [
                            {"artifact_index": 0, "mode": "current", "path": "Sessions/S1/workspace/paper/main.tex"},
                            {"artifact_index": 1, "mode": "current", "path": "Sessions/S1/workspace/paper/notes/ref.bib"},
                        ]
                    },
                }],
                "has_more": False,
            })
        elif self.path.startswith("/v1/files/content?"):
            body = b"% manuscript content\n"
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        elif self.path.startswith("/v1/runs/run-1/events?"):
            payload = b'data: {"seq": 1, "kind": "status_changed"}\n\ndata: {"seq": 2, "kind": "completed"}\n\n'
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(payload)
        else:
            self._send_json({"items": [], "has_more": False})

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length).decode("utf-8")) if length else None
        self.recorded.append(("POST", self.path, body))
        self._send_json({"id": "S1", "status": "accepted", "request": body})

    def _send_json(self, obj):
        raw = json.dumps(obj).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


class ArosSdkTests(unittest.TestCase):
    def test_from_local_discovers_research_home_and_service_config(self):
        with tempfile.TemporaryDirectory() as root:
            home = Path(root) / "home"
            state = home / ".aros" / "state"
            (state / "service").mkdir(parents=True)
            (home / "Research").mkdir(parents=True)
            (state / "service" / "config.json").write_text(
                json.dumps({
                    "data_dir": str(state),
                    "workspace": str(home / "Research"),
                    "host_port": 18780,
                    "research_port": 18781,
                }),
                encoding="utf-8",
            )
            assoc = Path(root) / "assoc"
            assoc.mkdir()
            (assoc / "research-home.json").write_text(
                json.dumps({"format_version": 1, "home": str(home), "data_dir": ".aros/state"}),
                encoding="utf-8",
            )
            cfg = discover_local_service(assoc)
            self.assertEqual(cfg.host_url, "http://127.0.0.1:18780")
            self.assertEqual(cfg.workspace, home / "Research")

    def test_ambiguous_discovery_needs_an_explicit_directory(self):
        with tempfile.TemporaryDirectory() as root:
            dirs = [Path(root) / name for name in ("first", "second")]
            for i, state in enumerate(dirs):
                (state / "service").mkdir(parents=True)
                (state / "service/config.json").write_text(json.dumps({
                    "host_port": 9000 + i, "research_port": 9100 + i, "workspace": str(state / "Research"),
                }), encoding="utf-8")
            with patch.dict("os.environ", {"ORIGO_DATA_DIR": str(dirs[0]), "AROS_DATA_DIR": str(dirs[1])}, clear=True):
                with self.assertRaisesRegex(ValueError, "Multiple local services"):
                    discover_local_service()
                self.assertEqual(discover_local_service(dirs[1]).host_url, "http://127.0.0.1:9001")

    def test_session_operations_sse_stream_and_tree_download(self):
        _MockHostHandler.recorded = []
        server = ThreadingHTTPServer(("127.0.0.1", 0), _MockHostHandler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            url = f"http://127.0.0.1:{server.server_address[1]}"
            client = ArosClient(url, bearer_token="test-token")
            self.assertEqual(client.health()["status"], "ready")
            client.list_sessions(cursor="a+b/c=", limit=10)
            self.assertEqual(_MockHostHandler.recorded[-1][1], "/v1/research/sessions?limit=10&page=1&cursor=a%2Bb%2Fc%3D")
            created = client.create_session("3D Ising critical exponents", max_steps=12)
            self.assertEqual(created["id"], "S1")
            sent = _MockHostHandler.recorded[-1][2]
            self.assertEqual(sent["scope"], {"user_id": "local", "workspace_id": "default"})
            self.assertEqual(sent["workspace_root"], "/study")
            client.discuss("S1", "Explain the setup", command_id="discussion")
            self.assertEqual(_MockHostHandler.recorded[-1], (
                "POST", "/v1/research/sessions/S1/spirit", {"task": "Explain the setup", "command_id": "discussion"},
            ))
            client.start_loop("S1", mode="discovery")
            client.control_session("S1", "pause")
            with patch.object(client, "get_session", return_value={
                "execution_control": {"interruption": {"reason": "user"}, "revision": 7},
            }) as read:
                client.control_session("S1", "resume")
                self.assertEqual(_MockHostHandler.recorded[-1][2]["expected_domain_revision"], 7)
                client.control_session("S1", "resume", command_id="retry", expected_domain_revision=5)
                self.assertEqual(_MockHostHandler.recorded[-1][2]["expected_domain_revision"], 5)
                read.assert_called_once_with("S1")
            events = list(client.stream_run_events("run-1", follow=False))
            self.assertEqual([e["seq"] for e in events], [1, 2])
            with tempfile.TemporaryDirectory() as tmp:
                dest = Path(tmp) / "project"
                failures = client.download_publication("S1", "m1", dest, tree=True)
                self.assertEqual(failures, 0)
                self.assertTrue((dest / "Sessions/S1/workspace/paper/main.tex").is_file())
                self.assertTrue((dest / "Sessions/S1/workspace/paper/notes/ref.bib").is_file())
        finally:
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    unittest.main()
