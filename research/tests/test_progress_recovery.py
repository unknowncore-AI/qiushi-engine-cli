"""Progress and Copilot must agree on which observations to keep."""
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase

from aros_research import spectrum_sources
from aros_research.core.dispatch import admit_step, prepare_run
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.observers import copilot, runs
from aros_research.observers.lineage import lineage
from aros_research.progress import context, spectrum


class ProgressRecovery(TestCase):
    def setUp(self):
        root = Path(self.enterContext(TemporaryDirectory()))
        db = connect(root / "research.sqlite")
        self.addCleanup(db.close)
        self.service = ResearchService(db, None)
        self.sid = self.service.create_session("Check the residuals.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=str(root), model={"model": "fixture"}, sync_instruction_files=False)["id"]

    def test_superseded_review_cannot_hide_its_replacement(self):
        service, sid = self.service, self.sid
        service.start_loop(sid, include_snapshot=False)
        run = admit_step(service, sid, execution_allowed=True)
        step_id = service.store.require("research_runs", run)["step_id"]
        step = service.store.require("research_steps", step_id)
        with service.store.transaction(sid):
            def review(parent, status, created):
                row = prepare_run(service, service.context_state(sid), actor="SessionSpirit", kind="spirit",
                                  parent=parent, step=step, messages=[])
                service.db.execute("""UPDATE research_runs SET status=:status,created_at=:at,consumed=1
                    WHERE id=:run""", {"status": status, "at": created, "run": row["id"]})
                return row["id"]

            original = review(None, "failed", "2026-01-02T00:00:00Z")
            current = review(original, "completed", "2026-01-01T00:00:00Z")
        self.assertTrue(spectrum_sources.Ownership(service, sid).complete(step_id))
        self.assertEqual(lineage(service, sid)["steps"][0]["guidance"]["run_id"], current)

    def test_repair_only_pending_languages_and_keep_original_selection(self):
        service, sid = self.service, self.sid
        target = {"source_id": "observation", "ordinal": 0, "step_id": None, "languages": ["en", "de"]}
        request = {"step_explanations": [target]}
        with service.store.transaction(sid):
            run = runs.create(service, sid, role="progress", owner_id="overview", messages=[])
            params = {"session": sid, "run": run, "request": json.dumps(request)}
            service.db.execute("""INSERT INTO research_step_explanation_sources
                (version,session_id,source_run_id,committed_at,payload,created_at)
                VALUES('original',:session,:run,'t','{}','t')""", params)
            service.db.execute("""INSERT INTO research_progress_jobs
                (id,session_id,base_revision,run_id,from_event,through_event,request,state,created_at)
                VALUES('overview',:session,0,:run,0,1,:request,'published','t')""", params)
            service.db.execute("""INSERT INTO research_step_explanation_jobs
                (id,session_id,language,source_version,config_revision,progress_job_id,state,text,created_at)
                VALUES('a',:session,'en','original',1,'overview','available','Residual','t'),
                      ('b',:session,'de','original',1,'overview','failed','','t')""", params)
        missing = spectrum.missing_pages(service, sid, [None], manual=True)
        pages = spectrum.retry_targets(request, missing["overview"])
        self.assertEqual(pages, [{**target, "source_version": "original", "languages": ["de"]}])
        ref = {"kind": "run", "run_id": run}
        selected, = copilot._pointed(service, sid, [ref], ".")
        self.assertEqual(selected["record"]["step_explanations"],
                         [{"ordinal": 0, "language": "en", "text": "Residual"}])
        self.assertEqual(copilot._pointed(service, "other-session", [ref], "."), [{"ref": ref}])
        self.assertTrue(context.automatic({"explanations_only": True, "follow_session_control": True}))
        self.assertFalse(context.automatic({"explanations_only": True}))
