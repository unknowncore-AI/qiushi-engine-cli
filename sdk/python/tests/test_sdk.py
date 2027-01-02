"""Verify local service discovery, session operations, SSE streaming, and tree downloads."""
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import BytesIO, StringIO
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import patch

from aros_sdk import ArosClient, discover_local_service
from aros_sdk.fetch import main as fetch_main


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
        elif self.path in ("/v1/research/sessions/S1?view=workspace&projection=outputs",
                           "/v1/research/sessions/S1?view=workspace&projection=outputs&step=3&previous_files=0"):
            self._send_json({"id": "S1", "steps": [
                {"id": "step3", "ordinal": 3, "run_id": "r3", "status": "committed"}
            ]})
        elif self.path in ("/v1/research/sessions/S1/steps/step3?view=record",
                           "/v1/research/sessions/S1/steps/step3?view=record&previous_files=1"):
            self._send_json({
                "id": "step3", "ordinal": 3, "run_id": "r3", "session_id": "S1", "status": "committed",
                "outputs": {"files": [
                    {"artifact_index": 2, "mode": "snapshot", "path": "Sessions/S1/workspace/main.tex",
                     "snapshot_id": "saved", "snapshot_path": "workspace/main.tex"}
                ]},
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
    def test_a_lost_creation_reply_exposes_the_original_command_without_resending(self):
        from http.client import RemoteDisconnected

        client = ArosClient()
        with patch.object(client, "capabilities", return_value={"workspace_mode": "single", "workspace_root": "/study"}), \
                patch.object(client.host, "_json", side_effect=[RemoteDisconnected(), {"id": "S1"}]) as send:
            with self.assertRaises(RemoteDisconnected) as lost:
                client.create_session("Measure")
            send.assert_called_once()
            original = send.call_args
            command = original.args[1]["command_id"]
            self.assertEqual(lost.exception.command_id, command)
            self.assertEqual(" ".join(lost.exception.__notes__).count(command), 1)
            self.assertEqual(client.create_session("Measure", command_id=command), {"id": "S1"})
            self.assertEqual(send.call_args, original)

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

            copy = Path(root) / "backup"
            (copy / "service").mkdir(parents=True)
            (copy / "service/config.json").write_bytes((state / "service/config.json").read_bytes())
            with patch.object(ArosClient, "health") as health:
                with self.assertRaisesRegex(ValueError, "different data directory"):
                    ArosClient.from_local(copy)
                health.assert_not_called()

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

    def test_latest_empty_step_suggests_an_earlier_step_without_fetching_it(self):
        client = ArosClient(bearer_token="")
        step = {"id": "last", "ordinal": 3, "status": "committed", "run_id": "r3"}
        session = {"id": "S1", "steps": [step]}
        path = "/v1/research/sessions/S1/steps/last?view=record"
        empty = "The publication declares no files"
        record = dict(step, session_id="S1", outputs=None)
        with patch.object(client.host, "_json", side_effect=[session, record]) as read:
            client.results.step("S1")
            read.assert_called_with(path)

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "files"
            for number, hint, expected in (
                (None, 1, empty + ". Pass step=1 to download the earlier files."),
                (3, 1, empty), (None, None, empty), (None, True, empty), (None, 0, empty), (None, 3, empty),
            ):
                response = dict(record)
                if hint is not None:
                    response["trace"] = {"previous_files_step": hint}
                with self.subTest(number=number, hint=hint), patch.object(
                    client.host, "_json", side_effect=[session, response]
                ) as read:
                    with self.assertRaises(ValueError) as failure:
                        client.download_step("S1", dest, step=number)
                    self.assertEqual(str(failure.exception), expected)
                    self.assertFalse(dest.exists())
                    self.assertEqual(read.call_count, 2)
                    self.assertEqual(read.call_args.args[0], path + ("&previous_files=1" if number is None else ""))

    def test_download_uses_only_the_selected_publication_and_preserves_old_filenames(self):
        client = ArosClient(bearer_token="")
        files = [{"mode": "snapshot", "path": "first/报告.csv", "snapshot_id": "saved", "snapshot_path": "报告.csv"},
                 {"mode": "current", "path": "later/报告.csv"},
                 {"mode": "current", "path": "third/报告.csv", "artifact_index": 1}]
        row = {"session_id": "S1", "id": "st3", "ordinal": 3, "status": "committed", "run_id": "r3",
               "outputs": {"files": files}, "trace": {}}
        page = {"id": "S1", "steps": [row]}

        def content(file):
            stream = BytesIO(file["path"].encode())
            stream.status, stream.headers = 200, {}
            return stream

        with tempfile.TemporaryDirectory() as tmp, patch.object(client.results, "open_file", side_effect=content):
            for step, suffix in ((3, "&step=3&previous_files=0"), (None, "")):
                with patch.object(client.host, "_json", return_value=page) as read:
                    dest = Path(tmp) / str(step)
                    self.assertEqual(client.download_step("S1", dest, step=step), 0)
                    read.assert_called_once_with("/v1/research/sessions/S1?view=workspace&projection=outputs" + suffix)
                    for name, file in zip(["file-1", "file-2", "1"], files, strict=True):
                        self.assertEqual((dest / (name + "-报告.csv")).read_bytes(), file["path"].encode())

    def test_download_rejects_a_projected_step_from_another_session(self):
        client = ArosClient(bearer_token="")
        row = {"session_id": "other", "id": "st3", "ordinal": 3, "status": "committed", "run_id": "r3",
               "outputs": {"files": [{"mode": "current", "path": "table.csv"}]}, "trace": {}}
        with tempfile.TemporaryDirectory() as tmp, patch.object(
                client.host, "_json", return_value={"id": "S1", "steps": [row]}) as read:
            with self.assertRaisesRegex(ValueError, "different session"):
                client.download_step("S1", Path(tmp) / "files")
            self.assertEqual(read.call_count, 1)

    def test_download_counts_snapshot_and_transfer_failures_without_retrying_missing_paths(self):
        client = ArosClient(bearer_token="")
        error = {"artifact_index": 0, "code": "missing", "path": "study/workspace/table.csv",
                 "snapshot_id": "saved", "snapshot_path": "workspace/table.csv"}
        saved = {"artifact_index": 1, "mode": "snapshot", "path": "study/table.csv",
                 "snapshot_id": "saved", "snapshot_path": "table.csv"}
        live = {"artifact_index": 2, "mode": "current", "path": "study/notes.md"}
        publication = {"outputs": {"file_errors": [error], "files": [saved, live]}}
        content = BytesIO(b"original")
        content.status, content.headers = 200, {}
        with tempfile.TemporaryDirectory() as root, patch("sys.stdout", new_callable=StringIO) as log, \
                patch.object(client.results, "open_file", side_effect=[content, OSError("offline")]) as read:
            dest = Path(root) / "downloads" / "mixed"
            with patch.object(client.results, "step", return_value=publication):
                self.assertEqual(client.download_step("S1", dest), 2)
                with self.assertRaises(FileExistsError):
                    client.download_step("S1", dest)
            self.assertEqual([args.args[0] for args in read.call_args_list], [saved, live])
            self.assertEqual(list(dest.iterdir()), [dest / "1-table.csv"])
            self.assertEqual((dest / "1-table.csv").read_bytes(), b"original")
            self.assertIn("artifacts[0] study/workspace/table.csv: missing in snapshot", log.getvalue().splitlines())
            self.assertEqual(error["snapshot_id"], "saved")
            self.assertIn("offline", log.getvalue())
            failed = Path(root) / "failed"
            publication["outputs"]["files"] = []
            with patch.object(client.results, "message", return_value=publication):
                self.assertEqual(client.download_publication("S1", "m1", failed, tree=True), 1)
            self.assertFalse(failed.exists())
            self.assertEqual(read.call_count, 2)

    def test_tree_download_normalizes_windows_paths_and_rejects_external_roots(self):
        client = ArosClient(bearer_token="")
        file = {"artifact_index": 0, "mode": "current", "path": r"study\deliverables\报告.csv"}
        content = b"wavelength,signal\n"
        response = BytesIO(content)
        response.status, response.headers = 200, {"Content-Length": str(len(content))}
        with tempfile.TemporaryDirectory() as root, patch.object(client.results, "step", return_value={"outputs": {"files": [file]}}), \
                patch.object(client.results, "open_file", return_value=response):
            destination = Path(root) / "tree"
            self.assertEqual(client.download_step("S1", destination, tree=True), 0)
            self.assertEqual((destination / "study/deliverables/报告.csv").read_bytes(), content)

        for invalid in (r"C:\temp\bad.csv", r"\rooted\bad.csv", r"..\outside.csv", "workspace:///outside.csv",
                        "./C:/report.csv", r"study\D:report.csv", "study/C:/report.csv", "https://host/file", "a\0b"):
            bad = {"artifact_index": 0, "mode": "current", "path": invalid}
            with (
                self.subTest(path=invalid),
                tempfile.TemporaryDirectory() as root,
                patch.object(client.results, "step", return_value={"outputs": {"files": [bad]}}),
                patch.object(client.results, "open_file") as transfer,
                patch("sys.stdout", new_callable=StringIO) as log,
            ):
                destination = Path(root) / "tree"
                self.assertEqual(client.download_step("S1", destination, tree=True), 1)
                self.assertIn("workspace-relative filename", log.getvalue())
                transfer.assert_not_called()
                self.assertEqual(list(destination.iterdir()), [])

    def test_download_does_not_replace_a_file_created_during_the_transfer(self):
        client = ArosClient(bearer_token="")
        file = {"artifact_index": 2, "mode": "current", "path": "study/report.txt"}
        step = {"outputs": {"files": [file]}}
        with tempfile.TemporaryDirectory() as root, patch.object(client.results, "step", return_value=step):
            for tree in (True, False):
                dest = Path(root) / ("project" if tree else "indexed")
                target = dest / ("study/report.txt" if tree else "2-report.txt")

                def concurrent_write(_):
                    target.write_bytes(b"new local file")
                    response = BytesIO(b"download")
                    response.status, response.headers = 200, {}
                    return response

                with patch.object(client.results, "open_file", side_effect=concurrent_write):
                    self.assertEqual(client.download_step("S1", dest, tree=tree), 1)
                self.assertEqual(target.read_bytes(), b"new local file")
                self.assertEqual(list(target.parent.iterdir()), [target])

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
                dest = Path(tmp) / "new exports" / "project"
                failures = client.download_publication("S1", "m1", dest, tree=True)
                self.assertEqual(failures, 0)
                self.assertTrue((dest / "Sessions/S1/workspace/paper/main.tex").is_file())
                self.assertTrue((dest / "Sessions/S1/workspace/paper/notes/ref.bib").is_file())
                step_dir = Path(tmp) / "latest"
                self.assertEqual(client.download_step("S1", step_dir), 0)
                self.assertEqual((step_dir / "2-main.tex").read_bytes(), b"% manuscript content\n")
                self.assertEqual(_MockHostHandler.recorded[-1][1],
                                 "/v1/files/content?path=workspace%2Fmain.tex&snapshot_id=saved")
                cli_dir = Path(tmp) / "steps" / "step3"
                with patch("sys.argv", ["aros-fetch", url, "S1", "--step", "3", str(cli_dir), "--tree"]):
                    fetch_main()
                self.assertEqual((cli_dir / "Sessions/S1/workspace/main.tex").read_bytes(), b"% manuscript content\n")
        finally:
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    unittest.main()
