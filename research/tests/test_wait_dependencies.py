"""Session waits must allow progress across a shared research workspace."""
import json
from functools import partial
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase

from aros_research.core.dispatch import admit_step, prepare_run
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.support_lifecycle import refresh


class WaitDependencies(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        db = connect(self.root / "research.sqlite")
        self.addCleanup(db.close)
        self.runs = {}
        gateway = SimpleNamespace(get=self.runs.__getitem__, pending_tools=lambda run: [])
        app = SimpleNamespace(data_dir=self.root, storage=None, gateway=gateway)
        self.service = ResearchService(db, gateway, support_work=partial(refresh, app))

    def session(self, **scope):
        return self.service.create_session("Compare the estimates.", workspace_root=str(self.root),
            scope={"user_id": "u", "workspace_id": "w", **scope}, model={"model": "fixture"},
            sync_instruction_files=False)["id"]

    def observe(self, session):
        with self.service.store.transaction(session):
            run = prepare_run(self.service, self.service.context_state(session),
                              actor="Agent2", kind="dialogue", messages=[])
        return self.record(run["id"])

    def record(self, run_id):
        run = self.service.store.require("research_runs", run_id)
        spec = json.loads(run["spec"])
        self.runs[run_id] = {"status": "waiting", "waiting_reason": "external_tools", "spec": spec}
        return run

    def wait(self, run, call="watch", *, link_wait_input=False, **condition):
        reply = self.service.handle_session(run["session_id"], {"action": "wait_for", "condition": condition},
                         actor=run["actor"], run_id=run["id"], tool_call_id=call, link_wait_input=link_wait_input)
        if reply["status"] == "completed":
            return json.loads(reply["result"]["content"][0]["text"])
        return reply

    def test_unassigned_project_has_the_same_scope_on_the_host(self):
        owner = self.observe(self.session())
        peer = self.observe(self.session(project_id=None))
        target = self.runs[owner["id"]]
        self.assertNotIn("project_id", target["spec"]["scope"])
        self.assertEqual(self.wait(peer, run_ids=[owner["id"]])["status"], "waiting_for_condition")
        target["status"] = "completed"
        self.assertEqual(self.wait(peer, run_ids=[owner["id"]])["status"], "ready")
        for field in ("project_id", "workspace_id", "user_id"):
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, "scope"):
                self.runs[field] = {"status": "running", "spec": {"run_id": field,
                    "scope": {**target["spec"]["scope"], field: "other"}}}
                self.wait(peer, field, run_ids=[field])

    def test_indirect_wait_for_an_unfinished_step_returns_to_the_caller(self):
        session = self.session()
        self.service.start_loop(session, include_snapshot=False)
        core = self.record(admit_step(self.service, session, execution_allowed=True))
        observer = self.observe(session)
        other = self.observe(self.session())
        self.assertEqual(self.wait(observer, step_id=1)["status"], "waiting_for_condition")
        self.assertEqual(self.wait(other, run_ids=[observer["id"]])["status"], "waiting_for_condition")
        reply = self.wait(core, run_ids=[other["id"]])
        self.assertEqual(reply["status"], "dependency_blocked")
        self.assertEqual(reply["observed"]["blocked"][0]["error"]["code"], "circular_wait")
        self.assertEqual(self.wait(core, run_ids=[other["id"]]), reply)
        self.assertEqual(self.wait(observer, step_id=1)["status"], "waiting_for_condition")

    def test_parallel_reply_can_observe_its_main_but_a_pausing_branch_cannot(self):
        from aros_research.spirit.dialogue import branch

        session = self.session()
        self.service.start_loop(session, include_snapshot=False)
        core = self.record(admit_step(self.service, session, execution_allowed=True))
        message = self.service.message(session, "Report progress", recipient=core["actor"])
        reply = branch(self.service, session, core["id"], "Report progress", source_message_id=message["id"])
        self.assertEqual(self.wait(self.record(reply["run_id"]), step_id=1)["status"], "waiting_for_condition")
        paused = branch(self.service, session, core["id"], "Explain this result")
        with self.assertRaisesRegex(ValueError, "handoff"):
            self.wait(self.record(paused["run_id"]), step_id=1)

    def test_idle_means_no_loop_and_a_human_can_still_wake_a_timed_wait(self):
        session = self.session()
        peer = self.observe(session)
        self.assertEqual(self.wait(peer, "now", loop_status="idle")["status"], "ready")
        self.service.start_loop(session, include_snapshot=False)
        blocked = self.wait(peer, "idle", loop_status="idle")
        self.assertEqual(blocked["observed"]["blocked"][0]["error"]["code"], "unreachable_condition")
        self.assertEqual(self.wait(peer, not_before=4000000000)["status"], "waiting_for_condition")
        message = self.service.message(session, "Use the revised units.", recipient=peer["actor"])
        result = self.wait(peer, not_before=4000000000)
        self.assertEqual(result["status"], "human_input")
        self.assertEqual(result["human_message"]["id"], message["id"])

    def test_mixed_waits_release_the_current_turn_in_either_order(self):
        from aros_research.core.dispatch import observe
        from aros_research.support_results import wait_notice

        peer = self.observe(self.session())
        snapshot = self.runs[peer["id"]]
        condition = {"not_before": 4000000000}
        watch = {"name": "session", "tool_call_id": "watch",
                 "arguments": {"action": "wait_for", "condition": condition}}
        lookup = {"name": "knowledge", "tool_call_id": "lookup",
                  "arguments": {"request": "Identify independent measurements."}}
        request = {"message_id": "request", "role": "assistant", "tool_calls": [watch, lookup]}
        snapshot.update(messages=[request], revision=1)
        observe(self.service, snapshot)
        self.assertEqual(self.wait(peer, **condition)["status"], "waiting_for_condition")
        receipt = {"message_id": "response", "role": "tool", "tool_call_id": "lookup"}
        snapshot.update(messages=[request, receipt], revision=2)
        observe(self.service, snapshot)
        yielded = self.wait(peer, **condition)
        self.assertEqual(yielded["status"], "support_update")
        self.assertEqual(yielded["reason"], "another_wait_returned")
        self.assertLess(yielded["observed"]["time"], condition["not_before"])
        self.assertEqual(self.wait(peer, **condition), yielded)
        self.assertEqual(self.wait(peer, "later", **condition)["status"], "waiting_for_condition")

        for kind in ("ttcs", "knowledge"):
            other = dict(lookup, name=kind, arguments={"action": "wait", "task_id": "study"})
            snapshot["messages"] = [dict(request, tool_calls=[other, watch]),
                                    dict(receipt, tool_call_id="watch")]
            notice = wait_notice(self.service, snapshot["spec"], kind, "study", snapshot=snapshot)
            self.assertEqual(notice, {"task_id": "study", "terminal": False, "status": "support_update",
                                      "reason": "another_wait_returned"})

    def test_one_wait_preserves_all_of_its_conditions(self):
        peer = self.observe(self.session())
        first, second = (self.observe(self.session())["id"] for _ in range(2))
        self.runs[first]["status"] = "completed"
        self.assertEqual(self.wait(peer, run_ids=[first, second])["status"], "waiting_for_condition")
        self.runs[second]["status"] = "completed"
        self.assertEqual(self.wait(peer, run_ids=[first, second])["status"], "ready")

    def test_wait_distinguishes_a_goal_edit_from_a_message_with_the_same_text(self):
        from aros_research.human_identity import human_request

        session = self.session()
        peer = self.observe(session)
        until = 4_000_000_000
        self.assertEqual(self.wait(peer, not_before=until)["status"], "waiting_for_condition")
        text = "Use calibrated measurements only above 8 degrees."
        with human_request("participant"):
            question = self.service.message(session, text, recipient=peer["actor"])
        with human_request("editor"):
            self.service.revise_goal(session, text, reason="Narrow the range", expected_revision=1,
                                     source_message_id=question["id"], include_snapshot=False)
        result = self.wait(peer, not_before=until)
        message, revision = result["human_messages"]
        self.assertEqual((message["id"], message["kind"], message["human_user_id"], message["recipient"]),
                         (question["id"], "communication", "participant", peer["actor"]))
        self.assertEqual((revision["kind"], revision["human_user_id"], revision["source_message_id"]),
                         ("goal_revision", "editor", question["id"]))
        self.assertEqual(message["created_at"], question["created_at"])
        self.assertLess(message["seq"], revision["seq"])
        self.assertEqual(message["content"], revision["content"])
        self.assertEqual(revision["content"], [{"type": "text", "text": text}])
        self.assertEqual(result["human_message"], revision)
        self.service.revise_goal(session, "Use the wider interval.", reason="New data", expected_revision=2,
                                 include_snapshot=False)
        self.assertEqual(self.wait(peer, not_before=until), result)

    def test_wait_recognizes_original_and_reassigned_input_ids_without_rereading_seen_bodies(self):
        from unittest.mock import patch

        session = self.session()
        run = self.observe(session)
        text = "Reference\0Exclude the upper face."
        first, reassigned, unread = [self.service.message(session, text, recipient=run["actor"]) for _ in range(3)]
        self.service.message(session, text, recipient="Agent3")
        prefix = f"input:{run['id']}:"
        alias = "earlier-reply"
        with self.service.store.transaction(session):
            key = {"command": prefix + reassigned["id"]}
            query = "SELECT payload FROM research_outbox WHERE command_id=:command"
            payload = json.loads(self.service.store.one(query, key)["payload"])
            payload["message_id"] = alias
            self.service.db.execute("UPDATE research_outbox SET payload=:payload WHERE command_id=:command",
                                    {**key, "payload": json.dumps(payload)})
        messages = [{"role": "user", "message_id": mid} for mid in
                    (first["id"] + ":" + run["id"], alias, unread["id"] + ":another-run")]
        messages.append({"role": "assistant", "tool_calls": [{"tool_call_id": "watch"}]})
        snapshot = {**self.runs[run["id"]], "revision": run["revision"], "messages": messages}
        kwargs = dict(actor=run["actor"], run_id=run["id"], tool_call_id="watch", snapshot=snapshot)
        arguments = {"action": "wait_for", "condition": {"not_before": 4000000000}}
        reads = []
        select = self.service.store.all

        def record(sql, params=None):
            rows = select(sql, params)
            reads.extend(row["id"] for row in rows if "content" in row and "id" in row)
            return rows

        with patch.object(self.service.store, "all", record):
            reply = self.service.handle_session(session, arguments, **kwargs)
        body = json.loads(reply["result"]["content"][0]["text"])
        self.assertEqual([item["id"] for item in body["human_messages"]], [unread["id"]])
        self.assertEqual(body["human_message"]["content"], [{"type": "text", "text": text}])
        self.assertEqual(reads, [unread["id"]])
        self.assertEqual(self.service.handle_session(session, arguments, **kwargs), reply)

    def test_wait_links_only_the_latest_message_and_replays_the_original_shape(self):
        session = self.session()
        run = self.observe(session)
        condition = {"not_before": 4000000000}
        self.wait(run, **condition)
        same = "Use the lower limit."
        first = self.service.message(session, same)
        latest = self.service.message(session, same, recipient=run["actor"])
        receipt = self.wait(run, link_wait_input=True, **condition)
        older, link = receipt["human_messages"]
        self.assertEqual((older["id"], older["content"]), (first["id"], first["content"]))
        self.assertEqual(link, {"id": latest["id"], "content_reference": "human_message"})
        self.assertEqual(receipt["human_message"]["content"], latest["content"])
        self.assertEqual(receipt["human_message"]["recipient"], run["actor"])
        self.assertEqual(self.wait(run, **condition), receipt)

    def test_only_a_complete_wait_receipt_before_the_answer_covers_that_goal_edit(self):
        for linked in (False, True):
            with self.subTest(linked=linked):
                self._check_wait_observation(linked)

    def _check_wait_observation(self, linked):
        from aros_research.core.continuation_context import received_conversation_id
        from aros_research.spirit.communication import tool_result

        session = self.session()
        self.service.start_loop(session, include_snapshot=False)
        run = self.record(admit_step(self.service, session, execution_allowed=True))
        step = self.service.store.require("research_steps", run["step_id"])
        until = 4_000_000_000
        self.assertEqual(self.wait(run, not_before=until)["status"], "waiting_for_condition")
        text = "Exclude uncalibrated values below 3 degrees."
        self.service.revise_goal(session, text, reason="New limit", expected_revision=1, include_snapshot=False)
        receipt = self.wait(run, not_before=until, link_wait_input=linked)
        self.assertEqual(self.wait(run, not_before=until, link_wait_input=not linked), receipt)
        self.assertEqual(json.dumps(receipt).count(text), 1 if linked else 2)
        source = receipt["human_message"]["id"]
        request = {"message_id": "request", "role": "assistant", "tool_calls": [
            {"tool_call_id": "watch", "name": "session", "arguments": {"action": "wait_for"}}]}
        result = {"message_id": "observed", "role": "tool", **tool_result("watch", receipt)}
        answer = {"message_id": "answer", "role": "assistant", "content": [{"type": "text", "text": "Applied."}]}
        history = [request, result, answer]

        def covered(messages=history, owner=step):
            return received_conversation_id(self.service, owner, messages, source)

        self.assertIsNone(covered())
        self.service.db.execute("UPDATE research_runs SET status='completed' WHERE id=:run", {"run": run["id"]})
        self.assertEqual(covered(), "observed")
        self.assertIsNone(covered(history[:-1]))
        self.assertIsNone(covered([request, answer, result]))
        partial = {**result, "content": [{"type": "text", "text": result["content"][0]["text"][:-30]}]}
        self.assertIsNone(covered([request, partial, answer]))
        self.assertIsNone(covered([request, {**result, "is_error": True}, answer]))
        self.assertIsNone(covered([request, {**result, "tool_call_id": "another"}, answer]))
        self.assertIsNone(covered(owner={**step, "run_id": "another"}))
        self.assertIsNone(covered(owner={**step, "id": "another"}))
        self.assertIsNone(covered(owner={**step, "session_id": "another"}))
        self.service.revise_goal(session, text, reason="Confirm independently", expected_revision=2,
                                 include_snapshot=False)
        self.assertIsNone(covered())
