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
