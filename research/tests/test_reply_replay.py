"""Preserve human replies and Run receipts across contention and interrupted writes."""
import sqlite3
import tempfile
import unittest
from pathlib import Path

from aros_research.core.service import ResearchService
from aros_research.database import connect


class ReplyReplayTests(unittest.TestCase):
    def test_first_receipt_keeps_the_full_request_without_fetching_it_again(self):
        from aros_research.core.store import CommandConflict
        root = self.enterContext(tempfile.TemporaryDirectory())
        db = connect(Path(root) / "research.sqlite")
        self.addCleanup(db.close)
        store = ResearchService(db, None).store
        request = {"text": "原话 " * 4096 + "use Δ ≤ 0.1"}
        result = {"id": "message"}
        with store.transaction(command_id="send"):
            statements = []
            driver = db.connection.connection.driver_connection
            driver.set_trace_callback(statements.append)
            try:
                store.remember("send", "message", request, result)
            finally:
                driver.set_trace_callback(None)
            self.assertFalse(any(sql.startswith("SELECT") and "research_commands" in sql for sql in statements))
            self.assertEqual(store.replay("send", "message", request), result)
            store.remember("send", "message", request, result)
            with self.assertRaises(CommandConflict):
                store.remember("send", "message", {"text": request["text"] + "!"}, result)
            with self.assertRaisesRegex(ValueError, "different result"):
                store.remember("send", "message", request, {"id": "later"})

        with store.transaction(command_id="legacy"):
            db.execute("""INSERT INTO research_commands(id,operation,request,result)
                VALUES('legacy','start_cycle','{"delivery_task":"report"}','{"cycle_id":"first"}')""")
            store.remember("legacy", "start_loop", {"delivery": True}, {"loop_id": "first"})
            with self.assertRaises(CommandConflict):
                store.remember("legacy", "start_loop", {"delivery": False}, {"loop_id": "first"})

    def test_human_reply_branch_waiting_on_knowledge_gets_its_own_turn(self):
        import json
        from types import SimpleNamespace
        from aros_research.core.dispatch import admit_step, observe
        from aros_research.knowledge import KnowledgeService
        from aros_research.knowledge.demand import DemandDiscovery

        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        db = connect(root / "research.sqlite")
        self.addCleanup(db.close)
        runs, calls = {}, {}
        gateway = SimpleNamespace(get=runs.__getitem__, state=runs.__getitem__, pending_tools=calls.__getitem__)
        service = ResearchService(db, gateway)
        scope = {"user_id": "u", "workspace_id": "w"}
        sid = service.create_session("Measure the spectrum.", scope=scope, workspace_root=str(root),
            model={"model": "fixture"}, tools=[{"name": "knowledge", "input_schema": {"type": "object"}}],
            sync_instruction_files=False)["id"]
        service.start_loop(sid, include_snapshot=False)
        main = admit_step(service, sid, execution_allowed=True)
        knowledge = KnowledgeService(None, state_path=root / "knowledge.sqlite", search_providers=[])
        self.addCleanup(knowledge.close)

        def acquire(run, name):
            spec = json.loads(service.store.require("research_runs", run)["spec"])
            self.assertIn("knowledge", spec["external_tools"])
            calls[run] = [{"name": "knowledge", "tool_call_id": name,
                           "arguments": {"action": "acquire", "sources": [name]}}]
            runs[run] = {"spec": spec, "revision": 1, "turn_count": 1, "last_event_seq": 1,
                         "status": "waiting", "waiting_reason": "external_tools",
                         "messages": [*spec["messages"], {"role": "assistant", "message_id": name,
                                                         "tool_calls": calls[run]}]}
            observe(service, runs[run])
            operation = run + ":" + name
            knowledge.prepare_acquisition([str(root / name)], scope=scope, operation_id=operation,
                                          interpretation_required=False)
            return operation

        first = acquire(main, "spectrum.csv")
        msg = service.message(sid, "What reference did you use?", request_reply=True)
        reply = service.response_to_message(sid, msg["id"])
        self.assertEqual(reply["kind"], "branch")
        second = acquire(reply["id"], "reference.csv")
        discovery = DemandDiscovery(1)
        self.assertCountEqual([item for _ in range(2)
                               for item in discovery.pending(service, knowledge, gateway).acquisitions],
                              [(first, scope), (second, scope)])

    def test_delivered_command_can_be_replayed_while_another_writer_is_active(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        path = Path(root.name) / "research.sqlite"
        db = connect(path)
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        sid = service.create_session(goal="Keep the original reading.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root.name, model={"model": "fixture"}, sync_instruction_files=False)["id"]

        def submit(text):
            msg = service.message(sid, text, command_id="send")
            return service.response_to_message(sid, msg["id"], command_id="respond")

        receipt = submit("Explain the reading.")
        db.execute("PRAGMA busy_timeout=0")
        writer = sqlite3.connect(path)
        self.addCleanup(writer.close)
        writer.execute("BEGIN IMMEDIATE")
        self.assertEqual(submit("Explain the reading."), receipt)
        with self.assertRaisesRegex(ValueError, "different operation"):
            submit("Change the reading.")

    def test_restart_after_acceptance_recovers_the_reply_without_a_client_retry(self):
        from aros_research.spirit.replies import reconcile_replies, reply_record

        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        path = Path(root.name) / "research.sqlite"
        db = connect(path)
        try:
            service = ResearchService(db, None)
            sid = service.create_session(goal="Keep the original reading.", scope={"user_id": "u", "workspace_id": "w"},
                workspace_root=root.name, model={"model": "fixture"}, sync_instruction_files=False)["id"]
            msg = service.message(sid, "Explain the reading.", command_id="send", request_reply=True)
        finally:
            db.close()
        db = connect(path)
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        self.assertEqual(reply_record(service, msg["id"])["state"], "pending")
        reconcile_replies(service, sid)
        reply = reply_record(service, msg["id"])
        self.assertIsNotNone(reply["run_id"])
        replay = service.response_to_message(sid, msg["id"], command_id="reply:" + msg["id"])
        self.assertEqual(replay, reply["result"])

    def test_create_receipt_and_run_are_committed_together(self):
        from unittest.mock import Mock
        from aros_research.core.dispatch import admit_step, dispatch

        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        db = connect(Path(root.name) / "research.sqlite")
        self.addCleanup(db.close)
        gateway = Mock(spec=["create", "domain_state"])
        gateway.domain_state.side_effect = lambda scope, sid: {
            "scope": scope, "session_id": sid, "state": "running", "revision": 0, "interruption": None}
        service = ResearchService(db, gateway)
        sid = service.create_session(goal="Compare samples.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root.name, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        service.start_loop(sid, include_snapshot=False)
        run = admit_step(service, sid, execution_allowed=True)

        def state():
            return service.store.one("""SELECT r.status,o.state,o.command_id FROM research_runs r
                JOIN research_outbox o ON o.run_id=r.id WHERE r.id=:id AND o.operation='create'""", {"id": run})

        initial = state()
        self.assertEqual(initial["state"], "pending")

        def snapshot(spec, command_id, **kwargs):
            return {"spec": spec, "status": "running", "revision": 1,
                    "messages": spec["messages"], "turn_count": 0, "last_event_seq": 1}

        gateway.create.side_effect = snapshot
        db.execute("""CREATE TRIGGER fail_ack BEFORE UPDATE OF state ON research_outbox
            WHEN NEW.state='done' AND NEW.operation='create'
            BEGIN SELECT RAISE(ABORT,'interrupted receipt'); END""")
        self.assertEqual(dispatch(service, sid), {run})
        self.assertEqual(state(), initial)
        db.execute("DROP TRIGGER fail_ack")
        self.assertEqual(dispatch(service, sid), set())
        self.assertEqual(state(), {**initial, "status": "running", "state": "done"})
        self.assertEqual([call.args[1] for call in gateway.create.call_args_list], [initial["command_id"]] * 2)

    def test_waiting_reply_uses_the_owner_at_first_delivery_and_replays_the_same_input(self):
        from unittest.mock import Mock
        from aros_research.core.dispatch import admit_step, dispatch
        from aros_research.spirit.replies import reconcile_replies, reply_record

        for stage in ("ready", "in_flight", "applied", "unassigned"):
            branch_expected = stage in {"in_flight", "unassigned"}
            with self.subTest(stage=stage), tempfile.TemporaryDirectory() as root:
                path = Path(root) / "research.sqlite"
                db = connect(path)
                gateway = Mock(spec=["create", "domain_state", "get", "input"])
                gateway.domain_state.side_effect = lambda scope, sid: {
                    "scope": scope, "session_id": sid, "state": "running", "revision": 0, "interruption": None}
                service = ResearchService(db, gateway)
                sid = service.create_session(goal="Check the measurement.", scope={"user_id": "u", "workspace_id": "w"},
                    workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False)["id"]
                service.start_loop(sid, include_snapshot=False)
                run = admit_step(service, sid, execution_allowed=True)
                question = "Which readings are valid?"
                msg = service.message(sid, question, request_reply=True, command_id="ask")
                if stage == "unassigned":
                    from aros_research.core.continuation_context import messages as continuation_messages
                    from aros_research.core.service import decoded

                    db.close()
                    db = connect(path)
                    service = ResearchService(db, gateway)
                    session = service.context_state(sid)
                    prior = decoded(service.store.require("research_runs", run), "spec", "snapshot")
                    history = continuation_messages(service, session, session["steps"][0], prior, {})
                    retained, = [m for m in history if m["message_id"] == msg["id"] + ":" + run]
                    self.assertEqual(retained["content"][1]["text"], question)
                    self.assertNotIn("pending_reply_id", retained)
                else:
                    self.assertEqual(service.response_to_message(sid, msg["id"])["id"], run)
                gateway.create.side_effect = lambda spec, cmd: {
                    "spec": spec, "messages": spec["messages"], "revision": 1, "turn_count": 0,
                    "last_event_seq": 1, "status": "ready"}
                dispatch(service, sid, command_ids={"create:" + run})
                spec = gateway.create.call_args.args[0]
                command = "input:" + run + ":" + msg["id"]
                messages = list(spec["messages"])
                if stage == "applied":
                    messages.append({"message_id": msg["id"] + ":" + run, "role": "user",
                                     "content": [{"type": "text", "text": question}]})
                gateway.get.return_value = {"spec": spec, "messages": messages, "revision": 3,
                    "turn_count": int(stage != "ready"), "last_event_seq": 3,
                    "status": "ready" if stage == "ready" else "running"}
                gateway.input.side_effect = ConnectionError("lost receipt")
                self.assertEqual(dispatch(service, sid, command_ids={command}), {run})
                original = gateway.input.call_args.args
                self.assertEqual((original[0], original[2]), (run, command))
                self.assertNotIn("pending_reply_id", original[1])
                self.assertEqual(original[1]["message_id"], msg["id"] + ":" + run)
                self.assertEqual(original[1]["content"][1]["text"], question)
                self.assertEqual("A dialogue branch handles" in original[1]["content"][0]["text"], branch_expected)
                db.close()
                db = connect(path)
                try:
                    service = ResearchService(db, gateway)
                    gateway.input.side_effect = None
                    gateway.input.return_value = gateway.get.return_value
                    self.assertEqual(dispatch(service, sid, command_ids={command}), set())
                    self.assertEqual(gateway.input.call_args.args, original)
                    reconcile_replies(service, sid)
                    owner = reply_record(service, msg["id"])["run_id"]
                    self.assertEqual(owner == run, not branch_expected)
                    self.assertEqual(service.response_to_message(sid, msg["id"])["id"], owner)
                    self.assertEqual(len(service.store.all("SELECT id FROM research_branches")), int(branch_expected))
                finally:
                    db.close()
