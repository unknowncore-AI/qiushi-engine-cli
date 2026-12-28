"""A published link and its Run-relative artifact must locate the same file."""
import unittest
from unittest.mock import patch

from aros_research import outputs
from aros_research.context.compiler import ContextCompiler


class OutputLocationTests(unittest.TestCase):
    def test_working_file_and_sibling_delivery_share_the_capture_root(self):
        root = "Projects/A #1"
        session = dict(id="s", mode="discovery", tools=[], model={}, goal="Compute", original_goal="Compute",
                       goal_revision=1, conversation=[], steps=[], session_directory=root,
                       working_directory=root + "/runs/one")
        compiler = ContextCompiler()
        for actor in ("Agent3", "SessionSpirit"):
            messages, _ = compiler.compile(session, actor=actor)
            system = messages[0]["content"][0]["text"]
            self.assertIn("workspace:///Projects/A%20%231/runs/one/data.csv", system)
            self.assertIn("workspace:///Projects/A%20%231/deliverables/report.pdf", system)
            self.assertNotIn("workspace:///Sessions/SESSION/", system)
        run = {"kind": "core", "id": "r", "spec": session}
        saved = {"workspace_snapshot": {"snapshot_id": "snap", "relative_path": root}}
        artifacts = [{"path": "data.csv"}, {"path": "../../deliverables/report.pdf"},
                     {"uri": "workspace:///Projects/A%20%231/data.csv"}]
        result = outputs.authored(run, {"artifacts": artifacts}, checkpoint=saved)
        self.assertEqual([file["snapshot_path"] for file in result["files"]],
                         ["runs/one/data.csv", "deliverables/report.pdf", "data.csv"])

    def test_local_path_separators_apply_only_to_relative_file_paths(self):
        run = {"kind": "core", "id": "r", "spec": {"working_directory": "Sessions/s/workspace"}}
        saved = {"workspace_snapshot": {"snapshot_id": "snap", "relative_path": "Sessions/s"}}
        record = {"artifacts": [{"path": path} for path in (
            r"data\a #1.csv", r"..\deliverables\b.md", r"C:\temp\c", r"\\host\share\d",
            r"\rooted", r"..\..\..\..\outside", "workspace:///Sessions/s/data%5Cx")]}
        with patch.object(outputs, "sep", "\\"):
            result = outputs.authored(run, record, checkpoint=saved)
        self.assertEqual([file["snapshot_path"] for file in result["files"]],
                         ["workspace/data/a #1.csv", "deliverables/b.md"])
        self.assertEqual(result["artifacts"][0]["path"], r"data\a #1.csv")
        with patch.object(outputs, "sep", "/"):
            self.assertEqual(outputs.authored(run, record, checkpoint=saved)["files"], [])
