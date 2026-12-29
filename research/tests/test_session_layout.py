"""Session folders and trace destinations survive command replay."""
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock

from aros_research import trace_files
from aros_research.api import ResearchApplication
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.workspace_layout import initial_directories


class SessionLayoutTests(unittest.TestCase):
    def test_work_folders_only_in_a_standard_workspace(self):
        root = "Sessions/S0101A01"
        paths = initial_directories(root + "/workspace", root)
        self.assertEqual({str(Path(p).relative_to(root)) for p in paths}, {
            "workspace", "workspace/briefing", "workspace/resources", "workspace/notes",
            "workspace/scripts", "workspace/data", "workspace/figures", "workspace/plans",
            "workspace/drafts", "deliverables", "trace", "memory", "scaling",
        })
        self.assertEqual(initial_directories("custom", None), ["custom", "custom/resources"])

    def test_open_prepares_existing_session_without_replaying_creation(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        gateway = Mock(spec=["ensure_directory"])
        app = ResearchApplication(root, gateway)
        with app.service() as service:
            for sid, options in (("older", {}), ("custom", {"working_directory": "existing"})):
                service.create_session("Measure", scope={"user_id": "u", "workspace_id": "w"},
                    session_id=sid, model={"model": "test"}, workspace_root=root,
                    sync_instruction_files=False, **options)
        gateway.ensure_directory.side_effect = lambda path: (Path(root) / path).mkdir(parents=True, exist_ok=True)
        cwd = Path(root) / "Sessions/older/workspace"
        (cwd / "resources").mkdir(parents=True)
        (cwd / "data").write_text("measurements")
        with self.assertLogs("aros_research.api", level="WARNING"):
            app.dispatch("GET", "/v1/research/sessions/older/access")
        self.assertEqual((cwd / "data").read_text(), "measurements")
        self.assertTrue((cwd / "drafts").is_dir())
        (cwd / "data").rename(cwd / "original.csv")
        app.dispatch("GET", "/v1/research/sessions/older")
        self.assertEqual({p.name for p in cwd.iterdir() if p.is_dir()},
                         {"briefing", "resources", "notes", "scripts", "data", "figures", "plans", "drafts"})
        gateway.reset_mock()
        app.dispatch("GET", "/v1/research/sessions/older/access")
        gateway.ensure_directory.assert_not_called()
        app.dispatch("GET", "/v1/research/sessions/custom")
        self.assertEqual([p.name for p in (Path(root) / "existing").iterdir()], ["resources"])

    def test_step_independent_activity_keeps_its_original_export_path(self):
        with tempfile.TemporaryDirectory() as root:
            db = connect(Path(root) / "research.sqlite")
            try:
                service = ResearchService(db, None)
                session = service.create_session("Study", scope={"user_id": "u", "workspace_id": "w"},
                    workspace_root=root, model={"model": "test"}, sync_instruction_files=False)
                spec = {"run_id": "progress", "domain": {"session_id": session["id"]}}

                def admit(cursor):
                    key = trace_files.enqueue_native(service, {"spec": spec}, through_event=cursor,
                                                     actor="Memory/Progress")
                    row = service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id", {"id": key})
                    return json.loads(row["payload"])

                first = admit(2)
                directory = trace_files._native_directory(service, first, 1)
                self.assertEqual(directory, session["session_directory"] + "/trace/Activity/Memory-Progress-01")
                self.assertEqual(directory, trace_files._native_directory(service, admit(4), 1))
                without_ordinal = {k: v for k, v in first.items() if k != "run_ordinal"}
                self.assertEqual(
                    trace_files._native_directory(service, without_ordinal, 7),
                    session["session_directory"] + "/trace/Activity/Memory-Progress/Run-000007",
                )
                without_ordinal["initial"] = True
                self.assertEqual(
                    trace_files._native_directory(service, without_ordinal, 7),
                    session["session_directory"] + "/trace/Step_0/Memory-Progress/Run-000007",
                )
                inherited = {**without_ordinal, "source_session_id": "S0000SRC", "initial": False}
                self.assertEqual(
                    trace_files._native_directory(service, inherited, 7),
                    session["session_directory"] + "/trace/Inherited/S0000SRC/Activity/Memory-Progress/Run-000007",
                )
                first["initial"] = True
                self.assertIn("/Step_0/", trace_files._native_directory(service, first, 1))
                sid = session["id"]
                self.assertTrue(trace_files._stage_directory(service, sid, sid, 100).endswith("/Step_100"))
                # Existing sessions retain their layout, even with a pending first write.
                db.execute("""UPDATE research_events SET data=:data
                    WHERE session_id=:sid AND kind='session_created'""",
                    {"data": json.dumps({"session_id": sid}), "sid": sid})
                self.assertIn("/Step-000000/", trace_files._native_directory(service, first, 1))
                first["initial"] = False
                self.assertIn("/Session/", trace_files._native_directory(service, first, 1))
                self.assertTrue(trace_files._stage_directory(service, sid, sid, 100).endswith("/Step-000100"))

                # A previous exporter could write the first page before saving its projection.
                trace = session["session_directory"] + "/trace"
                pinned = {**first, "activity_directory": trace + "/Activity"}

                def resume(**overrides):
                    return trace_files._native_directory(service, {**pinned, **overrides}, 1)

                legacy = trace + "/Session/Memory-Progress-01"
                self.assertEqual(resume(), directory)
                self.assertEqual(resume(projection={"directory": legacy}), legacy)
                self.assertEqual(resume(activity_directory="Sessions/other/trace/Activity"), legacy)
                self.assertIn("/Step-000000/", resume(initial=True))
                self.assertIn("/Inherited/S0000SRC/Session/", resume(source_session_id="S0000SRC"))
            finally:
                db.close()
