"""The budget stop can reach Research before the latest per-Run usage."""
import json
from pathlib import Path
import tempfile
import unittest

from aros_research.core.dispatch import admit_step, observe
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.views import session_view


class BudgetSummaryTests(unittest.TestCase):
    def test_loop_and_compiler_use_the_same_known_amount_as_the_full_ledger(self):
        from aros_research.core.loops import _has_budget_sql

        root = self.enterContext(tempfile.TemporaryDirectory())
        db = connect(Path(root) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)

        def create():
            return service.create_session("Compare spectra", scope={"user_id": "u", "workspace_id": "w"},
                workspace_root=root, model={"model": "fixture"}, max_total_tokens=1000,
                sync_instruction_files=False)["id"]

        sid, other = create(), create()
        for owner, records in ((sid, [None, {"total_tokens": 315}, {"known_total_tokens": 684,
                "unknown_attempt_ids": ["pending"]}, {"known_total_tokens": None, "total_tokens": 12}]),
                (other, [{"total_tokens": 3200}])):
            with service.store.transaction(owner):
                for n, record in enumerate(records):
                    db.execute("""INSERT INTO research_runs
                        (id,session_id,actor,kind,spec,usage,created_at)
                        VALUES(:id,:sid,'Knowledge','auxiliary','{}',:usage,'then')""",
                        {"id": f"{owner}-{n}", "sid": owner, "usage": json.dumps(record) if record else None})

        for recorded, total in ((12, 1011), (0, 999), (1, 1000)):
            with service.store.transaction(sid):
                db.execute("UPDATE research_runs SET usage=:usage WHERE id=:id", {
                    "usage": json.dumps({"known_total_tokens": None, "total_tokens": recorded}), "id": f"{sid}-3"})
            usage = service._usage(sid)
            self.assertEqual(usage["known_total_tokens"], total)
            self.assertEqual(usage["unknown_attempt_ids"], ["pending"])
            self.assertEqual(service.context_state(sid)["budget"]["known_tokens_used"], total)
            for kind in ("branch", "dialogue", "core"):
                self.assertEqual(service.context_state(sid, recheck=kind)["usage"]["known_total_tokens"], total)
            handoff = f"SELECT id FROM research_sessions owner WHERE {_has_budget_sql(db.dialect)}"
            self.assertEqual([row[0] for row in db.execute(handoff)], [sid] if total < 1000 else [])

    def test_first_wait_uses_the_current_group_receipt_without_counting_reservations(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        db = connect(Path(root.name) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        sid = service.create_session("Compare the fits.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root.name, model={"model": "fixture"}, max_total_tokens=1000,
            sync_instruction_files=False)["id"]
        service.start_loop(sid, include_snapshot=False)
        run = admit_step(service, sid, execution_allowed=True)
        spec = json.loads(service.store.require("research_runs", run)["spec"])

        def record(tokens):
            with service.store.transaction(sid):
                db.execute("UPDATE research_runs SET usage=:usage WHERE id=:id",
                           {"id": run, "usage": json.dumps({"known_total_tokens": tokens})})

        def stop(revision, **change):
            group = {"scope": "budget_group", "budget_group_id": spec["budget_group_id"],
                     "max_total_tokens": 1000, "known_total_tokens": 820,
                     "retained_estimate_tokens": 30, "remaining_before_reservations": 150, **change}
            limits = [{"scope": "run", "known_total_tokens": 990}, group]
            observe(service, {"spec": spec, "revision": revision, "status": "waiting",
                "waiting_reason": "budget_group",
                "error": {"code": "budget_input_too_large", "details": {"token_budgets": limits}}})

        record(670)
        stop(2)
        for view in (service.snapshot(sid), session_view(service, sid), session_view(service, sid, view="workspace")):
            self.assertEqual(view["status"], "budget_exhausted")
            self.assertEqual(view["budget"]["known_tokens_used"], 820)
            self.assertEqual(view["usage"]["known_total_tokens"], 670)
        record(860)
        self.assertEqual(session_view(service, sid)["budget"]["known_tokens_used"], 860)
        stop(3, budget_group_id="other", known_total_tokens=950)
        self.assertEqual(session_view(service, sid)["budget"]["known_tokens_used"], 860)
        stop(4, max_total_tokens=1200, known_total_tokens=950)
        self.assertEqual(session_view(service, sid)["budget"]["known_tokens_used"], 860)
