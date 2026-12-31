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

    def test_pause_withholds_new_tools_and_keeps_a_finished_result_collectable(self):
        from aros_research.support_controls import sync_ttcs

        with self.service.store.transaction(self.sid):
            self.service.db.execute("UPDATE research_sessions SET paused=1 WHERE id=:id", {"id": self.sid})
        owner = Mock(spec=TTCSService)
        owner.identity.return_value = {"parent": {"session_id": self.sid}}
        owner.status.return_value = {"terminal": False, "runs": [{"status": "waiting", "waiting_reason": "external_tools"}]}
        self.assertIsNone(sync_ttcs(self.service, owner, "review"))
        owner.status.return_value = {"terminal": True, "runs": [{"status": "completed", "events_complete": True}]}
        self.assertEqual(sync_ttcs(self.service, owner, "review"), owner.status.return_value)
        owner.sync.assert_not_called()

    def test_idle_poll_yields_to_control_and_still_retires_cancelled_loops(self):
        from aros_research.core.loops import create
        from aros_research.loop_work import coordinate
        from aros_research.support_controls import sync_ttcs

        loop = self.service.start_loop(self.sid, include_snapshot=False)["current_loop"]
        work = support_results.register(self.service, "ttcs", "review", session_id=self.sid, loop_id=loop)
        owner = Mock(spec=TTCSService)
        owner.identity.return_value = {"parent": {"session_id": self.sid, "loop_id": loop}}
        owner.status.return_value = {"terminal": False}
        owner.poll_is_current.return_value = True
        with patch("aros_research.support_controls.coordinate", side_effect=AssertionError("idle child took lock")):
            self.assertIsNone(sync_ttcs(self.service, owner, "review"))
        with self.service.store.transaction(self.sid):
            self.service.store.enqueue(self.sid, None, "domain_interruption", {}, "interrupt")
        self.assertIsNone(sync_ttcs(self.service, owner, "review"))
        owner.sync.assert_not_called()
        with coordinate(self.service, self.sid), self.service.store.transaction(self.sid):
            self.service.db.execute("UPDATE research_outbox SET state='done' WHERE command_id='interrupt'")
            self.service.db.execute("UPDATE research_loops SET status='cancelled' WHERE id=:id", {"id": loop})
            session = self.service.store.require("research_sessions", self.sid)
            create(self.service, session, mode=session["mode"], max_steps=1, stage="research")
        owner.sync.return_value = {"terminal": True, "status": "cancelled"}
        self.assertEqual(sync_ttcs(self.service, owner, "review"), owner.sync.return_value)
        owner.poll_is_current.assert_called_once_with("review")
        owner.control.assert_called_once_with("review", "cancel", "support-owner-cancel:" + work["id"])

    def test_end_reuses_the_delivered_result_until_more_work_finishes(self):
        from aros_research.support_lifecycle import _ttcs
        from aros_research.ttcs import NotReady
        from aros_research.ttcs.results import collection_key

        work = support_results.register(self.service, "ttcs", "review", session_id=self.sid)
        outcome = {"branch_id": "check", "run_id": "first", "events_complete": True}
        task = {"task_id": "review", "parent": {"session_id": self.sid}, "status": "completed", "terminal": True,
                "branches": [outcome], "runs": [outcome], "integration": None}
        _, source = collection_key(task, "research-support", complete=True)
        delivered = support_results.publish(self.service, "ttcs", "review", {"content": []}, source_version=source)
        with patch.object(self.ttcs, "status", return_value=task), patch.object(
                self.ttcs, "collect", side_effect=NotReady) as collect:
            self.assertEqual(_ttcs(self.ttcs, self.service, work, [], True, None), ("completed", delivered["id"]))
            collect.assert_not_called()
            task["runs"].append({**outcome, "run_id": "second"})
            self.assertEqual(_ttcs(self.ttcs, self.service, work, [], True, None), ("awaiting_collection", None))
            collect.assert_called_once_with("review", "research-support")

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

    def running_knowledge(self):
        from aros_research import trace_files
        from aros_research.core.dispatch import admit_step

        service, sid = self.service, self.sid
        loop = service.start_loop(sid, include_snapshot=False)["current_loop"]
        main = admit_step(service, sid, execution_allowed=True)
        step = service.store.require("research_runs", main)["step_id"]
        task = main + ":find"
        run = "knowledge:" + task
        spec = {"run_id": run, "scope": self.scope, "model": {"model": "fixture"}, "messages": [],
                "domain": {"kind": "research_task", "id": run, "session_id": sid, "loop_id": loop, "step_id": step}}
        snapshot = {"spec": spec, "revision": 1, "status": "running", "messages": []}
        files, events, parent_events = {}, [], []

        def emit(kind, **data):
            events.append({"run_id": run, "seq": len(events) + 1, "kind": kind, "data": data})
            snapshot["last_event_seq"] = len(events)

        emit("created")
        emit("turn_started", turn_count=1, turn_id="read", attempt_id="reading")
        histories = {main: parent_events, run: events}
        self.app.gateway = service.gateway = SimpleNamespace(
            create=lambda *_: snapshot, get=lambda _: snapshot, state=lambda _: snapshot,
            usage=lambda _: {"known_input_tokens": 0, "known_output_tokens": 0, "known_total_tokens": 0},
            events=lambda key, after: histories[key][after:], write_text=files.__setitem__, read_text=files.__getitem__)
        universe = Mock(spec=["publish"])
        universe.publish.return_value = {"ref": {"origin": "local", "object_id": "answer", "version_id": "1"}}
        self.enterContext(patch("aros_research.support_api.SupportAPI.universe", return_value=universe))
        owner = KnowledgeService(universe, state_path=self.app.db_target("knowledge"), gateway=service.gateway,
                                 on_run_observed=service.observe_related_run)
        self.addCleanup(owner.close)
        owner.tasks().prepare(task, spec, operation_id=task)
        support_results.register(service, "knowledge", task, session_id=sid, loop_id=loop,
                                 origin_run_id=main, tool_call_id="find")
        started = owner.tasks().advance(task, scope=self.scope, session_id=sid, include_receipt=True)
        call = {"tool_call_id": "find", "name": "knowledge",
                "arguments": {"request": "Check calibration", "background": True}}
        result = tool_result(call, {key: started[key] for key in ("task_id", "run_id", "status", "result_ref")})
        record = {"run_id": main, "turn_id": "delegate", "call": call, "result": result, "status": "completed"}
        parent_events.extend([
            {"run_id": main, "seq": 1, "kind": "turn_started", "data": {"turn_id": "delegate", "turn_count": 1}},
            {"run_id": main, "seq": 2, "kind": "message_added",
             "data": {"message": {"role": "assistant", "content": [], "tool_calls": [call]}}},
            {"run_id": main, "seq": 3, "kind": "tool_completed", "data": {"result": result}},
        ])
        service.gateway.read_tool_call = lambda key, ident: {(main, "find"): record}[key, ident]
        trace_files.enqueue_native(service, run_id=main, through_event=len(parent_events))
        return SimpleNamespace(main=main, loop=loop, task=task, run=run, snapshot=snapshot, emit=emit, owner=owner,
                               universe=universe, files=files)

    def projected_knowledge(self, child, status):
        from urllib.parse import urlencode
        from aros_research import trace_files, trace_tools
        from aros_research.api import ResearchApplication

        child.universe.publish.assert_called_once()
        self.assertEqual(self.service.store.require("research_runs", child.run)["status"], status)
        before = trace_tools.read(self.service, self.sid, child.main, "find")
        self.assertNotIn("related_traces", before)
        for command in trace_files.pending(self.service):
            trace_files.advance(self.service, command)
        self.assertEqual(child.owner.trace().pending(), [])
        folder = f"Sessions/{self.sid}/trace/Step_1/Knowledge_1/"
        parent, = [path for path, text in child.files.items() if "1. knowledge · completed" in text]
        app = ResearchApplication(self.app.db_target("research").parent, self.app.gateway)
        target = f"/v1/research/sessions/{self.sid}/tool-history/turn?" + urlencode({"path": parent, "call": 1})
        record = app.dispatch("GET", target)
        self.assertEqual(record, {**before, "related_traces": [folder + "Turn_1.md"]})
        self.assertEqual(app.dispatch("GET", target + "&offset=0")["related_traces"], record["related_traces"])
        spec = json.loads(self.service.store.require("research_runs", child.main)["spec"])
        page = trace_tools.read_source(self.service, spec, {"ref": {"kind": "trace_tool", "path": parent, "call": 1}})
        self.assertEqual(page["related_traces"], ["../trace/Step_1/Knowledge_1/Turn_1.md"])
        return {path[len(folder):]: text for path, text in child.files.items() if path.startswith(folder)}

    def test_wait_collects_the_final_knowledge_turn_before_the_worker(self):
        from aros_research import support_lifecycle

        child = self.running_knowledge()
        message = {"role": "assistant", "message_id": "reading", "content": [{"type": "text", "text": "6.3 V"}]}
        child.emit("message_added", message=message)
        child.emit("completed")
        child.snapshot.update(status="completed", revision=2, messages=[message], result={"content": message["content"]})
        result = support_lifecycle.refresh(self.app, self.service, self.sid, child.loop, task_ids=[child.task])
        repeated = support_lifecycle.refresh(self.app, self.service, self.sid, child.loop, task_ids=[child.task])
        self.assertEqual(repeated, result)
        self.assertEqual(len(result["current_results"]), 1)
        files = self.projected_knowledge(child, "completed")
        self.assertIn("6.3 V", files["Turn_1.md"])
        self.assertEqual(files["Response.md"], "6.3 V")

    def test_session_cancel_collects_the_interrupted_knowledge_turn(self):
        from aros_research.support_controls import control

        child = self.running_knowledge()
        child.emit("model_delta", text_delta="Partial reading")
        child.emit("status_changed", status="cancelled")
        child.snapshot.update(status="cancelled", revision=2)
        control(self.app, self.service, self.sid, "cancel", "stop", loop_id=child.loop)
        files = self.projected_knowledge(child, "cancelled")
        self.assertIn("Partial reading", files["Turn_1.md"])
        self.assertIn("cancelled", files["Turn_1.md"])
        self.assertNotIn("Response.md", files)

    def test_wait_reconciles_a_saved_reply_once_after_reopening(self):
        from aros_research import support_lifecycle

        child = self.running_knowledge()
        child.emit("message_added", message={"role": "assistant", "message_id": "reading",
                                            "content": [{"type": "text", "text": "Calibration complete"}]})
        child.emit("completed")
        child.snapshot.update(status="completed", revision=2)
        # The previous collector saved and published the reply before Research
        # saw its final events. Reopening must not publish or run it again.
        child.owner.on_run_observed = None
        receipt = child.owner.tasks().current_receipt(child.task, scope=self.scope, session_id=self.sid)
        support_results.publish_knowledge(self.service, receipt)
        self.reopen()
        self.service.gateway = self.app.gateway

        def refresh(publish):
            return support_lifecycle.refresh(self.app, self.service, self.sid, child.loop,
                                             task_ids=[child.task], publish_results=publish)

        with patch.object(self.app.gateway, "get", side_effect=AssertionError("reloaded a saved Run")):
            previous = refresh(False)
            self.assertEqual(len(previous["current_results"]), 1)
            self.assertEqual(self.service.store.require("research_runs", child.run)["status"], "running")
            self.assertEqual(refresh(True), previous)
            files = self.projected_knowledge(child, "completed")
            self.assertIn("Calibration complete", files["Turn_1.md"])
            with patch.object(KnowledgeService, "collect", side_effect=AssertionError("decoded the outcome twice")):
                self.assertEqual(refresh(True), previous)
                self.assertEqual(refresh(False), previous)
        child.universe.publish.assert_called_once()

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
        self.assertTrue(owner.poll_is_current("samples"))
        self.assertFalse(TTCSService(owner.path, gateway).poll_is_current("samples"))
        self.assertEqual(owner.status("samples")["runs"][0]["waiting_reason"], "model_error")
        self.assertEqual(owner.sync("samples")["branches"][0]["error"], saved["error"])

        saved.update(revision=2, status="running", waiting_reason=None, error=None)
        gateway.state.return_value = {"run_id": ident, **saved}
        worker._advance_support("ttcs", "samples")
        self.assertEqual(owner.status("samples")["runs"][0]["status"], "running")
        gateway.get.reset_mock()
        worker._advance_support("ttcs", "samples")
        gateway.get.assert_not_called()

        self.assertTrue(owner.poll_is_current("samples"))
        for key, value in (("revision", 3), ("last_event_seq", 1), ("stream_after_seq", 1),
                           ("status", "cancelled"), ("waiting_reason", "external_tools"),
                           ("domain_status", "paused"), ("domain_status", "cancelled"),
                           ("interruption", {"code": "test"})):
            with self.subTest(field=key), patch.dict(gateway.state.return_value, {key: value}):
                self.assertFalse(owner.poll_is_current("samples"))
        call = {"name": "inspect", "tool_call_id": "sample", "arguments": {}}
        gateway.pending_tools.return_value = [call]
        self.assertFalse(owner.poll_is_current("samples"))
        saved.update(revision=3, status="waiting", waiting_reason="external_tools",
                     messages=[{"role": "assistant", "content": [], "tool_calls": [call]}])
        gateway.state.return_value = {"run_id": ident, **saved}
        handler = Mock(return_value={"tool_call_id": "sample", "content": []})
        with patch.object(app, "tool_handlers", return_value={"inspect": handler}):
            worker._advance_support("ttcs", "samples")
        handler.assert_called_once_with(saved, call)
        gateway.tool_result.assert_called_once()
