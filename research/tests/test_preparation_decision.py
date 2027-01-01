"""An answered question and its original reply identify one Session instruction."""
import json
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

    def test_active_loop_rejects_a_new_start_but_keeps_the_original_question_and_receipt(self):
        route = {"agent": "Agent3", "phase": "Execute"}

        def propose(call):
            return self.service.handle_session(self.sid, {"action": "start_loop", **route},
                actor="SessionSpirit", run_id=self.run, tool_call_id=call)

        question = propose("proposal")["decision"]
        resolved = self.service.resolve_decision(question["id"], "Go on")
        saved = self.invoke("authorized", decision_id=question["id"], **route)
        self.reopen()
        before = self.service.snapshot(self.sid)
        with self.assertRaisesRegex(ValueError, "already has an active Loop"):
            propose("duplicate")
        self.assertEqual(propose("proposal")["decision"], resolved)
        self.assertEqual(self.invoke("repeat", decision_id=question["id"], **route), saved)
        after = self.service.snapshot(self.sid)
        for key in ("current_loop", "decisions", "conversation", "loops"):
            self.assertEqual(after[key], before[key])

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

    def test_edit_and_human_answer_keep_their_own_authors_after_reopening(self):
        change = dict(goal="Study candidate B at two scales", reason="Narrow the scope", expected_revision=1)
        edit = self.invoke("correct", "revise_goal", decision_id="1", **change)
        self.reopen()
        self.assertEqual(edit, self.invoke("correct", "revise_goal", source_message_id=self.reply, **change))
        state = self.service.context_state(self.sid)
        self.assertEqual(state["goal_source"]["source_message_id"], self.reply)
        inputs, _ = self.service.compiler.compile(state, actor="Agent3")
        view = {m["message_id"]: m["content"] for m in inputs}
        source = json.loads(view["context-goal"][0]["text"])["source"]
        self.assertEqual((source["actor"], source["source_actor"]), ("SessionSpirit", "human"))
        self.assertIn("Include B only and proceed.", str(view[self.reply]))
        self.assertEqual(json.dumps(inputs).count(change["goal"]), 1)
        self.service.revise_goal(self.sid, "Study C instead", expected_revision=2, reason="New measurement")
        state = self.service.context_state(self.sid)
        current, _ = self.service.compiler.compile(state, actor="Agent1")
        self.assertNotIn(change["goal"], str(current))
        self.assertIn(change["goal"], str(state["conversation"]))

    def test_late_reply_cannot_replace_an_intervening_goal_by_either_reference(self):
        question = self.service.request_decision(self.sid, "Keep B?", ["Yes", "No"],
            actor="SessionSpirit", run_id=self.run)
        self.service.revise_goal(self.sid, "Only C", expected_revision=1, reason="New requirement")
        self.service.resolve_decision(question["id"], "Yes")
        answer = self.service.store.one("""SELECT id FROM research_messages WHERE kind='decision_reply'
                                            ORDER BY seq DESC LIMIT 1""")["id"]
        for key, value in (("source_message_id", answer), ("decision_id", question["id"])):
            with self.assertRaisesRegex(ValueError, "stale"):
                self.invoke(key, "revise_goal", **{key: value}, expected_revision=2, goal="Only B", reason="Yes")
            with self.assertRaisesRegex(ValueError, "stale"):
                self.invoke("start-" + key, **{key: value})
        self.assertEqual(self.service.context_state(self.sid)["goal"], "Only C")
