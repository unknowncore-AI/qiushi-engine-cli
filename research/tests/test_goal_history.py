import json
import unittest

from aros_research.context.step_events import _run_events, _session_read_view


class GoalHistoryTests(unittest.TestCase):
    def test_only_an_accepted_edit_can_replace_the_proposal(self):
        run = {"kind": "core", "id": "r", "spec": {"messages": []}}
        receipt = {"goal": "Measure both samples", "revision": 3, "source_message_id": "h"}
        for result, error, accepted in ((receipt, False, True), (receipt, True, False),
                                        (dict(receipt, goal="Measure one sample"), False, False),
                                        (dict(receipt, caveat="Pending supply"), False, False)):
            request = {"name": "session", "tool_call_id": "edit",
                       "arguments": {"action": "revise_goal", "goal": receipt["goal"], "source_message_id": "h"}}
            batch = {"revision": 7, "messages": [
                {"role": "assistant", "message_id": "ask", "tool_calls": [request]},
                {"role": "tool", "message_id": "answer", "tool_call_id": "edit", "is_error": error,
                 "content": [{"type": "text", "text": json.dumps(result)}]}]}
            proposal, answer = _run_events(run, [({}, batch)], [], set())
            self.assertEqual("goal" not in proposal["tool_calls"][0]["arguments"], accepted)
            self.assertEqual(answer.get("goal_revision"), 3 if accepted else None)
            self.assertEqual(answer["source"]["read_ref"]["message_id"], "answer")
            self.assertEqual(request["arguments"]["goal"], receipt["goal"])

    def test_same_words_from_another_source_remain_in_the_read_receipt(self):
        row = {"id": "human", "kind": "communication", "human_user_id": "one",
               "content": [{"type": "text", "text": "Exclude 17 K."}]}
        other = dict(row, human_user_id="other")
        receipt = {"goal": "Measure", "goal_revision": 2, "budget": {"steps_used": 3},
                   "human_messages": [row, other, dict(row, id="earlier")]}
        event = {"call": {"request": {"name": "session", "arguments": {"action": "read"}}},
                 "content": [{"type": "text", "text": json.dumps(receipt)}]}
        state = {"id": "s", "goal": "Measure", "goal_revision": 2}
        result = dict(event)
        _session_read_view(result, state, {"human": row})
        view = json.loads(result["content"][0]["text"])
        self.assertNotIn("goal", view)
        self.assertEqual(view["budget"], receipt["budget"])
        self.assertNotIn("content", view["human_messages"][0])
        self.assertEqual(view["human_messages"][1:], receipt["human_messages"][1:])
        self.assertEqual(json.loads(event["content"][0]["text"]), receipt)

    def test_session_read_links_follow_the_exact_goal_when_history_is_selected(self):
        receipt = {"goal": "Only after repair", "original_goal": "Calibrate both paths", "goal_revision": 2,
                   "human_messages": [{"id": "h1", "kind": "original_goal", "goal_reference": "original_goal"},
                                      {"id": "h2", "kind": "goal_revision", "goal_reference": "goal"}]}
        original = json.dumps(receipt)
        for revision, goal in ((2, receipt["goal"]), (3, receipt["goal"]), (3, "Changed")):
            view = {"content": [{"type": "text", "text": original}]}
            _session_read_view(view, {"goal": goal, "goal_revision": revision}, {})
            saved = json.loads(view["content"][0]["text"])
            first, revised = saved["human_messages"]
            self.assertEqual(saved[first["goal_reference"]], receipt["original_goal"])
            if revision == 2:
                self.assertNotIn("goal", saved)
                self.assertEqual(revised["goal_reference"], "current goal above")
            else:
                self.assertEqual(saved[revised["goal_reference"]], receipt["goal"])
