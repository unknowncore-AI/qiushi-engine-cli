"""Session folders and trace destinations survive command replay."""
import json
from pathlib import Path
import tempfile
import unittest

from aros_research import trace_files
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.workspace_layout import initial_directories


class SessionLayoutTests(unittest.TestCase):
    def test_work_folders_only_in_a_standard_workspace(self):
        root = "Sessions/S1229A01"
        paths = initial_directories(root + "/workspace", root)
        self.assertEqual({str(Path(p).relative_to(root)) for p in paths}, {
            "workspace", "workspace/briefing", "workspace/resources", "workspace/notes",
            "workspace/scripts", "workspace/data", "workspace/figures", "workspace/plans",
            "workspace/drafts", "deliverables", "trace", "memory", "scaling",
        })
        self.assertEqual(initial_directories("custom", None), ["custom", "custom/resources"])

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
                # Older exports can be interrupted before the first file is acknowledged.
                first.pop("activity_directory")
                legacy = directory.replace("/Activity/", "/Session/")
                self.assertEqual(trace_files._native_directory(service, first, 1), legacy)
                first["initial"] = True
                self.assertIn("/Step-000000/", trace_files._native_directory(service, first, 1))
            finally:
                db.close()
