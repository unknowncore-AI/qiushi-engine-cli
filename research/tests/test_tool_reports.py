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
