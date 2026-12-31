"""A durable selection belongs to the same job across a process restart."""
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase

from aros_research.capture_format import SCHEMA, pack, restore
from aros_research.database import transaction
from aros_research.dreaming.materials import prepare, reading_view
from aros_research.dreaming.service import DreamingService, SourceCut
from aros_research.knowledge.structured import select
from aros_research.source_tools import READ_SOURCE_TOOL, add_sources, session_reader
from aros_research.tools import KNOWLEDGE_TOOL


class DreamingResumeTests(TestCase):
    def test_owner_is_not_part_of_the_expandable_file_reference(self):
        ref = dict(origin="library", object_id="record", version_id="v2")
        scope = dict(workspace_id="project", user_id="owner")
        original = dict(ref=dict(ref, scope=scope), text="Original measurements")
        self.assertEqual(reading_view(original), dict(scope=scope, ref=ref, text=original["text"]))
        self.assertEqual(original["ref"]["scope"], scope)

    def test_capture_expansion_uses_a_declared_pointer_reader(self):
        body = "原始测量" * 500
        checkpoint = {"input": body}
        native = {"id": "run", "spec": {"input": body}, "snapshot": {"tool_result": body}}
        source = dict(schema=SCHEMA, step={"checkpoint": checkpoint}, session_snapshot={"runs": [native]})
        capture = pack(source)
        ref = dict(origin="library", object_id="record", version_id="v2")
        context = {"source_materials": [dict(ref=ref, text=json.dumps(capture))]}
        current = [dict(name="read", input_schema={"properties": {"format": {}, "path": {}}})]
        add_sources(current)
        for tools, call in ((current, "read(ref="), ([READ_SOURCE_TOOL], "read_source(ref="),
                            ([KNOWLEDGE_TOOL], "knowledge(action=read"), ([KNOWLEDGE_TOOL, *current], "read(ref=")):
            selected = prepare(context, tools)
            self.assertIn(call, selected["source_reading"])
            material, = selected["source_materials"]
            self.assertEqual(material["ref"], ref)
            self.assertNotIn(body, material["text"])
            fields = json.loads(material["text"])["expand"]
            self.assertEqual([select(restore(capture), item["pointer"]) for item in fields], [checkpoint, native])

        for tools in ([], [session_reader()], [{"name": "read"}],
                      [{"name": "knowledge", "input_schema": {"properties": {"action": {"enum": ["query"]}}}}]):
            selected = prepare(context, tools)
            self.assertNotIn("source_reading", selected)
            self.assertEqual(json.loads(selected["source_materials"][0]["text"]), source)

    def test_refinement_without_a_reader_restores_the_original_project_version(self):
        root = self.enterContext(TemporaryDirectory())
        scope = dict(user_id="u", workspace_id="w")
        origin = dict(origin="library", object_id="source", version_id="first", scope=dict(scope, project_id="p"))
        text = "Retained measurements" * 100
        record = dict(schema=SCHEMA, step={"checkpoint": {"input": text}},
                      session_snapshot={"runs": [{"snapshot": {"tool_result": text}}]})
        runs, reads, objects = {}, [], {}

        def read(ref):
            if ref["object_id"] == "source":
                reads.append(ref)
                return dict(ref=origin, text=json.dumps(pack(record)))
            return objects[ref["object_id"]]

        def publish_text(object_id, text, **options):
            ref = dict(origin="library", object_id=object_id, version_id="saved")
            objects[object_id] = dict(ref=ref, text=text)
            return ref

        def create(spec, command, **options):
            runs[spec["run_id"]] = dict(spec=spec, status="completed", revision=1, last_event_seq=0,
                                        messages=spec["messages"])
            return runs[spec["run_id"]]

        gateway = SimpleNamespace(create=create, get=runs.__getitem__, budget_group=lambda _: dict(scope=scope))
        publisher = SimpleNamespace(read=read, publish_text=publish_text)
        service = DreamingService(Path(root) / "memory.sqlite", gateway, publisher)
        plan = dict(model={"model": "test"}, workspace_root=root, budget_group_id="group")
        first = service.submit("job", topic="mind", scope=scope, question="Compare", budget={}, tools=[READ_SOURCE_TOOL],
                               source_cuts=[SourceCut("cut", "s", 1, 2, [origin])], **plan)
        self.assertNotIn(text, first["run"]["messages"][1]["content"][0]["text"])
        service.set_draft("job", summary="Summary", working_memory="Notes", expected_revision=0, author="owner")
        service.publish("job")
        service.configure_auto(scope, enabled=True, expected_revision=0, tools=[], **plan)
        revised = service.refine("job", feedback="Reconsider", command_id="feedback")
        material, = json.loads(revised["run"]["messages"][1]["content"][0]["text"])["source_materials"]
        self.assertEqual(json.loads(material["text"]), record)
        self.assertNotIn("view", material)
        self.assertEqual(reads, [origin, origin])

    def test_restart_during_selection_reconnects_to_the_only_reserved_job(self):
        path = Path(self.enterContext(TemporaryDirectory())) / "memory.sqlite"
        DreamingService(path, None, None)
        selection = "dreaming-context:existing"
        with transaction(path, write=True, owner=("dreaming-job", "job")) as db:
            db.execute("""INSERT INTO dreaming_context_recovery(job_id,record) VALUES ('job',:data)""",
                dict(data=json.dumps(dict(run_id="run", status="organizing", continuation_id=None))))
            db.execute("""INSERT INTO continuation_jobs(job_id,run_id,request,status,record)
                VALUES (:key,'run',:request,'ready','{}')""",
                dict(key=selection, request=json.dumps(dict(source_message_ids=["raw"]))))
        owner = DreamingService(path, None, None).recovery
        self.assertEqual(owner._restore_selection(owner._row("job")), selection)
        saved = owner._row("job")["record"]
        self.assertEqual((saved["continuation_id"], saved["selected"]), (selection, ["raw"]))
        self.assertEqual(owner.continuation.pending_ids(), [selection])
