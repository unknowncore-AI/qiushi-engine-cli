from copy import deepcopy
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase

from aros_research.trace_native import render
from aros_research.ttcs._runs import RunBindings, project_run, transaction


class ToolReports(TestCase):
    def test_trace_and_reopened_branch_distinguish_late_reports_from_direct_results(self):
        events = []
        for key, failed in (("direct", False), ("reported", False), ("failed", True)):
            result = {"tool_call_id": key, "is_error": failed, "assets": [{"uri": "file:raw"}],
                      "content": [{"type": "text", "text": "Original message?"}]}
            data = {"result": result}
            if key != "direct":
                data["reconciliation"] = {"command_id": "private-" + key}
            events.append({"run_id": "run", "seq": len(events) + 1, "kind": "tool_completed", "data": data})
        original = deepcopy(events)
        files, state = render(None, events, run_id="run", actor="Agent1")
        spec = {"run_id": "run", "domain": {"kind": "research_task", "id": "review"}}
        snapshot = {"spec": spec, "revision": 1, "status": "running", "last_event_seq": 0}
        gateway = SimpleNamespace(events=lambda run, after: events[after:],
                                  get=lambda run: dict(snapshot, revision=2, status="completed", last_event_seq=3))
        with TemporaryDirectory() as root:
            path = Path(root) / "branch.sqlite"
            runs = RunBindings(path, gateway)
            with transaction(path, write=True, owner=("ttcs", "task")) as db:
                runs.attach(db, "ttcs:task", "review", spec)
                runs._snapshot(db, "run", snapshot)
            runs.refresh("ttcs:task")
            row, = RunBindings(path, gateway).rows("ttcs:task")
            by_id = {item["tool_call_id"]: item for item in project_run(row)["tool_results"]}
        self.assertEqual(events, original)
        for event in original:
            result = event["data"]["result"]
            key = result["tool_call_id"]
            blocks = result["content"]
            if key != "direct":
                status = "failure" if key == "failed" else "success"
                note = f"An unknown tool outcome was later reported as a {status}."
                blocks = [{"type": "text", "text": note}, *blocks]
            self.assertEqual(by_id[key], {**result, "content": blocks})
            self.assertEqual(files[state["tools"][key]["output_file"]], "\n\n".join(b["text"] for b in blocks))

    def test_parallel_tools_publish_one_final_page_per_turn_and_resume_at_batch_edges(self):
        from unittest.mock import patch
        from aros_research import trace_native

        events = []

        def emit(kind, **data):
            events.append({"run_id": "run", "seq": len(events) + 1, "kind": kind, "data": data})

        emit("turn_started", turn_id="first", turn_count=1)
        emit("model_delta", text_delta="Looking up observations")
        for i in range(12):
            emit("tool_started", tool_call_id=str(i), name=f"read_{i}")
        emit("turn_started", turn_id="second", turn_count=2)
        emit("model_delta", text_delta="Comparing")
        for i in reversed(range(12)):
            emit("tool_completed", tool_call_id=str(i), is_error=i == 2)
        emit("model_delta", text_delta=" results")
        emit("completed")

        options = dict(run_id="run", actor="Agent1", layout="compact")
        with patch.object(trace_native, "_turn_page", wraps=trace_native._turn_page) as page:
            files, state = render(None, events, **options)
            self.assertEqual(page.call_count, 2)
        self.assertEqual(state["pages"], {})
        self.assertIn("read_2 · error", files["Turn_1.md"])
        self.assertEqual(files["Turn_1.md"].count(" · completed"), 11)
        self.assertIn("Comparing results", files["Turn_2.md"])
        for boundary in (1, 2, 14, 15, 16, 25, 28):
            with self.subTest(boundary=boundary):
                partial, checkpoint = render(None, events[:boundary], **options)
                tail, resumed = render(checkpoint, events[boundary:], **options)
                self.assertEqual((partial | tail, resumed), (files, state))
