import json
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import Mock, patch

from aros_research import support_results
from aros_research.client import HarnessError
from aros_research.context_recovery import ContextRecovery
from aros_research.core.dispatch import register_related_run
from aros_research.core.service import ResearchService
from aros_research.database import connect, transaction
from aros_research.knowledge import KnowledgeService
from aros_research.knowledge.control_runs import resume_reading
from aros_research.knowledge.request_tool import contribution
from aros_research.tools import tool_result
from aros_research.ttcs import TTCSService
from aros_research.ttcs._runs import Conflict


class ResumptionTests(TestCase):
    def setUp(self):
        root = Path(self.enterContext(TemporaryDirectory()))
        self.app = SimpleNamespace(db_target=lambda kind: root / (kind + ".sqlite"))
        self.ttcs = TTCSService(self.app.db_target("ttcs"), None)
        self.scope = {"user_id": "u", "workspace_id": "lab"}
        self.reopen()
        self.sid = self.service.create_session("Check calibration", scope=self.scope, workspace_root=str(root),
            model={"model": "fixture"}, sync_instruction_files=False)["id"]

    def reopen(self):
        db = connect(self.app.db_target("research"))
        self.addCleanup(db.close)
        self.service = ResearchService(db, None)

    def branch(self, task, name):
        owner = "ttcs:" + task
        spec = {"run_id": task + "/" + name, "scope": self.scope, "model": {"model": "fixture"},
                "domain": {"kind": "research_task", "session_id": self.sid, "id": owner + ":" + name}}
        with transaction(self.ttcs.path, write=True, owner=("ttcs", task)) as db:
            self.ttcs.runs.attach(db, owner, name, spec)
        register_related_run(self.service, spec, "TTCS/Reviewer")
        support_results.register(self.service, "ttcs", task, session_id=self.sid)
        return spec

    def resume(self, spec, revision, turns):
        recovery = ContextRecovery(self.app, self.service)
        run = spec["run_id"]
        request = f"{run}/{revision}"
        with self.service.store.transaction(self.sid):
            self.service.db.execute("""INSERT INTO research_context_requests
                (id,session_id,run_id,submission,control_epoch,state,job,created_at,updated_at)
                VALUES(:request,:session,:run,'{}',0,'resume_pending',:job,'now','now')""",
                dict(request=request, session=self.sid, run=run,
                     job=json.dumps({"receipt": {"turn_count": turns, "context_version": revision}})))
        recovery._finish_resume(recovery._row(request), {"spec": spec, "revision": revision, "status": "ready"})

    def test_distinct_work_across_branches_notifies_once_without_completing(self):
        a = self.branch("review", "baseline")
        b = self.branch("review", "adjusted")
        separate = self.branch("review:other", "adjusted")
        self.resume(a, 1, 4)
        self.resume(a, 2, 4)
        self.resume(separate, 1, 4)
        self.resume(b, 1, 0)
        self.assertEqual(support_results.list_results(self.service, self.sid)["items"], [])
        self.reopen()
        self.resume(b, 2, 4)
        self.resume(a, 3, 8)
        notice = support_results.wait_notice(self.service, a, "ttcs", "review")
        self.assertIsNotNone(notice)
        self.assertEqual(notice["run_id"], b["run_id"])
        self.assertEqual(notice["branch_id"], "adjusted")
        self.assertFalse(notice["terminal"])
        self.assertIn("without an interim result", notice["notice"])
        support_results.report_ttcs(self.service, "review:other", "adjusted", separate["run_id"], "posted", "6.3 V")
        self.resume(separate, 2, 8)
        self.assertEqual(len(support_results.list_results(self.service, self.sid)["items"]), 2)
        self.assertEqual([w["state"] for w in support_results.outstanding(self.service, self.sid, None)],
                         ["working", "working"])

    def test_original_answer_link_is_limited_to_the_collected_body(self):
        spec = self.branch("checks", "independent")
        run = spec["run_id"]
        link = {"run_id": run, "revision": 7, "event_cursor": 11}
        item = {**link, "branch_id": "independent", "events_complete": True, "status": "completed"}
        text = "α \0 and literal \\u0000. Exclude the dry series."
        task = {"task_id": "checks", "terminal": True, "runs": [item], "integration": None,
                "branches": [{**item, "content": [{"type": "text", "text": text}]}]}
        with patch.object(self.ttcs, "sync", return_value=task):
            self.ttcs.collect("checks", "reader")
        with transaction(self.ttcs.path, write=True, owner=("ttcs", "checks")) as db:
            self.ttcs.runs._snapshot(db, run, {"spec": spec, "revision": 8, "status": "completed",
                "result": {"content": [{"type": "text", "text": "Later version"}]}})
        pointer = "/result/content/0/text"
        first = self.ttcs.read_run("checks", **link, pointer=pointer, limit=9)
        last = self.ttcs.read_run("checks", **link, pointer=pointer, offset=first["next_offset"])
        self.assertEqual(first["content"][0]["text"] + last["content"][0]["text"], text)
        self.assertEqual(first["ref"], {"kind": "ttcs_run", "task_id": "checks", **link})
        for other in ({"pointer": "/messages"}, {"event_cursor": 10}, {"revision": 8}):
            with self.assertRaises(Conflict):
                self.ttcs.read_run("checks", **{**link, "pointer": pointer, **other})

    def test_late_resume_requires_the_original_reading_to_have_finished(self):
        gateway = Mock(spec=["control", "state"])
        service = KnowledgeService(None, state_path=self.app.db_target("knowledge"), gateway=gateway)
        self.addCleanup(service.close)
        terminal = "conflict: terminal Run cannot be resumed or paused"
        gateway.control.side_effect = HarnessError(409, {"code": "conflict", "message": terminal})
        gateway.state.return_value = {"run_id": "first", "status": "completed"}
        resume_reading(service, "first", "continue", lambda: None)
        gateway.control.assert_called_once_with("first", "resume", "continue:first")
        gateway.state.assert_called_once_with("first")
        for run, status, message in (
            ("first", "failed", terminal), ("first", "cancelled", terminal),
            ("first", "paused", terminal), ("second", "completed", terminal),
            ("first", "completed", "conflict: command id already used"),
        ):
            with self.subTest(run=run, status=status, message=message):
                refusal = HarnessError(409, {"code": "conflict", "message": message})
                gateway.control.side_effect = refusal
                gateway.state.return_value = {"run_id": run, "status": status}
                with self.assertRaises(HarnessError) as error:
                    resume_reading(service, "first", "continue", lambda: None)
                self.assertIs(error.exception, refusal)

    def test_knowledge_wait_acknowledges_both_notices_with_reader_links(self):
        service = KnowledgeService(None, state_path=self.app.db_target("knowledge"))
        self.addCleanup(service.close)
        spec = {"run_id": "source", "scope": self.scope, "model": {"model": "fixture"}, "messages": [],
                "domain": {"kind": "research_task", "session_id": self.sid, "id": "source"}}
        service.tasks().prepare("calibration", spec, operation_id="prepare", own_workspace=False)
        register_related_run(self.service, spec, "Knowledge")
        support_results.register(self.service, "knowledge", "calibration", session_id=self.sid)
        facts = {"tool": "read", "unchanged_calls": 4}
        tool = {"role": "tool", "message_id": "fourth", "provider_extensions": {"_aros_runtime_usage": {"facts": facts}}}
        snapshot = {"spec": spec, "messages": [tool]}
        support_results.report_repetition(self.app, self.service, snapshot, "Knowledge")
        self.assertEqual(support_results.list_results(self.service, self.sid)["items"], [])
        support_results.report_repetition(self.app, self.service, {**snapshot, "status": "running"}, "Knowledge")
        self.resume(spec, 1, 3)
        self.resume(spec, 2, 6)
        main = {"run_id": "reader", "domain": {"session_id": self.sid}}
        for field in ("unchanged_calls", "notice"):
            item = support_results.wait_notice(self.service, main, "knowledge", "calibration")
            self.assertIn(field, item)
            reply = contribution(tool_result({"tool_call_id": field}, item), main)
            self.assertIn("read", json.loads(reply["content"][0]["text"]))
            seen = support_results.observe(self.service, {"spec": main, "messages": [
                {"role": "tool", "message_id": field, **reply},
                {"role": "assistant", "message_id": "ack", "content": []}]})
            self.assertEqual(len(seen), 1)
        self.resume(spec, 3, 9)
        self.assertIsNone(support_results.wait_notice(self.service, main, "knowledge", "calibration"))
        self.assertFalse(support_results.ready(self.service, self.sid, None))


