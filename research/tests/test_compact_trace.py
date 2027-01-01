"""Readable turn pages keep native payloads complete without retaining them in outbox."""
import json
from pathlib import Path
import re
import tempfile
import unittest

from aros_research import trace_native


class CompactTraceTests(unittest.TestCase):
    def event(self, seq, kind, **data):
        return {"run_id": "run", "seq": seq, "kind": kind, "data": data}

    def test_context_replacement_retires_only_selected_inputs_across_reopen(self):
        user = dict(role="user", message_id="correction", content=[dict(type="text", text="Use 612 nm")])
        job = dict(role="user", message_id="fit", content=[dict(type="text", text="residual = 0.01")])
        events = [self.event(1, "input_received", message=user),
                  self.event(2, "input_received", message=job, job_delivery_id="job-1"),
                  self.event(3, "context_changed", command_id="select", context_version=1,
                             message_count=2, applied_input_ids=["correction"]),
                  self.event(4, "message_added", message=job)]
        first, saved = trace_native.render(None, events[:2], run_id="run", actor="Agent3", layout="compact")
        self.assertIn("[Background result](Inputs/00000002-user.md) · queued", first["README.md"])
        changed, saved = trace_native.render(json.loads(json.dumps(saved)), events[2:3], run_id="run", actor="Agent3")
        self.assertEqual(saved["queued_inputs"], {"fit": 1})
        self.assertEqual(saved["inputs"][0]["applied_event"], 3)
        self.assertEqual(saved["inputs"][0]["event"], 1)
        self.assertEqual(changed["README.md"].count("queued"), 1)
        self.assertIn("/input-page?event=1", first["Inputs/00000001-user.md"])
        last, saved = trace_native.render(saved, events[3:], run_id="run", actor="Agent3")
        self.assertNotIn("queued", last["README.md"])
        self.assertIn("[Background result]", last["README.md"])
        self.assertEqual(last["Inputs/00000002-user.md"], "residual = 0.01")
        self.assertEqual((first | changed | last, saved),
                         trace_native.render(None, events, run_id="run", actor="Agent3", layout="compact"))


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

    def test_stream_fragments_stay_with_their_attempt_and_original_cursor(self):
        initial = self.event(1, "turn_started", turn_id="step", attempt_id="a", turn_count=1)
        _, previous = trace_native.render(None, [initial], run_id="run", actor="Core")
        events = [
            self.event(2, "model_delta", attempt_id="a", text_delta="First "),
            self.event(3, "model_delta", attempt_id="a", text_delta="response."),
            self.event(4, "model_delta", attempt_id="b", text_delta="Second "),
            self.event(5, "model_delta", attempt_id="b", data={"delta": {"type": "thinking_delta", "thinking": "Note."}}),
            self.event(6, "model_delta", attempt_id="b", text_delta="response."),
        ]
        files, state = trace_native.render(previous, [*reversed(events), events[0]], run_id="run", actor="Core")
        turns = state["turns"]["step"]["attempts"]
        self.assertEqual(turns["a"]["stream_text"], "First response.")
        self.assertEqual(turns["b"]["stream_text"], "Second response.")
        self.assertEqual(turns["b"]["stream_reasoning"], "Note.")
        self.assertNotIn("stream_reasoning", turns["a"])
        self.assertIn("Second response.", files["Turn-000001.md"])
        self.assertEqual((state["event_cursor"], previous["event_cursor"]), (6, 1))
        self.assertEqual(list(previous["turns"]["step"]["attempts"]), ["a"])

    def test_large_parallel_results_stay_out_of_index_and_old_payloads_are_not_rewritten(self):
        state, published, seq = None, {}, 0
        def deliver(kind, **data):
            nonlocal state, seq
            seq += 1
            files, state = trace_native.render(state, [self.event(seq, kind, **data)], run_id="run", actor="Core")
            published.update(files)
            return files
        deliver("turn_started", turn_id="first", attempt_id="first-attempt", turn_count=1)
        for n in range(64):
            deliver("tool_requested", tool_call_id=f"call-{n}", name="read", arguments={"file": n})
        payloads = [f"Full scientific result {n}\n" + "x" * (96 * 1024) for n in range(64)]
        for n, body in enumerate(payloads):
            files = deliver("tool_completed", result={"tool_call_id": f"call-{n}", "content": [{"type": "text", "text": body}]})
            self.assertEqual(len([path for path in files if path.endswith("-result.md")]), 1)
            self.assertNotIn(body, json.dumps(state))
        self.assertLess(len(json.dumps(state)), 64 * 1024)
        page = published["Turn-000001.md"]
        targets = re.findall(r"\]\(([^)]+)\)", page)
        self.assertEqual(len(targets), 128)
        self.assertTrue(all(path in published for path in targets))
        for n, body in enumerate(payloads):
            self.assertEqual(published[f"Tools/Turn-000001-{n + 1:02d}-read-result.md"], body)
        self.assertFalse(any("/Attempt-" in path or "/Tools/" in path for path in published))
        files = deliver("turn_started", turn_id="second", attempt_id="second-attempt", turn_count=2)
        self.assertNotIn("Turn-000001.md", files)
        self.assertNotIn("first", state["pages"])
        deliver("model_delta", text_delta="The next conclusion.")
        self.assertEqual(list(state["pages"]), ["second"])

    def test_late_tool_result_updates_its_original_turn_without_losing_either_response(self):
        events = [self.event(1, "turn_started", turn_id="first", attempt_id="a", turn_count=1),
                  self.event(2, "message_added", message={"role": "assistant", "content": [{"type": "text", "text": "First response."}],
                      "tool_calls": [{"tool_call_id": "late", "name": "calculate", "arguments": {"x": 1}}]}),
                  self.event(3, "turn_started", turn_id="second", attempt_id="b", turn_count=2),
                  self.event(4, "model_delta", text_delta="Second response.")]
        files, state = trace_native.render(None, events, run_id="run", actor="Core")
        self.assertEqual(set(state["pages"]), {"first", "second"})
        tail, state = trace_native.render(state, [self.event(5, "tool_completed", result={"tool_call_id": "late",
            "content": [{"type": "text", "text": "The exact result is 2."}]})], run_id="run", actor="Core")
        files.update(tail)
        self.assertIn("First response.", files["Turn-000001.md"])
        self.assertIn("calculate · completed", files["Turn-000001.md"])
        self.assertIn("Second response.", files["Turn-000002.md"])
        self.assertEqual(files["Tools/Turn-000001-01-calculate-result.md"], "The exact result is 2.")
        self.assertEqual(list(state["pages"]), ["second"])

    def test_existing_layout_keeps_its_links_after_projection_upgrade(self):
        events = [self.event(1, "turn_started", turn_id="turn", attempt_id="a", turn_count=1),
                  self.event(2, "model_delta", text_delta="Retained partial response.")]
        files, previous = trace_native.render(None, events, run_id="run", actor="Core", layout="nested")
        previous.pop("layout")
        previous.pop("pages")
        previous["projection_version"] = 2
        with tempfile.TemporaryDirectory() as root:
            class Gateway:
                def events(self, run_id, after):
                    return [event for event in events if event["seq"] > after]
                def write_text(self, path, text):
                    path = Path(root) / path
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text(text)
            gateway = Gateway()
            for path, text in files.items():
                gateway.write_text("retained/" + path, text)
            result = trace_native.project(gateway, "retained", "run", 2, previous=previous)
            self.assertEqual(result["index"]["layout"], "nested")
            self.assertEqual((Path(root) / "retained/Turn-000001/Attempt-01/Output.md").read_text(), "Retained partial response.")
            self.assertFalse((Path(root) / "retained/Turn-000001.md").exists())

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
