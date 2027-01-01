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
    def test_message_errors_are_opt_in_for_older_readers(self):
        from aros_research.api import ResearchApplication

        with TemporaryDirectory() as root:
            app = ResearchApplication(root, None, user_id="u")
            with app.service() as service:
                sid = service.create_session("Compare data", scope={"user_id": "u", "workspace_id": "w"},
                    workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False)["id"]
                declared = {"source_run_id": "run", "working_directory": "lab", "files": [],
                            "artifacts": [{"path": "a.csv"}]}
                errors = [{"artifact_index": 0, "code": "missing", "path": "lab/a.csv",
                           "snapshot_id": "saved", "snapshot_path": "a.csv"}]
                with service.store.transaction(sid):
                    mid = service.store.message(sid, "Agent1", [{"type": "text", "text": "Data"}])
                    outputs.associate(service, mid, {**declared, "file_errors": errors})
            url = f"/v1/research/sessions/{sid}/messages?message_ids={mid}"
            self.assertEqual(app.dispatch("GET", url)["items"][0]["outputs"], declared)
            self.assertEqual(app.dispatch("GET", url + "&file_errors=1")["items"][0]["outputs"],
                             {**declared, "file_errors": errors})

    def test_alias_replays_only_unchecked_members_with_the_original_command_and_root(self):
        run = {"kind": "core", "id": "a", "spec": {"working_directory": "project"}}
        request = {"relative_path": "project", "command_id": "step-files:a"}
        receipt = {"snapshot_id": "original", "relative_path": "lab/current"}
        records = [{"uri": "workspace:///lab/current/later.csv"}, {"path": "../outside"}]
        gateway = unittest.mock.Mock()
        gateway.snapshot_workspace.return_value = receipt
        missing = [{"path": "later.csv", "status": "missing"}]
        gateway.inspect_workspace_snapshot.return_value = (receipt, missing)
        checked = outputs.capture(gateway, run, {"artifacts": records}, request)
        gateway.snapshot_workspace.assert_called_once_with("project", "step-files:a")
        gateway.inspect_workspace_snapshot.assert_called_once_with("project", "step-files:a", ["later.csv"])
        self.assertEqual(checked, {**receipt, "file_errors": {"later.csv": "missing"}})

        gateway.reset_mock()
        mixed = [{"path": "data.csv"}, {"uri": "workspace:///lab/current/data.csv"}, *records]
        gateway.inspect_workspace_snapshot.side_effect = [
            (receipt, [{"path": "data.csv", "status": "not_file"}]), (receipt, missing)]
        checked = outputs.capture(gateway, run, {"artifacts": mixed}, request)
        gateway.snapshot_workspace.assert_not_called()
        self.assertEqual(gateway.inspect_workspace_snapshot.call_args_list, [
            unittest.mock.call("project", "step-files:a", ["data.csv"]),
            unittest.mock.call("project", "step-files:a", ["later.csv"])])
        self.assertEqual(checked["file_errors"], {"later.csv": "missing", "data.csv": "not_file"})

    def test_inspection_uses_only_the_selected_capture_and_preserves_artifact_indices(self):
        run = {"kind": "core", "id": "core", "spec": {"working_directory": "project/run"}}
        record = {"artifacts": [{"path": "../work.csv"}, {"path": "table.csv"},
                                {"path": "bad"}, {"uri": "workspace:///project/run/table.csv"}]}
        capture = {"relative_path": "project/run", "command_id": "step-files:core"}

        class Gateway:
            def inspect_workspace_snapshot(self, root, command, paths):
                self.received = root, command, paths
                return ({"snapshot_id": "saved", "relative_path": "alias"},
                        [{"path": p, "status": "unavailable" if p == "bad" else "file"} for p in paths])

        gateway = Gateway()
        saved = outputs.capture(gateway, run, record, capture)
        self.assertEqual(gateway.received, ("project/run", "step-files:core", ["table.csv", "bad", "table.csv"]))
        errors = saved.pop("file_errors")
        result = outputs.authored(run, record, checkpoint={"workspace_capture": capture,
                                  "workspace_snapshot": saved}, file_errors=errors)
        self.assertEqual([(f["artifact_index"], f["mode"]) for f in result["files"]],
                         [(0, "current"), (1, "snapshot"), (3, "snapshot")])
        self.assertEqual(result["file_errors"], [{"artifact_index": 2, "path": "project/run/bad",
                          "snapshot_id": "saved", "snapshot_path": "bad", "code": "unavailable"}])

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

    def test_published_text_follows_the_received_message_and_original_artifact_index(self):
        from aros_research.api import ResearchApplication
        from aros_research.core.dispatch import prepare_run
        from aros_research.source_tools import add_sources
        from aros_research.tools import ResearchTools

        with TemporaryDirectory() as root, ResearchApplication(root, None, user_id="u").service() as service:
            tools = [{"name": "read", "input_schema": {"properties": {"format": {}}}}]
            add_sources(tools, knowledge=False)
            session = service.create_session("Read the original", scope={"user_id": "u", "workspace_id": "w"},
                workspace_root=root, model={"model": "fixture"}, tools=tools, sync_instruction_files=False)
            sid = session["id"]

            def reader(actor):
                state = service.snapshot(sid)
                messages, _ = ContextCompiler().compile(state, actor=actor,
                    message_output_source=lambda items: outputs.messages(service, items))
                run = prepare_run(service, state, actor=actor, kind="dialogue", messages=messages)
                return json.loads(run["spec"])

            def publish(version):
                run = {"id": version, "kind": "core", "spec": {"working_directory": "lab"}}
                artifacts = [{"path": "../draft"}, {"path": "round.csv"}, {"path": "absent"}, {"path": "角度.csv"}]
                result = outputs.authored(run, {"artifacts": artifacts}, file_errors={"absent": "missing"},
                    checkpoint={"workspace_snapshot": {"snapshot_id": version, "relative_path": "lab"}})
                mid = service.store.message(sid, "Agent1", [], recipient="Agent2", source_run_id=version)
                outputs.associate(service, mid, result)
                return mid

            with service.store.transaction(sid):
                first = publish("before")
                original = reader("Agent2")
                later = publish("after")
                revised = reader("Agent2")
                other = reader("Agent3")
            gateway = service.gateway = unittest.mock.Mock()
            gateway.snapshot_text.return_value = {"text": "°", "offset": 7, "next_offset": 9, "truncated": False}
            handler = ResearchTools(root, gateway, service)

            def read(caller, ref):
                result = handler.read_source({"spec": caller}, {"name": "read", "tool_call_id": "read-file",
                    "arguments": {"ref": ref, "offset": 7, "limit": 6}})
                return json.loads(result["content"][0]["text"])

            directory, = [m for m in revised["messages"] if m["message_id"] == "context-delivered-files"]
            rows = json.loads(directory["content"][0]["text"].split("\n", 1)[1])
            refs = [entry["ref"] for entry in rows]
            for row in rows:
                self.assertEqual(row["published"], [[1, "lab/round.csv"], [3, "lab/角度.csv"]])
            self.assertEqual(refs, [{"kind": "published_file", "message_id": mid, "artifact_index": 1}
                                    for mid in (first, later)])
            for caller, ref in ((original, refs[1]), (other, refs[0]), (revised, {**refs[0], "artifact_index": 0}),
                                (revised, {**refs[0], "artifact_index": 2}),
                                ({**revised, "scope": {**revised["scope"], "user_id": "other"}}, refs[0])):
                with self.assertRaises(KeyError):
                    read(caller, ref)
            for invalid in ({**refs[0], "snapshot_id": "other"}, {**refs[0], "artifact_index": ""},
                            {"kind": "published_file", "message_id": first}):
                with self.assertRaises(ValueError):
                    read(revised, invalid)
            gateway.snapshot_text.assert_not_called()
            for ref, version in zip(refs, ("before", "after")):
                page = read(revised, ref)
                self.assertEqual((page["text"], page["next_offset"]), ("°", None))
                gateway.snapshot_text.assert_called_with(version, "round.csv", offset=7, limit=6)
            read(revised, {**refs[1], "artifact_index": 3})
            gateway.snapshot_text.assert_called_with("after", "角度.csv", offset=7, limit=6)

            # A previously admitted Run retained the former per-file layout.
            legacy, = [m for m in original["messages"] if m["message_id"] == "context-delivered-files"]
            legacy["content"][0]["text"] = "Published copies\n" + json.dumps([
                {"actor": "Agent1", "published": [{"ref": refs[0], "path": "lab/round.csv"}]}])
            read(original, refs[0])
            gateway.snapshot_text.assert_called_with("before", "round.csv", offset=7, limit=6)
            with self.assertRaises(KeyError):
                read(original, {**refs[0], "artifact_index": 3})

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
            portable = outputs.authored(run, record, checkpoint=saved)
        self.assertEqual([file["snapshot_path"] for file in portable["files"]],
                         ["workspace/data/a #1.csv", "deliverables/b.md"])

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
