"""A wait yields new work once per reader without closing the child task."""
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase

from aros_research.continuation import _source
from aros_research.core.dispatch import prepare_run
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.support_results import wait_notice
from aros_research.ttcs._runs import digest
from aros_research.ttcs.results import result_view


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
        task["branches"][0]["run_id"] = "replacement"
        self.assertEqual(self.wait(task)["completed_branches"][0]["trace_ref"]["run_id"], "replacement")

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

    def test_branch_directory_preserves_reserved_characters(self):
        view = result_view("check", {"run_id": "first", "_working_directory": "data/#1%2F"})
        self.assertEqual(view["working_directory"], "workspace:///data/%231%252F")
