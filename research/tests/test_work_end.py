"""The last applicable Spirit response owns the transition out of a research Loop."""
from pathlib import Path
import tempfile
import unittest

from aros_research import loop_work
from aros_research.core import loops
from aros_research.core.dispatch import admit_step, prepare_run
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.spirit import boundary


class WorkEndTests(unittest.TestCase):
    def setUp(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        db = connect(Path(root.name) / "research.sqlite")
        self.addCleanup(db.close)
        self.service = service = ResearchService(db, None)
        self.sid = sid = service.create_session(goal="Compare two results.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root.name, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        self.early = self.instruction()
        service.start_loop(sid, stage="research", delivery=True, include_snapshot=False)
        run = admit_step(service, sid, execution_allowed=True)
        step = service.store.require("research_runs", run)["step_id"]
        with service.store.transaction(sid):
            db.execute("UPDATE research_steps SET status='committed',meta_trace='{}' WHERE id=:step", {"step": step})
            db.execute("UPDATE research_runs SET consumed=1,status='completed' WHERE id=:id", {"id": run})
        self.step = service.store.require("research_steps", step)

    def instruction(self):
        with self.service.store.transaction(self.sid):
            return self.service.store.message(self.sid, "human", [{"type": "text", "text": "Stop now."}])

    def review(self, parent=None):
        service, sid = self.service, self.sid
        with service.store.transaction(sid):
            session = service.context_state(sid)
            loop = loops.context(service, session)
            self.assertTrue(loop["delivery"])
            run = prepare_run(service, session, actor="SessionSpirit", kind="spirit", messages=[],
                              step=self.step, step_handoff=True, parent=parent)
            seq = service.store.one("SELECT MAX(seq) AS seq FROM research_messages WHERE session_id=:sid", {"sid": sid})
            service.store.save_run_context(run["id"], {"step_handoff": {
                "step_id": self.step["id"], "loop_id": loop["id"], "routing": True, "stage": "research",
                "goal_revision": session["goal_revision"], "delivery_goal_revision": loop["goal_revision"],
                "human_seq": seq["seq"]}})
            service.db.execute("UPDATE research_runs SET status='completed',consumed=1 WHERE id=:id", {"id": run["id"]})
        return {**run, "status": "completed", "snapshot": {}}

    def finish(self, run, *, stop=None, **handoff):
        record = {"Method": "Spirit-Response", "handoff": {"state": "End", **handoff}, "understanding": "Compared."}
        if stop:
            record.update(completion="stop", source_message_id=stop)
        loop_work.refresh(self.service, self.sid)
        with self.service.store.transaction(self.sid):
            self.assertTrue(boundary.consume_review(self.service, run, record))
        return boundary._outcome(self.service, run["id"])["status"]

    def test_stop_is_bound_to_the_current_loop_and_expires_with_its_goal(self):
        current = self.instruction()
        old = self.review()
        self.assertEqual(self.finish(old, stop=self.early), "protocol_correction")
        retry = self.review(old["id"])
        self.assertEqual(self.finish(retry, stop=current), "stop")
        session = self.service.snapshot(self.sid)
        self.assertEqual(session["stopped_by_message_id"], current)
        self.assertIsNone(session["handoff_status"])
        self.service.revise_goal(self.sid, "Consider a third result.", reason="new data", expected_revision=1)
        self.assertNotIn("stopped_by_message_id", self.service.snapshot(self.sid))

    def test_late_review_cannot_overwrite_retry_even_with_clock_skew(self):
        old = self.review()
        retry = self.review(old["id"])
        with self.service.store.transaction(self.sid):
            self.service.db.execute("UPDATE research_runs SET created_at='2020-01-01' WHERE id=:id", {"id": retry["id"]})
        self.assertEqual(self.finish(old, delivery="pending"), "superseded")
        self.assertEqual(self.finish(retry, delivery="fulfilled"), "complete")
        self.assertIsNone(self.service.snapshot(self.sid)["handoff_status"])
        loops.continue_handoff(self.service, self.sid)
        self.assertEqual(len(self.service.snapshot(self.sid)["loops"]), 1)

    def test_changed_goal_does_not_silently_cancel_a_delivery(self):
        self.service.revise_goal(self.sid, "Include uncertainty.", reason="clarification", expected_revision=1)
        first = self.review()
        self.assertEqual(self.finish(first), "protocol_correction")
        self.assertEqual(self.finish(self.review(first["id"]), delivery="pending"), "complete")
        state = self.service.snapshot(self.sid)
        self.assertEqual(state["loop_goal_revision"], 2)
        self.assertEqual(state["handoff_status"], "pending")
        self.assertIn(self.sid, self.service.pending_sessions())
        loops.continue_handoff(self.service, self.sid)
        loops.continue_handoff(self.service, self.sid)
        self.assertEqual([loop["stage"] for loop in self.service.snapshot(self.sid)["loops"]], ["research", "delivery"])

    def test_withdrawn_delivery_cannot_be_promised_again_in_the_same_handoff(self):
        run = self.review()
        self.assertEqual(self.finish(run, delivery="withdrawn", next_loop={"stage": "delivery", "mode": "writing"}),
                         "protocol_correction")
        self.assertEqual(self.finish(self.review(run["id"]), delivery="withdrawn"), "complete")
        self.assertIsNone(self.service.snapshot(self.sid)["handoff_status"])
