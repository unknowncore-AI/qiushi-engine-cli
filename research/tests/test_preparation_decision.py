"""An answered question and its original reply identify one Session instruction."""
from pathlib import Path
import tempfile
import unittest

from aros_research.core.service import ResearchService
from aros_research.database import connect


class PreparationDecisionTests(unittest.TestCase):
    def setUp(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        self.path = Path(root.name) / "research.sqlite"
        self.reopen()
        self.sid = self.service.create_session("Compare candidates", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root.name, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        self.run = self.service.spirit(self.sid, command_id="prepare")["id"]
        self.question = self.service.request_decision(self.sid, "Include corrections and proceed?",
            ["Yes", "No"], actor="SessionSpirit", run_id=self.run)
        self.service.resolve_decision(self.question["id"], "Include B only and proceed.")
        self.reply = self.service.store.one("SELECT id FROM research_messages WHERE kind='decision_reply'")["id"]

    def reopen(self):
        db = connect(self.path)
        self.addCleanup(db.close)
        self.service = ResearchService(db, None)

    def invoke(self, call, action="start_loop", **source):
        return self.service.handle_session(self.sid, dict(action=action, **source),
            actor="SessionSpirit", run_id=self.run, tool_call_id=call)["result"]["content"]

    def test_single_reply_revises_and_starts_then_replays_after_a_later_edit(self):
        self.invoke("revise", "revise_goal", decision_id="1", goal="Compare B only",
                    reason="New scope", expected_revision=1)
        saved = self.invoke("first", decision_id="1")
        self.service.revise_goal(self.sid, "Include C too", expected_revision=2, reason="New goal")
        self.service.pause(self.sid)
        self.reopen()
        self.assertEqual(self.invoke("again", source_message_id=self.reply), saved)
        self.assertEqual(self.invoke("long", decision_id=self.question["id"]), saved)
        snapshot = self.service.snapshot(self.sid)
        self.assertEqual(snapshot["status"], "paused")
        self.assertEqual([loop["goal_revision"] for loop in snapshot["loops"]], [2])

    def test_reply_first_and_conflicting_references(self):
        original = self.service.store.one("SELECT id FROM research_messages WHERE kind='original_goal'")["id"]
        with self.assertRaisesRegex(ValueError, "same human reply"):
            self.invoke("wrong", source_message_id=original, decision_id="1")
        saved = self.invoke("first", source_message_id=self.reply)
        self.assertEqual(self.invoke("again", decision_id="1"), saved)
        self.assertEqual(self.invoke("both", decision_id="1", source_message_id=self.reply), saved)
        with self.assertRaises(ValueError):
            self.invoke("changed", decision_id="1", mode="writing")
        self.assertEqual(len(self.service.snapshot(self.sid)["loops"]), 1)

    def test_unrelated_revision_still_supersedes_a_decision(self):
        self.service.revise_goal(self.sid, "Investigate D", expected_revision=1, reason="New goal")
        for source in (dict(decision_id="1"), dict(source_message_id=self.reply)):
            with self.assertRaises(ValueError):
                self.invoke("late", **source)
        self.assertFalse(self.service.snapshot(self.sid)["loops"])
