"""A wait yields new work once per reader without closing the child task."""
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import call, patch

from aros_research.continuation import _source
from aros_research.core.dispatch import dispatch, prepare_run
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.support_results import deliver, observe, register, report_ttcs, wait_notice
from aros_research.ttcs._runs import digest
from aros_research.ttcs.results import changes_since, result_view, same_task_view, task_view


class SupportUpdates(TestCase):
    def setUp(self):
        root = Path(self.enterContext(TemporaryDirectory()))
        db = connect(root / "research.sqlite")
        self.addCleanup(db.close)
        self.service = ResearchService(db, None)
        self.session = self.service.create_session("Reconcile independent observations.",
            workspace_root=str(root), scope={"user_id": "u", "workspace_id": "w"},
            model={"model": "fixture"}, sync_instruction_files=False)["id"]
        with self.service.store.transaction(self.session):
            run = prepare_run(self.service, self.service.context_state(self.session),
                              actor="Agent2", kind="dialogue", messages=[])
        self.spec = json.loads(run["spec"])
        self.messages = []

    def wait(self, task=None):
        return wait_notice(self.service, self.spec, "ttcs" if task else "knowledge", "check",
                           snapshot={"messages": self.messages}, scaling=task)

    def test_missing_support_identifiers_are_reported_by_field(self):
        from aros_research.external_tools import ExternalTools
        from aros_research.knowledge.structured import select

        calls = [{"name": "knowledge", "tool_call_id": "lookup",
                  "arguments": {"action": "status", "task_id": "absent"}},
                 {"name": "ttcs", "tool_call_id": "page",
                  "arguments": {"action": "read", "pointer": "/result/content"}}]
        snapshot = {"spec": {"run_id": "parent", "external_tools": ["knowledge", "ttcs"]},
                    "status": "waiting", "waiting_reason": "external_tools",
                    "messages": [{"role": "assistant", "tool_calls": calls}]}
        results = []
        gateway = SimpleNamespace(state=lambda _: snapshot, tool_result=lambda _, value, key: results.append(value))
        tasks = {}
        handlers = {"knowledge": lambda _, c: tasks[c["arguments"]["task_id"]],
                    "ttcs": lambda _, c: select({}, c["arguments"]["pointer"])}
        ExternalTools(gateway, handlers).advance(snapshot, admitted_calls=calls)
        self.assertEqual([r["tool_call_id"] for r in results], ["lookup", "page"])
        for reply, field in zip(results, ("task_id", "pointer")):
            detail = json.loads(reply["content"][0]["text"])
            self.assertEqual(detail["error"], "not_found")
            self.assertIn(field, detail["message"])

    def test_only_the_adopted_memories_supply_continuation_sources(self):
        from aros_research.context.compiler import text_message
        from aros_research.spirit.continuity import organized_inputs

        run = self.spec["run_id"]
        messages = []
        with self.service.store.transaction(self.session):
            for key, direction in (("first", "below"), ("second", "above"), ("last", "below")):
                original = text_message(key, "user", f"Only {direction} the threshold.")
                memory = {"covered_sources": [_source(run, [original])], "text": direction}
                self.service.db.execute("""INSERT INTO research_context_requests
                    (id,session_id,run_id,submission,control_epoch,state,job,created_at,updated_at)
                    VALUES(:id,:session,:run,'{}',0,'resumed',:job,'now','now')""",
                    dict(id=key, session=self.session, run=run, job=json.dumps({"status": "applied", "memory": memory})))
                messages.append(text_message("continuation-memory-" + digest([key, memory]), "user", direction))

        first, second, last = messages
        with patch("aros_research.spirit.continuity.digest", wraps=digest) as identify:
            self.assertEqual(organized_inputs(self.service, run, [last]), {"last"})
            self.assertEqual(identify.call_count, 1)
        self.assertEqual(organized_inputs(self.service, run, [first, second]), {"first", "second"})
        edited = {**last, "content": second["content"]}
        self.assertEqual(organized_inputs(self.service, run, [first, edited]), {"first"})

    def test_file_only_result_survives_wait_and_context_organization(self):
        task = {"task_id": "check", "terminal": False, "integration": {"status": "ready"},
                "branches": [{"branch_id": "A", "role": "Generator", "run_id": "first",
                    "status": "completed", "events_complete": True, "content": [],
                    "assets": [{"uri": "workspace:///spectrum.dat"}]}]}
        update = self.wait(task)
        self.assertFalse(update["terminal"])
        self.assertEqual(update["completed_branches"][0]["assets"][0]["uri"], "workspace:///spectrum.dat")
        self.messages = [{"role": "assistant", "message_id": "call", "tool_calls": [{"name": "ttcs",
            "tool_call_id": "w", "arguments": {"action": "wait", "task_id": "check"}}]},
            {"role": "tool", "message_id": "receipt", "tool_call_id": "w",
             "content": [{"type": "text", "text": json.dumps(update)}]}]
        self.assertIsNone(self.wait(task))
        run = self.spec["run_id"]
        memory = {"covered_sources": [_source(run, self.messages)], "text": "Retained the spectrum."}
        with self.service.store.transaction(self.session):
            self.service.db.execute("""INSERT INTO research_context_requests
                (id,session_id,run_id,submission,control_epoch,state,job,created_at,updated_at)
                VALUES('cut',:session,:run,'{}',0,'resumed',:job,'now','now')""",
                dict(session=self.session, run=run, job=json.dumps({"status": "applied", "memory": memory})))
        self.messages = [{"message_id": "continuation-memory-" + digest(["cut", memory]), "role": "user"}]
        self.assertIsNone(self.wait(task))
        self.messages[0]["content"] = [{"type": "text", "text": "An unrelated observation."}]
        self.assertEqual(self.wait(task)["completed_branches"], update["completed_branches"])
        self.messages[0]["content"][0]["text"] = memory["text"]
        self.assertIsNone(self.wait(task))
        task["branches"][0]["run_id"] = "replacement"
        self.assertEqual(self.wait(task)["completed_branches"][0]["trace_ref"]["run_id"], "replacement")

    def test_discussion_receives_late_report_only_for_current_ended_loop(self):
        db = self.service.db
        for ordinal, loop in enumerate(("past", "latest"), start=1):
            db.execute("""INSERT INTO research_loops
                (id,session_id,ordinal,goal_revision,mode,status,next_role,next_phase,stage,created_at)
                VALUES(:loop,:session,:n,1,'discovery','completed','Agent1','Explore','research','now')""",
                {"loop": loop, "session": self.session, "n": ordinal})
            register(self.service, "ttcs", loop, session_id=self.session, loop_id=loop)
        db.execute("UPDATE research_sessions SET current_loop='latest' WHERE id=:id", {"id": self.session})
        snapshot = {"spec": self.spec, "revision": 1, "status": "running", "messages": self.messages}

        def receive(run, message, command):
            self.messages.append(message)
            snapshot["revision"] += 1
            return snapshot

        self.service.gateway = SimpleNamespace(
            domain_state=lambda scope, sid: {"scope": scope, "session_id": sid, "state": "running",
                                             "revision": 0, "interruption": None},
            create=lambda spec, command: snapshot, get=lambda run: snapshot, input=receive)
        self.assertFalse(dispatch(self.service, self.session))
        for loop in ("past", "latest"):
            report_ttcs(self.service, loop, "review", "run-" + loop, "note", loop)
        deliver(self.service, self.session)
        deliver(self.service, self.session)
        message, = self.messages
        self.assertIn("latest", message["content"][0]["text"])

    def test_pending_input_returns_both_waits_until_adopted(self):
        task = {"task_id": "check", "terminal": False, "branches": []}
        message = {"message_id": "new", "role": "user"}
        with self.service.store.transaction(self.session):
            self.service.store.enqueue(self.session, self.spec["run_id"], "input", message, "input:new")
            self.service.db.execute("UPDATE research_outbox SET state='done' WHERE operation='input'")
        for child in (None, task):
            self.assertEqual(self.wait(child)["status"], "input_pending")
        self.messages.append(message)
        for child in (None, task):
            self.assertIsNone(self.wait(child))

    def test_only_a_synchronous_result_from_the_open_group_yields_other_waits(self):
        wait = {"name": "knowledge", "tool_call_id": "open", "arguments": {"action": "wait", "task_id": "check"}}
        other = {"name": "ttcs", "tool_call_id": "other", "arguments": {"action": "wait", "task_id": "task"}}
        call = {"role": "assistant", "tool_calls": [wait, other]}
        receipt = {"role": "tool", "tool_call_id": "other", "content": []}
        self.messages = [call]
        self.assertIsNone(self.wait())
        self.messages.append(receipt)
        self.assertEqual(self.wait(), {"task_id": "check", "terminal": False, "status": "support_update",
                                       "reason": "another_wait_returned"})
        other["arguments"]["action"] = "status"
        self.assertIsNone(self.wait())
        other.update(name="knowledge", arguments={"request": "Compare two sources.", "background": True})
        self.assertIsNone(self.wait())
        other["arguments"]["background"] = False
        self.assertFalse(self.wait()["terminal"])
        self.messages.extend([{"role": "tool", "tool_call_id": "open", "content": []},
                              {"role": "assistant", "tool_calls": [{**wait, "tool_call_id": "next"}]}])
        self.assertIsNone(self.wait())

    def test_branch_receipt_ignores_shell_data_and_unrelated_branch_directories(self):
        register(self.service, "ttcs", "check", session_id=self.session, origin_run_id=self.spec["run_id"])
        report = report_ttcs(self.service, "check", "review", "alternate", "note", "A distinct outcome.")
        output = json.dumps({"measurements": [0.1, 0.4, 0.6]})
        other = {"task_id": "unrelated", "branches": [{"branch_id": "v", "run_id": "v1"}]}
        self.messages.extend([
            {"role": "assistant", "message_id": "calls", "tool_calls": [
                {"tool_call_id": "a", "name": "shell"}, {"tool_call_id": "b", "name": "ttcs"},
                {"tool_call_id": "c", "name": "ttcs"}]},
            {"role": "tool", "message_id": "data", "tool_call_id": "a",
             "content": [{"type": "text", "text": output}]},
            {"role": "tool", "message_id": "other", "tool_call_id": "b",
             "content": [{"type": "text", "text": json.dumps({"result": other})}]},
            {"role": "tool", "message_id": "report", "tool_call_id": "c",
             "content": [{"type": "text", "text": json.dumps({"result": json.loads(report["result"])})}]}])
        snapshot = {"spec": self.spec, "messages": self.messages}
        received = set()
        with (patch("aros_research.support_results.json.loads", wraps=json.loads) as decode,
              patch("aros_research.support_results._ttcs_directories") as directories):
            self.assertFalse(observe(self.service, snapshot, received=received))
        self.assertNotIn(call(output), decode.call_args_list)
        directories.assert_not_called()
        self.assertEqual(received, {report["id"]})
        self.messages.append({"role": "assistant", "message_id": "decision"})
        self.assertEqual(observe(self.service, snapshot), received)
        self.assertFalse(observe(self.service, snapshot))

    def test_archived_integration_keeps_its_run_without_repeating_its_text(self):
        ref = {"kind": "ttcs_run", "task_id": "t", "run_id": "joined", "revision": 4, "event_cursor": 5}
        report = {"branch_id": "merge", "trace_ref": ref,
                  "content": [{"type": "text", "text": "Valid below threshold"}]}
        run = {"branch_id": "merge", "stage": "integration", "trace_ref": ref}
        previous = {"integration": report, "branches": [], "runs": [run]}
        archived = {**report, "stage": "answer", "trace_ref": {"kind": "run", "run_id": "joined"}}
        current = {"integration": None, "branches": [archived], "runs": [{**run, "stage": "answer"}]}
        delta = changes_since(current, previous)
        self.assertEqual((delta["branches"], delta["runs"]), ([], []))
        current["runs"][0]["trace_ref"] = {**ref, "revision": 5, "event_cursor": 6}
        self.assertEqual(changes_since(current, previous)["runs"], current["runs"])
        for update in ({"partial": True}, {"assets": [{"uri": "workspace:///raw"}]},
                       {"content": [{"type": "text", "text": "Valid above threshold"}]},
                       {"trace_ref": {"kind": "run", "run_id": "other"}}):
            changed = {**archived, **update}
            self.assertEqual(changes_since({**current, "branches": [changed]}, previous)["branches"], [changed])

    def test_partitions_of_the_same_role_have_distinct_assignments(self):
        runs = [{"branch_id": f"part-{i}", "run_id": f"run-{i}", "role": "Verifier",
                 "logical_branch_id": condition} for i, condition in enumerate(("heated", "cooled"))]
        task = {"task_id": "check", "branches": [], "integration": None, "runs": runs}
        view = task_view(task)
        self.assertEqual({r["trace_ref"]["run_id"]: r["logical_branch_id"] for r in view["runs"]},
                         {"run-0": "heated", "run-1": "cooled"})
        legacy = task_view(task)
        for part in legacy["runs"]:
            part.pop("logical_branch_id")
        self.assertTrue(same_task_view(view, legacy))
        self.assertEqual(changes_since(view, legacy)["runs"], [])
        swapped = task_view(task)
        swapped["runs"][0]["logical_branch_id"] = "cooled"
        self.assertFalse(same_task_view(view, swapped))
        self.assertEqual(changes_since(swapped, view)["runs"], swapped["runs"][:1])

    def test_branch_directory_preserves_reserved_characters(self):
        view = result_view("check", {"run_id": "first", "_working_directory": "data/#1%2F"})
        self.assertEqual(view["working_directory"], "workspace:///data/%231%252F")
