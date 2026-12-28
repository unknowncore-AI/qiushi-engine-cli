"""Preserve human replies and Run receipts across contention and interrupted writes."""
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

    def test_create_receipt_and_run_are_committed_together(self):
        from unittest.mock import Mock
        from aros_research.core.dispatch import admit_step, dispatch

        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        db = connect(Path(root.name) / "research.sqlite")
        self.addCleanup(db.close)
        gateway = Mock(spec=["create", "domain_state"])
        gateway.domain_state.side_effect = lambda scope, sid: {
            "scope": scope, "session_id": sid, "state": "running", "revision": 0, "interruption": None}
        service = ResearchService(db, gateway)
        sid = service.create_session(goal="Compare samples.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root.name, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        service.start_loop(sid, include_snapshot=False)
        run = admit_step(service, sid, execution_allowed=True)

        def state():
            return service.store.one("""SELECT r.status,o.state,o.command_id FROM research_runs r
                JOIN research_outbox o ON o.run_id=r.id WHERE r.id=:id AND o.operation='create'""", {"id": run})

        initial = state()
        self.assertEqual(initial["state"], "pending")

        def snapshot(spec, command_id, **kwargs):
            return {"spec": spec, "status": "running", "revision": 1,
                    "messages": spec["messages"], "turn_count": 0, "last_event_seq": 1}

        gateway.create.side_effect = snapshot
        db.execute("""CREATE TRIGGER fail_ack BEFORE UPDATE OF state ON research_outbox
            WHEN NEW.state='done' AND NEW.operation='create'
            BEGIN SELECT RAISE(ABORT,'interrupted receipt'); END""")
        self.assertEqual(dispatch(service, sid), {run})
        self.assertEqual(state(), initial)
        db.execute("DROP TRIGGER fail_ack")
        self.assertEqual(dispatch(service, sid), set())
        self.assertEqual(state(), {**initial, "status": "running", "state": "done"})
        self.assertEqual([call.args[1] for call in gateway.create.call_args_list], [initial["command_id"]] * 2)
