"""Readable compact trace inputs remain available beside one-page turns."""
import unittest
from aros_research import trace_native


class CompactTraceTests(unittest.TestCase):
    def event(self, seq, kind, **data):
        return {"run_id": "run", "seq": seq, "kind": kind, "data": data}

    def test_compact_trace_retains_initial_and_later_inputs_with_links(self):
        events = [
            self.event(1, "created", spec={"messages": [
                {"role": "user", "content": [{"type": "text", "text": "Original research question."}]}
            ]}),
            self.event(2, "turn_started", turn_id="turn", attempt_id="attempt", turn_count=1),
            self.event(3, "message_added", message={
                "role": "user", "content": [{"type": "text", "text": "Continue with the second measurement."}]
            }),
            self.event(4, "completed", status="completed"),
        ]
        files, state = trace_native.render(None, events, run_id="run", actor="Knowledge", layout="compact")

        self.assertEqual(files["Inputs/Context-000000.md"],
                         "# Context 0\n\n## 1. User\n\nOriginal research question.\n")
        self.assertEqual(files["Inputs/00000003-user.md"], "Continue with the second measurement.")
        self.assertIn("[User input](Inputs/00000003-user.md)", files["README.md"])
        self.assertIn("[Context 0](Inputs/Context-000000.md)", files["README.md"])
        self.assertEqual(state["inputs"], [{"path": "Inputs/00000003-user.md", "role": "user", "event": 3}])

    def test_large_initial_context_keeps_a_lazy_source_pointer(self):
        large = "Long input" * 20000
        events = [
            self.event(1, "created", spec={"messages": [
                {"role": "user", "content": [{"type": "text", "text": large}]}
            ]}),
        ]
        files, state = trace_native.render(None, events, run_id="run", actor="Knowledge", layout="compact")

        pointer = files["Inputs/Context-000000.md"]
        self.assertNotIn(large, pointer)
        self.assertIn("[Open Run](/v1/runs/run)", pointer)
        self.assertIn("[Open event stream](/v1/runs/run/events)", pointer)
        self.assertFalse(state["contexts"]["0"]["inline"])

    def test_completed_tool_then_reply_keeps_input_links_across_reopen(self):
        import json
        events = [
            self.event(1, "created", spec={"messages": [
                {"role": "user", "content": [{"type": "text", "text": "Find the resonance."}]}]}),
            self.event(2, "turn_started", turn_id="a", turn_count=1),
            self.event(3, "message_added", message={"role": "assistant",
                "tool_calls": [{"name": "read", "tool_call_id": "c"}]}),
            self.event(4, "tool_completed", result={"tool_call_id": "c", "content": []}),
            self.event(5, "turn_started", turn_id="b", turn_count=2),
            self.event(6, "message_added", message={"role": "assistant",
                "content": [{"type": "text", "text": "Peak at 1550 nm."}]}),
        ]
        def render(state, batch):
            return trace_native.render(state, batch, run_id="run", actor="Verifier", layout="compact")
        files, state = render(None, events[:4])
        tail, reopened = render(json.loads(json.dumps(state)), events[4:])
        self.assertNotIn("README.md", tail)
        self.assertEqual((files | tail, reopened), render(None, events))
        self.assertIn("read · completed", files["Turn_1.md"])
        self.assertIn("1550 nm", tail["Turn_2.md"])
        self.assertIn("Inputs/Context-000000.md", files["README.md"])
        # An older compact index can record an input event without an exported file.
        reopened["inputs"].append({"role": "user", "event": 7})
        more, _ = render(reopened, [self.event(8, "message_added", message={
            "role": "user", "content": [{"type": "text", "text": "Check the units."}]})])
        self.assertIn("Inputs/00000008-user.md", more["README.md"])
        self.assertNotIn("00000007-user.md", more["README.md"])

    def test_native_creation_links_once_to_the_original_input(self):
        events = [
            self.event(1, "created", command_id="start"),
            self.event(2, "turn_started", turn_id="a", turn_count=1),
            self.event(3, "message_added", message={"role": "assistant",
                "content": [{"type": "text", "text": "Resolve the gap."}]}),
            self.event(4, "message_added", message={"role": "user",
                "content": [{"type": "text", "text": "光" * 24000}]}),
            self.event(5, "turn_started", turn_id="b", turn_count=2),
            self.event(6, "message_added", message={"role": "assistant",
                "content": [{"type": "text", "text": "Shift the grid."}]}),
        ]
        events = [dict(event, run_id="a/b") for event in events]
        files, state = trace_native.render(None, events, run_id="a/b", actor="Knowledge", layout="compact")
        self.assertIn("/v1/runs/a%2Fb/initial-messages", files["Turn_1.md"])
        self.assertNotIn("initial-messages", files["Turn_2.md"])
        self.assertIn("events?after=3&follow=false", files["Inputs/00000004-user.md"])
        # The database can reorder object keys between event batches.
        state["turns"] = dict(reversed(list(state["turns"].items())))
        more, _ = trace_native.render(state, [dict(self.event(7, "message_added", message={
            "role": "assistant", "content": [{"type": "text", "text": "Recheck."}]}), run_id="a/b")],
            run_id="a/b", actor="Knowledge", layout="compact")
        self.assertNotIn("initial-messages", more["Turn_2.md"])
