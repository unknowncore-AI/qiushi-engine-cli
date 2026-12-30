"""Repeated tool output in context must retain every observation and its owner."""
from copy import deepcopy
import json
from unittest import TestCase

from aros_research.context.compiler import ContextCompiler
from aros_research.context.step_events import _run_events


def dialogue(rid, results):
    run = dict(kind="spirit", id=rid, spec={"messages": []})
    messages = []
    for i, (name, value, error) in enumerate(results):
        call = dict(name=name, tool_call_id=str(i), arguments={"path": f"data_{i}.txt"})
        messages.extend([dict(role="assistant", message_id=f"ask_{i}", tool_calls=[call]),
                         dict(role="tool", message_id=f"result_{i}", tool_call_id=str(i), is_error=error,
                              content=[dict(type="text", text=value)])])
    events = _run_events(run, [({}, dict(revision=2, messages=messages))], {}, set())
    header = dict(kind="dialogue_source", session_id="s", run_id=rid, events_available=len(events),
                  runs=[dict(run_id=rid, actor="SessionSpirit", kind="spirit")])
    return header, events


def reading(groups, *, actor="Agent2", max_chars=None):
    state = dict(id="s", mode="discovery", model={}, goal="Measure", original_goal="Measure",
                 goal_revision=1, steps=[], tools=[], conversation=[], context_dialogues=[g[0] for g in groups])
    messages, checkpoint = ContextCompiler().compile(state, actor=actor, step_event_source=lambda **kw: groups,
                                                      history_policy={"max_chars": max_chars})
    text = next(m["content"][0]["text"] for m in messages if m["message_id"] == "context-step-events")
    return [json.loads(line) for line in text.splitlines()[1:-1]], checkpoint["step_event_selection"], text


class EventReadingTests(TestCase):
    def test_only_equal_successful_text_in_the_same_run_and_tool_is_shared(self):
        text = 'SessionSpirit revision_3  数据 {"sha256": "literal"}'
        groups = [dialogue("new", [("read", text, False), ("read", text, True), ("read", text, False),
                                   ("other", text, False), ("read", text + " ", False)]),
                  dialogue("old", [("read", text, False)])]
        saved = deepcopy(groups)
        for actor in ("SessionSpirit", "Agent3"):
            rows, checkpoint, _ = reading(groups, actor=actor)
            self.assertEqual(rows[0]["runs"][0]["actor"], "Spirit")
            results = [row for row in rows if row["kind"] == "tool_result"]
            self.assertEqual([r.get("same_content_as") for r in results], [None, "call-3", None, None, None, None])
            self.assertEqual([r["content"][0]["text"] for r in results if "content" in r],
                             [text, text, text, text, text + " "])
            self.assertTrue(results[2]["is_error"])
            self.assertNotIn("call", results[1])
            self.assertEqual(results[1]["source"]["read_ref"]["message_id"], "result_0")
            self.assertEqual([len(group["selected"]) for group in checkpoint["dialogues"]], [2, 10])
            self.assertEqual(checkpoint["dialogues"][1]["source"]["runs"][0]["actor"], "SessionSpirit")
        self.assertEqual(saved, groups)

    def test_request_outside_the_cut_stays_with_its_result_and_unprinted_text_cannot_be_reused(self):
        groups = [dialogue("r", [("read", "X" * 6000, False)] * 2)]
        rows, _, text = reading(groups, max_chars=2400)
        self.assertLessEqual(len(text), 2400)
        self.assertNotIn("same_content_as", str(rows))
        self.assertEqual(rows[-1]["selection"], "reference_only")
        groups[0][1][:] = groups[0][1][-1:]
        rows, _, _ = reading(groups)
        self.assertEqual(rows[-1]["call"]["request"]["arguments"], {"path": "data_1.txt"})
        self.assertEqual(rows[-1]["call"]["source"]["read_ref"]["message_id"], "ask_1")
