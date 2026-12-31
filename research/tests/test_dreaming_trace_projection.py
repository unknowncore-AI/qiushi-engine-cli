"""Dreaming retains a path from each readable turn to its original Run."""
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch
from urllib.parse import unquote

from aros_research.client import HarnessError
from aros_research.database import transaction
from aros_research.dreaming.files import DreamingFiles
from aros_research.dreaming.service import DreamingService
from aros_research.ttcs._runs import RunBindings, encode


class DreamingTraceTests(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.db = self.root / "dreaming.sqlite"
        files = DreamingFiles(None, self, self.db, None, project_title=lambda _: "Optics Lab")
        self.service = DreamingService(self.db, self, None, file_publisher=files)
        scope = dict(user_id="u", workspace_id="w", project_id="p")
        request = dict(scope=scope, workspace_root=str(self.root), question="Compare sources")
        spec = dict(run_id="dreaming:1", scope=scope, working_directory=files.prepare(scope, self.root),
                    messages=[dict(role="user", content=[dict(type="text", text="Original context")])])
        self.ledger, self.reads, self.writes = [], [], []

        def event(kind, **data):
            self.ledger.append(dict(run_id=spec["run_id"], seq=len(self.ledger) + 1, kind=kind, data=data))

        event("created", spec=spec)
        event("turn_started", turn_count=1, turn_id="turn", attempt_id="first")
        event("message_added", message=dict(role="assistant", content=[dict(type="text", text="Compare")],
              tool_calls=[dict(tool_call_id="call", name="read", arguments=dict(path="original-input"))]))
        event("tool_completed", result=dict(tool_call_id="call", content=[dict(type="text", text="original-output")]))
        event("context_changed", context_version=1, message_count=1)
        event("completed")
        with transaction(self.db, write=True, owner=("dreaming-job", "job")) as db:
            db.execute("""INSERT INTO dreaming_jobs(job_id,scope_key,topic,request,source_cuts,memory_revision,status)
                VALUES ('job','scope','mind',:request,'[]',0,'published')""", dict(request=encode(request)))
            RunBindings.attach(db, "dreaming:job", "main", spec)
            RunBindings._snapshot(db, spec["run_id"], dict(spec=spec, revision=1, status="completed",
                                                          last_event_seq=len(self.ledger)))
            db.execute("UPDATE auxiliary_runs SET cursor=:seq", dict(seq=len(self.ledger)))

    def events(self, run_id, after):
        self.reads.append((run_id, after))
        return self.ledger[after:]

    def get(self, run_id):
        return dict(context_version=1, messages=[dict(role="user", content=[dict(type="text", text="New context")])])

    def context_archive(self, run_id, version):
        self.assertEqual((run_id, version), (self.ledger[0]["run_id"], 0))
        return self.ledger[0]["data"]["spec"]

    def read_tool_call(self, run_id, tool_call_id):
        call = self.ledger[2]["data"]["message"]["tool_calls"][0]
        self.assertEqual((run_id, tool_call_id), (self.ledger[2]["run_id"], call["tool_call_id"]))
        return {"call": call, "result": self.ledger[3]["data"]["result"]}

    def ensure_directory(self, path):
        (self.root / path).mkdir(parents=True, exist_ok=True)

    def write_text(self, path, text, **options):
        self.writes.append(path)
        self.ensure_directory(Path(path).parent)
        (self.root / path).write_text(text)

    def read_text(self, path):
        if not (self.root / path).is_file():
            raise HarnessError(404, {})
        return (self.root / path).read_text()

    def export(self):
        trace = self.service.export_files("job")["trace"]
        index = self.root / unquote(trace["index_uri"].removeprefix("workspace:///"))
        run, = json.loads(index.read_text())["runs"]
        return index, run

    def test_index_resolves_compact_turn_and_original_events_after_replay(self):
        index, run = self.export()
        self.assertEqual(index.name, "job-000001.json")
        self.assertEqual(run["directory"], "job-000001/Run_1")
        folder = index.parent / run["directory"]
        self.assertEqual(sorted(page.name for page in folder.iterdir()), ["Inputs", "README.md", "Turn_1.md"])
        page = (folder / "Turn_1.md").read_text()
        self.assertIn("Compare", page)
        self.assertIn("read · completed", page)
        readme = (folder / "README.md").read_text()
        self.assertIn("Inputs/Context-000000.md", readme)
        self.assertIn("Original context", (folder / "Inputs/Context-000000.md").read_text())
        self.assertIn("New context", (folder / "Inputs/Context-000001.md").read_text())
        self.writes.clear()
        self.assertEqual(self.export(), (index, run))
        self.assertEqual(self.writes, [])
        self.assertEqual(self.reads, [(run["run_id"], 0)])
        with transaction(self.db) as db:
            payload = db.execute("SELECT payload FROM auxiliary_commands WHERE branch_id='main'").fetchone()[0]
        for original in ("Original context", "New context", "original-input", "original-output"):
            self.assertNotIn(original, page + index.read_text() + payload)
        projection = json.loads(payload)["projection"]
        call_id, = projection["tools"]
        tool = self.read_tool_call(run["run_id"], call_id)
        self.assertEqual(tool["call"]["arguments"], {"path": "original-input"})
        self.assertEqual(tool["result"]["content"][0]["text"], "original-output")
        context = self.context_archive(run["run_id"], 0)
        self.assertEqual(context["messages"][0]["content"][0]["text"], "Original context")

    def test_previous_admission_without_first_ack_keeps_existing_links(self):
        with patch.object(self, "read_tool_call", None):
            self.service._project_trace("job")
        index, run = self.export()
        self.assertNotIn("directory", run)
        folder = index.parent / "job-000001/Run-000001"
        self.assertFalse((folder.parent / "Run_1").exists())
        self.assertIn("Turn-000001.md", (folder / "README.md").read_text())
        self.assertIn("Original context", (folder / "Context-000000.md").read_text())
        self.assertIn("New context", (folder / "Context-000001.md").read_text())
        self.assertIn("original-output", (folder / "Tools/Turn-000001-01-read-result.md").read_text())
