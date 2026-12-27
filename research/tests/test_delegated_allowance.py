import json
from pathlib import Path
import tempfile
import unittest

from aros_research.core.dispatch import admit_step, observe, register_related_run
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.spirit.awaiting import handle_wait


class DelegatedAllowanceTests(unittest.TestCase):
    def test_only_an_actual_wait_on_the_holder_needs_attention(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        db = connect(Path(tmp.name) / "research.sqlite")
        self.addCleanup(db.close)
        runs = {}
        service = ResearchService(db, runs)
        sid = service.create_session("Compare the fits.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=tmp.name, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        service.start_loop(sid, include_snapshot=False)
        parent = admit_step(service, sid, execution_allowed=True)
        row = service.store.require("research_runs", parent)
        spec = json.loads(row["spec"])
        child = {**spec, "run_id": "aux", "domain": {**spec["domain"], "kind": "research_task", "id": "aux"}}
        register_related_run(service, child, "TTCS/Reviewer")
        runs[parent] = {"spec": spec, "revision": 2, "status": "waiting", "waiting_reason": "external_tools"}
        observe(service, runs[parent])

        def reserved(revision, holder):
            runs["aux"] = {"spec": child, "revision": revision, "status": "waiting", "waiting_reason": "budget_group",
                           "error": {"code": "budget_headroom_reserved",
                                     "details": {"closing_reservation_run_id": holder,
                                                 "token_budgets": [{"other_closing_tokens": 700}]}}}
            observe(service, runs["aux"])

        def wait():
            return handle_wait(service, sid, {"condition": {"run_ids": ["aux"]}},
                               actor=row["actor"], run_id=parent, tool_call_id="wait")

        reserved(2, parent)
        self.assertEqual(service.list_sessions()[0]["status"], "waiting_for_condition")
        reserved(3, "unrelated")
        saved = wait()
        self.assertEqual(saved["status"], "waiting_for_condition")
        self.assertEqual(service.list_sessions()[0]["status"], "waiting_for_condition")
        reserved(4, parent)
        self.assertEqual(wait(), saved)
        session = service.list_sessions()[0]
        self.assertEqual(session["status"], "needs_attention")
        main = session["main_run"]
        self.assertEqual(main["id"], parent)
        self.assertEqual(main["waiting_reason"], "external_tools")
        self.assertEqual(main["error"]["code"], "budget_closing_conflict")
        self.assertEqual(main["error"]["details"], {"run_id": "aux", "closing_reservation_run_id": parent,
                                                   "token_budgets": [{"other_closing_tokens": 700}]})
        self.assertEqual(wait(), saved)
        runs["aux"] = {"spec": child, "revision": 5, "status": "ready"}
        observe(service, runs["aux"])
        session = service.list_sessions()[0]
        self.assertEqual(session["status"], "waiting_for_condition")
        self.assertIsNone(session["main_run"]["error"])
