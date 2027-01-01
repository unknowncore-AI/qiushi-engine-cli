from pathlib import Path
import sqlite3
import tempfile
import unittest

from aros_research.database import connect


class DeliveryTests(unittest.TestCase):
    def test_create_receipt_reuses_only_the_exact_saved_run_spec(self):
        import json
        from aros_research.core.dispatch import _commit_delivery, admit_step
        from aros_research.core.service import ResearchService
        from aros_research.core.store import encode

        root = self.enterContext(tempfile.TemporaryDirectory())
        db = connect(Path(root) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        sid = service.create_session(goal="Observe Δ only after repair.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        service.start_loop(sid, include_snapshot=False)
        run = admit_step(service, sid, execution_allowed=True)
        source = service.store.require("research_runs", run)["spec"]
        spec = json.loads(source)
        key = {"run": run}

        def read():
            return service.store.one("SELECT * FROM research_outbox WHERE run_id=:run AND operation='create'", key)

        original = read()
        self.assertEqual(original["payload"], source)
        for saved in ({"spec": spec, "initial_context_refresh": True},
                      {"spec": spec, "initial_job_deliveries": [{"delivery_id": "sample"}]},
                      {**spec, "messages": []}):
            with service.store.transaction(sid):
                db.execute("UPDATE research_outbox SET payload=:payload, state='pending' WHERE run_id=:run",
                           {**key, "payload": encode(saved)})
            _commit_delivery(service, read(), saved, None)
            self.assertEqual(read()["payload"], encode(saved))
        with service.store.transaction(sid):
            db.execute("UPDATE research_outbox SET payload=:payload, state='pending' WHERE run_id=:run",
                       {**key, "payload": source})
        _commit_delivery(service, original, spec, None)
        _commit_delivery(service, original, spec, None)
        saved = read()
        self.assertEqual((saved["command_id"], saved["state"]), (original["command_id"], "done"))
        self.assertEqual(json.loads(saved["payload"]), {"spec_ref": run})
        self.assertEqual(service.store.require("research_runs", run)["spec"], source)

    def test_contention_preserves_retry_identity_and_later_errors_remain_visible(self):
        from unittest.mock import patch
        from aros_research.core.service import ResearchService
        from aros_research.core.dispatch import admit_step, dispatch

        with tempfile.TemporaryDirectory() as root:
            db = connect(Path(root) / "research.sqlite")
            try:
                service = ResearchService(db, None)
                sid = service.create_session(goal="Compare two samples.", scope={"user_id": "u", "workspace_id": "w"},
                    workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False)["id"]
                service.start_loop(sid, include_snapshot=False)
                run = admit_step(service, sid, execution_allowed=True)
                def command():
                    return service.store.one("SELECT command_id, state, error FROM research_outbox "
                                             "WHERE run_id=:run AND operation='create'", {"run": run})
                initial = command()
                self.assertEqual(initial["state"], "pending")
                locked = sqlite3.OperationalError("contention")
                locked.sqlite_errorcode = sqlite3.SQLITE_BUSY
                with patch("aros_research.core.dispatch._dispatch_command",
                           side_effect=[locked, ValueError("invalid request")]) as deliver:
                    params = {"command_ids": [initial["command_id"]]}
                    self.assertEqual(dispatch(service, sid, **params), {run})
                    self.assertEqual(command(), initial)
                    dispatch(service, sid, **params)
                    self.assertEqual([call.args[1]["command_id"] for call in deliver.call_args_list],
                                     [initial["command_id"]] * 2)
                    self.assertIn("invalid request", command()["error"])
            finally:
                db.close()

    def test_http_contention_after_message_commit_keeps_the_original_command(self):
        from http.client import HTTPConnection
        import json
        from threading import Thread
        from unittest.mock import Mock
        from aros_research.api import ResearchApplication, ResearchHTTPServer

        busy = sqlite3.OperationalError("busy")
        busy.sqlite_errorcode = sqlite3.SQLITE_BUSY
        wake = Mock(side_effect=[busy, sqlite3.OperationalError("database is locked"), None])
        root = self.enterContext(tempfile.TemporaryDirectory())
        app = ResearchApplication(root, None, user_id="u", wake=wake)
        with app.service() as service:
            sid = service.create_session(goal="Review the observations.", scope={"user_id": "u", "workspace_id": "w"},
                workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        server = self.enterContext(ResearchHTTPServer(("127.0.0.1", 0), app))
        thread = Thread(target=server.serve_forever, args=(0.01,))
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        client = HTTPConnection(*server.server_address, timeout=5)
        self.addCleanup(client.close)
        request = json.dumps({"command_id": "same-input", "text": "Use the second observation."})

        def send():
            client.request("POST", f"/v1/research/sessions/{sid}/messages", request)
            response = client.getresponse()
            return response.status, json.load(response)

        status, error = send()
        self.assertEqual((status, error["code"]), (503, "database_busy"))
        self.assertIn("command_id", error["message"])
        with app.service() as service:
            saved, = service.store.all("SELECT id FROM research_messages WHERE session_id=:id AND kind='communication'",
                                       {"id": sid})
        with self.assertLogs("aros_research.api", level="ERROR"):
            self.assertEqual(send()[0], 500)
        status, message = send()
        self.assertEqual((status, message["id"]), (200, saved["id"]))
