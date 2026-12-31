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
