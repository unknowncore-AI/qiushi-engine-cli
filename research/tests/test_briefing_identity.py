import json
from pathlib import Path
import tempfile
import unittest

from aros_research.core.service import ResearchService
from aros_research.database import connect


class BriefingIdentityTests(unittest.TestCase):
    def setUp(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        db = connect(Path(root.name) / "research.sqlite")
        self.addCleanup(db.close)
        self.service = ResearchService(db, None)
        self.request = dict(goal="Compare the samples.", command_id="compare", workspace_root=root.name,
                            scope={"user_id": "u", "workspace_id": "w"}, model={"model": "fixture"},
                            briefing_files=["a.csv", "raw/b.csv"], sync_instruction_files=False)
        self.digests = {"a.csv": "a" * 64, "raw/b.csv": "b" * 64}

    def create(self, **changes):
        return self.service.create_session(**{**self.request, **changes})

    def test_fork_uses_registered_files_even_for_a_request_without_prose(self):
        from aros_research.history import _fork_briefing

        draft = self.create(goal="", command_id=None)
        self.assertEqual(_fork_briefing(self.service, draft["id"], draft),
                         ("", self.request["briefing_files"]))

    def test_fork_recognizes_old_generated_links_without_rewriting_typed_links(self):
        from aros_research.history import _fork_briefing

        text = "  Compare [a.csv](workspace:///study/briefing/a.csv).  "
        supplied = self.create(goal=text, working_directory="study")
        with self.service.store.transaction(supplied["id"]):
            self.service.db.execute("""UPDATE research_events SET data=:data
                WHERE session_id=:id AND kind='session_created'""",
                {"id": supplied["id"], "data": json.dumps({"session_id": supplied["id"]})})
        self.assertEqual(_fork_briefing(self.service, supplied["id"], supplied),
                         (text, self.request["briefing_files"]))
        altered = {**supplied, "original_goal": "Different text" + supplied["original_goal"]}
        self.assertEqual(_fork_briefing(self.service, supplied["id"], altered), (altered["original_goal"], None))
        typed = self.create(goal=supplied["original_goal"], working_directory="study",
                            command_id="typed", briefing_files=[])
        self.assertEqual(_fork_briefing(self.service, typed["id"], typed), (typed["original_goal"], None))

    def test_retry_requires_the_original_content_before_upload(self):
        created = self.create(briefing_sha256=self.digests)
        retry = self.create(briefing_sha256=dict(reversed(self.digests.items())))
        self.assertEqual(retry["id"], created["id"])
        for digest in self.digests.values():
            self.assertNotIn(digest, json.dumps(created))
        with self.assertRaisesRegex(ValueError, "Command identity"):
            self.create(briefing_sha256={**self.digests, "raw/b.csv": "c" * 64})
        with self.assertRaisesRegex(ValueError, "Command identity"):
            self.create()

    def test_legacy_retry_cannot_claim_new_digests(self):
        first = self.create()
        with self.assertRaisesRegex(ValueError, "Command identity"):
            self.create(briefing_sha256=self.digests)
        self.assertEqual(self.create()["id"], first["id"])

    def test_digests_must_cover_each_file_once(self):
        cases = [[], {"a.csv": "a" * 64}, {**self.digests, "extra": "a" * 64},
                 {"a.csv": "a" * 64, "b.csv": "b" * 64}]
        cases.extend({**self.digests, "a.csv": value} for value in (None, "a" * 63, "A" * 64, "g" * 64))
        for invalid in cases:
            with self.subTest(invalid=invalid), self.assertRaisesRegex(ValueError, "briefing_sha256"):
                self.create(briefing_sha256=invalid)
        with self.assertRaisesRegex(ValueError, "briefing_sha256"):
            self.create(briefing_files=["a.csv", "./a.csv"], briefing_sha256={"a.csv": "a" * 64})
        self.assertIsNone(self.service.store.one("SELECT id FROM research_sessions"))

    def test_goal_context_keeps_the_original_id_materials_and_independent_human_input(self):
        sid = self.create(goal="Sample-G01\nCompare “A” and B.", briefing_references=["records/R81"])["id"]
        state = self.service.context_state(sid)
        original, = state["conversation"]
        for actor in ("SessionSpirit", "Agent2"):
            messages, checkpoint = self.service.compiler.compile(state, actor=actor)
            content = {m["message_id"]: m["content"] for m in messages}
            self.assertEqual(json.loads(content["context-goal"][0]["text"])["goal"], state["goal"])
            self.assertIn(original["id"], checkpoint["conversation_message_ids"])
            self.assertIn("records/R81", str(content[original["id"]]))
            self.assertNotIn("Sample-G01", str(content[original["id"]]))
        self.assertEqual(original["content"][0]["text"], state["goal"])

        change = "Replace the answer with G02."
        self.service.revise_goal(sid, change, reason="Change", expected_revision=1)
        repeated = self.service.message(sid, change)
        state = self.service.context_state(sid)
        revision = state["conversation"][-2]
        for actor in ("SessionSpirit", "Agent2"):
            messages, _ = self.service.compiler.compile(state, actor=actor)
            content = {m["message_id"]: m["content"] for m in messages}
            self.assertEqual(json.loads(content["context-goal"][0]["text"])["goal"], change)
            self.assertNotIn(change, str(content[revision["id"]]))
            self.assertEqual(content[repeated["id"]][-1]["text"], change)
            self.assertIn("records/R81", str(content[original["id"]]))
            self.assertEqual(str(content).count("Sample-G01"), 1)
