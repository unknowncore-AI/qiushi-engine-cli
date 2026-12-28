"""A committed human exchange remains readable while another session writes."""
import sqlite3
import tempfile
import unittest
from pathlib import Path

from aros_research.core.service import ResearchService
from aros_research.database import connect


class ReplyReplayTests(unittest.TestCase):
    def test_delivered_command_can_be_replayed_while_another_writer_is_active(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        path = Path(root.name) / "research.sqlite"
        db = connect(path)
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        sid = service.create_session(goal="Keep the original reading.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root.name, model={"model": "fixture"}, sync_instruction_files=False)["id"]

        def submit(text):
            msg = service.message(sid, text, command_id="send")
            return service.response_to_message(sid, msg["id"], command_id="respond")

        receipt = submit("Explain the reading.")
        db.execute("PRAGMA busy_timeout=0")
        writer = sqlite3.connect(path)
        self.addCleanup(writer.close)
        writer.execute("BEGIN IMMEDIATE")
        self.assertEqual(submit("Explain the reading."), receipt)
        with self.assertRaisesRegex(ValueError, "different operation"):
            submit("Change the reading.")

    def test_restart_after_acceptance_recovers_the_reply_without_a_client_retry(self):
        from aros_research.spirit.replies import reconcile_replies, reply_record

        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        path = Path(root.name) / "research.sqlite"
        db = connect(path)
        try:
            service = ResearchService(db, None)
            sid = service.create_session(goal="Keep the original reading.", scope={"user_id": "u", "workspace_id": "w"},
                workspace_root=root.name, model={"model": "fixture"}, sync_instruction_files=False)["id"]
            msg = service.message(sid, "Explain the reading.", command_id="send", request_reply=True)
        finally:
            db.close()
        db = connect(path)
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        self.assertEqual(reply_record(service, msg["id"])["state"], "pending")
        reconcile_replies(service, sid)
        reply = reply_record(service, msg["id"])
        self.assertIsNotNone(reply["run_id"])
        replay = service.response_to_message(sid, msg["id"], command_id="reply:" + msg["id"])
        self.assertEqual(replay, reply["result"])
