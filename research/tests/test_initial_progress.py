"""Deferring work on a saved goal must not lose the first naming opportunity."""
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase

from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.progress import service as progress


class InitialProgressTests(TestCase):
    def test_background_work_waits_for_activity_and_retains_the_original_goal(self):
        root = self.enterContext(TemporaryDirectory())
        db = connect(Path(root) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)

        def create(goal):
            return service.create_session(goal, scope={"user_id": "u", "workspace_id": "team"},
                model={"model": "fixture"}, workspace_root=root, sync_instruction_files=False)["id"]

        draft, study, discussion, updated = map(create, ["Draft", "Calculate", "Compare", "Examine"])
        self.assertEqual(progress.pending(service), [])
        service.start_loop(study, include_snapshot=False)
        service.spirit(discussion, "Discuss the assumptions.")
        service.message(updated, "Keep the original observations.")
        candidates = {i for kind, i in progress.pending(service) if kind == "progress_admit"}
        self.assertEqual(candidates, {study, discussion, updated})
        for sid in candidates:
            job = service.store.require("research_progress_jobs", progress.admit(service, sid))
            self.assertTrue(json.loads(job["request"])["name_session"])
        self.assertIsNotNone(progress.admit(service, draft))

    def test_explicit_repeat_is_distinct_from_the_saved_goal(self):
        from aros_research.progress.context import prepare
        text = "Only use the calibrated channel."
        items = [
            {"kind": "human_message", "id": "start", "event_seq": 2, "text": text,
             "ref": {"message_id": "m1", "field": "original_goal"}},
            {"kind": "human_message", "id": "later", "event_seq": 5, "text": text,
             "ref": {"message_id": "m2"}},
        ]
        request, messages, _ = prepare({"id": "example", "original_goal": text},
                                       {"goal": text, "revision": 1}, None, items)
        update = json.loads(messages[3]["content"][0]["text"])
        start, later = update["fresh"]
        self.assertEqual(start["text_ref"], "original_goal")
        self.assertEqual(later["text"], text)
        self.assertEqual([s["text"] for s in request["fresh"]], [text, text])

    def test_old_overview_is_readable_when_a_new_correction_needs_the_space(self):
        from aros_research.progress import context
        from aros_research.progress.tools import research_read
        from aros_research.core.store import encode
        goal = "Characterize the reference."
        note = "Measure the output again. " * 200 + "Pressure is absolute."
        earlier = {"summary": "Earlier estimate at gauge pressure. " * 450, "phases": [], "sources": []}
        session = {"id": "example", "original_goal": goal}
        target = {"goal": goal, "revision": 1}
        items = [{"kind": "human_message", "text": note, "id": "condition", "event_seq": 5}]
        _, baseline, _ = context.prepare(session, target, None, items)
        request, messages, _ = context.prepare(session, target, earlier, items,
            trace_capacity=context.text_size(encode(baseline)) + 150)
        self.assertIn("Pressure is absolute.", messages[3]["content"][0]["text"])
        self.assertEqual(request["previous"], earlier)
        read = research_read(None, {"request": encode(request)})
        reply = read({"spec": {}}, {"name": "research_read", "tool_call_id": "read-1",
            "arguments": {"action": "previous", "query": "gauge pressure", "limit": 96}})
        page = json.loads(reply["content"][0]["text"])
        self.assertIn("gauge pressure", page["text"])
        self.assertEqual(page["text"], encode({"phases": [], "summary": earlier["summary"]})[
            page["offset"]:page["next_offset"]])