class DelegatedPollingTests(TestCase):
    def test_unchanged_wait_keeps_saved_error_and_resumed_tool_delivery(self):
        from aros_research.api import ResearchApplication
        from aros_research.support_api import SupportAPI
        from aros_research.ttcs import BranchSpec
        from aros_research.worker import ResearchWorker

        root = Path(self.enterContext(TemporaryDirectory()))
        gateway = Mock(spec=["create", "state", "get", "pending_tools", "events", "tool_result"])
        app = ResearchApplication(root, gateway)
        worker = ResearchWorker(app)
        self.addCleanup(worker.close)
        saved = {"revision": 1, "status": "waiting", "waiting_reason": "model_error",
                 "error": {"message": "provider busy"}, "messages": [], "last_event_seq": 0}

        def create(spec, *args, **kwargs):
            saved["spec"] = spec
            return saved

        gateway.create.side_effect = create
        gateway.events.return_value = []
        gateway.pending_tools.return_value = []
        gateway.get.return_value = saved
        owner = SupportAPI(app).ttcs()
        tool = {"name": "inspect", "description": "Read the sample", "input_schema": {"type": "object"}}
        task = owner.submit("samples", goal="Inspect the samples", scope={"user_id": "u", "workspace_id": "lab"},
                            workspace_root=str(root), branches=[
                                BranchSpec("a", "Reviewer", {"model": "fixture"}, [tool], external_tools=["inspect"])])
        ident = task["runs"][0]["run_id"]
        gateway.state.return_value = {"run_id": ident, **saved}
        with patch.object(TTCSService, "get", side_effect=AssertionError("Polling opened full results")):
            worker._advance_support("ttcs", "samples")
            gateway.get.reset_mock()
            worker._advance_support("ttcs", "samples")
            gateway.get.assert_not_called()
        self.assertEqual(owner.status("samples")["runs"][0]["waiting_reason"], "model_error")
        self.assertEqual(owner.sync("samples")["branches"][0]["error"], saved["error"])

        saved.update(revision=2, status="running", waiting_reason=None, error=None)
        gateway.state.return_value = {"run_id": ident, **saved}
        worker._advance_support("ttcs", "samples")
        self.assertEqual(owner.status("samples")["runs"][0]["status"], "running")
        gateway.get.reset_mock()
        worker._advance_support("ttcs", "samples")
        gateway.get.assert_not_called()

        call = {"name": "inspect", "tool_call_id": "sample", "arguments": {}}
        saved.update(revision=3, status="waiting", waiting_reason="external_tools",
                     messages=[{"role": "assistant", "content": [], "tool_calls": [call]}])
        gateway.state.return_value = {"run_id": ident, **saved}
        gateway.pending_tools.return_value = [call]
        handler = Mock(return_value={"tool_call_id": "sample", "content": []})
        with patch.object(app, "tool_handlers", return_value={"inspect": handler}):
            worker._advance_support("ttcs", "samples")
        handler.assert_called_once_with(saved, call)
        gateway.tool_result.assert_called_once()
