import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase

from aros_research.core.context_policy import configure as configure_policy
from aros_research.core.service import ResearchService
from aros_research.core.store import encode
from aros_research.database import connect
from aros_research.spirit.memory import SpiritMemory


class GoalChangePlanning:
    def test_incremental_cut_matches_the_complete_request_at_a_goal_change(self):
        from unittest.mock import patch
        from aros_research.context.measurement import text_size

        def plan(counter):
            with patch("aros_research.spirit.memory.identity", side_effect=lambda prefix: prefix):
                owner = SpiritMemory(self.service, token_counter=counter)
                return owner._plan_request(self.sid, {"force": True}, None, None, None)

        for i in range(10):
            self.service.message(self.sid, f'Δ{i} "弯曲"\n{{}}')
        correction = self.service.message(self.sid, "Include the second interval.")
        before = plan(text_size)
        spec = before["spec"]
        exact = text_size(encode({"messages": spec["messages"], "tools": spec["tools"]}))
        self.service.revise_goal(self.sid, "Study both intervals.", reason="Second range",
                                 expected_revision=1, source_message_id=correction["id"])
        configure_policy(self.service, self.sid, context_policy={"target_input_tokens": exact})
        result = plan(text_size)
        self.assertEqual(result["spec"]["messages"], spec["messages"])
        selected = json.loads(result["job"]["request"])
        self.assertEqual(selected["input_size"], exact)
        self.assertEqual(len(selected["goals"]), 1)

        configure_policy(self.service, self.sid, context_policy={"target_input_tokens": exact + 4096})
        complete = plan(lambda text: text_size(text))
        updated = plan(text_size)
        self.assertEqual(updated["checkpoint_json"], complete["checkpoint_json"])
        self.assertEqual(updated["job"]["request"], complete["job"]["request"])
        self.assertEqual(len(json.loads(updated["job"]["request"])["goals"]), 2)


class MemoryPlanningTests(GoalChangePlanning, TestCase):
    def setUp(self):
        root = Path(self.enterContext(TemporaryDirectory()))
        db = connect(root / "study.sqlite")
        self.addCleanup(db.close)
        self.service = ResearchService(db, None)
        self.sid = self.service.create_session("Study one interval.", workspace_root=str(root),
            scope={"user_id": "owner", "workspace_id": "lab"}, model={"model": "fixture"},
            sync_instruction_files=False)["id"]
