"""A published link and its Run-relative artifact must locate the same file."""
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from aros_research import outputs
from aros_research.context.compiler import ContextCompiler
from aros_research.context.file_locations import notice
from aros_research.knowledge_access import source_path
from aros_research.ttcs.materials import capture_file


class OutputLocationTests(unittest.TestCase):
    def test_shared_paths_in_a_new_and_relocated_run_use_the_right_command_directory(self):
        session = dict(id="s", mode="discovery", tools=[], model={}, goal="Compute", original_goal="Compute",
                       goal_revision=1, conversation=[], steps=[], session_directory="Sessions/s",
                       working_directory="Sessions/s/workspace")
        messages, _ = ContextCompiler().compile(session, actor="Agent3")
        spec = {"run_id": "r", "working_directory": session["working_directory"]}
        self.assertIsNone(notice(messages, spec, session))
        system = messages[0]["content"][0]["text"]
        self.assertIn('cwd="../../.."', system)
        self.assertEqual(system.count("workspace:///Sessions/s/deliverables/report.pdf"), 1)
        spec["working_directory"] = "Projects/Optics"
        update = notice(messages, spec, session)
        self.assertIn('cwd="../.."', update["content"][0]["text"])
        self.assertIsNone(notice([*messages, update], spec, session))

    def test_next_main_gets_only_the_visible_publications_with_each_original_file_version(self):
        rows = [dict(id=mid, actor="Agent3", kind="response", recipient=recipient, content=[])
                for mid, recipient in (("first", None), ("second", "Agent2"), ("other", "Agent4"))]
        state = dict(id="s", mode="discovery", tools=[], model={}, goal="Compare", original_goal="Compare",
                     goal_revision=1, conversation=rows, steps=[])

        def links(selected):
            self.assertEqual([row["id"] for row in selected], ["first", "second"])
            return [dict(row, outputs=outputs.authored(
                {"id": row["id"], "kind": "core", "spec": {"working_directory": "Project/work"}},
                {"artifacts": [{"path": "model.md"}, {"path": "../新 图%20.csv"}]},
                checkpoint={"workspace_snapshot": {"snapshot_id": version, "relative_path": "Project/work"}}))
                for row, version in zip(selected, ("snapshot-a", "snapshot-b"))]

        messages, checkpoint = ContextCompiler().compile(state, actor="Agent2", message_output_source=links)
        note, = [m for m in messages if m["message_id"] == "context-delivered-files"]
        files = json.loads(note["content"][0]["text"].split("\n", 1)[1])
        self.assertEqual(files, [{"actor": "Agent3", "snapshot": ["Project/work/model.md"],
                                  "snapshot_id": version, "snapshot_paths": ["model.md"],
                                  "current": ["workspace:///Project/%E6%96%B0%20%E5%9B%BE%2520.csv"]} for version in ("snapshot-a", "snapshot-b")])
        self.assertEqual(checkpoint["conversation_message_ids"], ["first", "second"])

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

    def test_captured_material_keeps_its_literal_name_across_reuse_and_publication(self):
        with TemporaryDirectory() as root:
            cwd = "Sessions/A #1/workspace"
            folder = Path(root, cwd)
            folder.mkdir(parents=True)
            (folder / "d set.csv").write_bytes(b"another file")
            (folder / "d%20set.csv").write_bytes(b"original")
            spec = {"workspace_root": root, "working_directory": cwd}
            reference, original = capture_file("d%20set.csv", spec)
            self.assertEqual(source_path(reference["path"], root, cwd).read_bytes(), original)
            run = {"kind": "core", "id": "r", "spec": spec}
            result = outputs.authored(run, {"artifacts": [reference]}, checkpoint={
                "workspace_snapshot": {"snapshot_id": "snap", "relative_path": "Sessions/A #1"}})
            self.assertEqual(result["files"][0]["snapshot_path"], "workspace/d%20set.csv")

    def test_explicit_roots_and_run_relative_bindings_stay_distinct(self):
        run = {"kind": "core", "id": "r", "spec": {"working_directory": "Sessions/S/workspace"}}
        artifacts = [{"path": "Sessions/S/report.md", "relative_to": "workspace"},
                     {"file": {"uri": "report.md", "relative_to": "working_directory"}},
                     {"file": {"path": "workspace:///Sessions/S/other%23.md"}},
                     {"path": "../outside", "relative_to": "workspace"}]
        result = outputs.authored(run, {"artifacts": artifacts}, checkpoint={
            "workspace_snapshot": {"snapshot_id": "snap", "relative_path": "Sessions/S"}})
        self.assertEqual([entry["snapshot_path"] for entry in result["files"]],
                         ["report.md", "workspace/report.md", "other#.md"])
