import json
from pathlib import Path
import tempfile
import unittest

from aros_research.core.dispatch import admit_step, observe, register_related_run
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.spirit.awaiting import handle_wait


class DelegatedAllowanceTests(unittest.TestCase):
    def session(self):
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

        def wait():
            return handle_wait(service, sid, {"condition": {"run_ids": ["aux"]}},
                               actor=row["actor"], run_id=parent, tool_call_id="wait")

        return service, runs, parent, child, wait

    def test_delivery_error_follows_the_selected_run_within_its_session(self):
        from aros_research.views import progress

        service, _, parent, child, _ = self.session()
        sid = child["domain"]["session_id"]
        other = service.create_session("Measure", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=service.store.require("research_sessions", sid)["workspace_root"],
            model={"model": "fixture"}, sync_instruction_files=False)["id"]

        def failed(owner, run, command):
            service.store.enqueue(owner, run, "input", {}, command)
            service.db.execute("UPDATE research_outbox SET error=:error WHERE command_id=:command",
                               {"error": command, "command": command})

        failed(other, parent, "other-session")
        failed(sid, child["run_id"], "delegated")
        self.assertIsNone(progress(service, sid)["main_run"]["delivery_error"])
        failed(sid, parent, "earlier")
        failed(sid, parent, "later")
        listed = {s["id"]: s["main_run"] for s in service.list_sessions()}
        self.assertIsNone(listed[other])
        self.assertEqual(listed[sid]["id"], parent)
        self.assertEqual(listed[sid]["delivery_error"], "earlier")
        service.db.execute("UPDATE research_outbox SET state='done' WHERE command_id='earlier'")
        self.assertEqual(progress(service, sid)["main_run"]["delivery_error"], "later")

    def test_loop_reserves_one_allowance_and_waits_for_concurrent_budget_edit(self):
        from contextlib import nullcontext
        from types import SimpleNamespace
        from unittest.mock import Mock
        from aros_research.core.allowance import sync
        from aros_research.core.budget import update_budget
        from aros_research.knowledge_access import interpretation_spec
        from aros_research.ttcs import NotReady

        root = self.enterContext(tempfile.TemporaryDirectory())
        path = Path(root) / "research.sqlite"
        db, other = connect(path), connect(path)
        self.addCleanup(db.close)
        self.addCleanup(other.close)
        gateway = Mock(spec=["update_budget_group"])
        service, editor = ResearchService(db, gateway), ResearchService(other, gateway)
        app = SimpleNamespace(service=lambda: nullcontext(service))
        scope = {"user_id": "u", "workspace_id": "w"}
        sid = service.create_session("Compare spectra", scope=scope, workspace_root=root, max_total_tokens=8000,
            model={"model": "fixture"}, sync_instruction_files=False)["id"]
        service.start_loop(sid, command_id="start", include_snapshot=False)
        editor.start_loop(sid, command_id="start", include_snapshot=False)
        reserved = editor.store.one("SELECT group_id FROM research_budget_groups WHERE session_id=:sid", {"sid": sid})
        self.assertIsNotNone(reserved)
        gateway.update_budget_group.assert_not_called()
        attempts = []

        def accept(group, owner, limit, command, *, expected_revision, session_id):
            attempts.append((group, limit, expected_revision))
            if len(attempts) == 1:
                update_budget(editor, sid, max_total_tokens=5000, include_snapshot=False)
            return {"revision": expected_revision + 1}

        gateway.update_budget_group.side_effect = accept
        with self.assertRaises(NotReady):
            interpretation_spec(app, scope, sid, "scan")
        self.assertIn(sid, service.pending_sessions())
        spec = interpretation_spec(app, scope, sid, "scan")
        group = spec["budget_group_id"]
        self.assertTrue(sync(service, sid))
        self.assertEqual(group, reserved["group_id"])
        self.assertEqual(attempts, [(group, 8000, 0), (group, 5000, 1)])

    def test_usage_is_serialized_before_taking_the_session_writer(self):
        from unittest.mock import Mock, patch
        from aros_research.core import allowance

        service, _, run, child, _ = self.session()
        gateway = service.gateway = Mock(spec=["usage"])
        attempts = ["unreported-" + str(i) for i in range(256)]
        gateway.usage.return_value = {"known_input_tokens": 33, "known_output_tokens": 7,
            "known_total_tokens": 40, "unknown_attempt_ids": attempts, "costs": {"unpriced_attempt_ids": attempts}}
        encode = allowance.encode

        def serialize(value):
            self.assertFalse(service.db.in_transaction)
            return encode(value)

        with patch.object(allowance, "encode", side_effect=serialize) as calls:
            allowance.refresh_usage(service, run)
            allowance.refresh_usage(service, run)
            calls.assert_called_once()
        saved = json.loads(service.store.require("research_runs", run)["usage"])
        self.assertEqual(saved["unknown_attempt_ids"], attempts)
        self.assertEqual(saved["costs"], gateway.usage.return_value["costs"])
        self.assertEqual(service._known_tokens(child["domain"]["session_id"]), 40)

    def test_final_accounting_and_events_confirm_only_matching_membership(self):
        from unittest.mock import Mock, patch
        from aros_research.core.allowance import sync
        from aros_research.core.dispatch import collect_usage

        service, runs, parent, child, _ = self.session()
        sid, group = child["domain"]["session_id"], child["budget_group_id"]
        observe(service, dict(runs[parent], status="completed", revision=3))
        gateway = service.gateway = Mock(spec=["update_budget_group", "usage", "events", "bind_budget_group"])
        gateway.update_budget_group.return_value = {"revision": 1}
        gateway.usage.return_value = {"known_input_tokens": 33, "known_output_tokens": 7, "known_total_tokens": 40}
        gateway.events.return_value = [{"run_id": parent, "kind": "usage_recorded", "seq": 1,
                                        "data": {"usage": {"total_tokens": 40}}}]
        with patch.object(service.db, "execute", wraps=service.db.execute) as statements:
            self.assertTrue(collect_usage(service, parent))
        self.assertEqual(sum(call.args[0] == "BEGIN IMMEDIATE" for call in statements.call_args_list), 1)
        record = service.store.one("SELECT seq,usage FROM research_usage_events WHERE run_id=:run", {"run": parent})
        self.assertEqual((record["seq"], json.loads(record["usage"])), (1, {"total_tokens": 40}))
        self.assertTrue(sync(service, sid))
        gateway.usage.assert_called_once_with(parent)
        gateway.bind_budget_group.assert_not_called()
        self.assertEqual(service._known_tokens(sid), 40)
        gateway.events.return_value = []
        native = dict(child, budget_group_id="other")
        observe(service, {"spec": native, "revision": 2, "status": "completed"})
        self.assertTrue(collect_usage(service, "aux"))
        members = service.store.all("SELECT run_id,group_id,migrated FROM research_budget_members")
        self.assertEqual(members, [{"run_id": parent, "group_id": group, "migrated": 1}])
        self.assertTrue(sync(service, sid))
        gateway.bind_budget_group.assert_called_once_with(group, ["aux"], group + ":members:aux")
        self.assertEqual(service._known_tokens(sid), 80)

    def test_history_failure_keeps_accounting_without_advancing_the_event_cursor(self):
        from unittest.mock import Mock
        from aros_research.core.dispatch import collect_usage

        service, _, parent, child, _ = self.session()
        gateway = service.gateway = Mock(spec=["usage", "events"])
        gateway.usage.return_value = {"known_input_tokens": 33, "known_output_tokens": 7, "known_total_tokens": 40}
        gateway.events.side_effect = TimeoutError("event page unavailable")
        with self.assertRaisesRegex(TimeoutError, "event page unavailable"):
            collect_usage(service, parent)
        self.assertEqual(service._known_tokens(child["domain"]["session_id"]), 40)
        self.assertIsNone(service.store.one("SELECT event_seq FROM research_run_cursors WHERE run_id=:run", {"run": parent}))
        self.assertIsNone(service.store.one("SELECT group_id FROM research_budget_members WHERE run_id=:run", {"run": parent}))

    def test_sync_recognizes_native_membership_but_still_binds_unconfirmed_runs(self):
        from unittest.mock import Mock
        from aros_research.core.allowance import sync

        service, _, parent, child, _ = self.session()
        session = child["domain"]["session_id"]
        group = child["budget_group_id"]
        gateway = service.gateway = Mock()
        gateway.update_budget_group.return_value = {"revision": 1}
        usage = {"known_input_tokens": 50, "known_output_tokens": 3, "known_total_tokens": 53}
        gateway.usage.side_effect = [TimeoutError("usage unavailable"), usage]
        with self.assertRaises(TimeoutError):
            sync(service, session)
        membership = "SELECT run_id,group_id,migrated FROM research_budget_members WHERE run_id=:run"
        self.assertIsNone(service.store.one(membership, {"run": parent}))
        self.assertTrue(sync(service, session))
        gateway.bind_budget_group.assert_not_called()
        self.assertEqual(service._usage(session)["known_total_tokens"], 53)
        self.assertEqual(service.store.one(membership, {"run": parent}),
                         {"run_id": parent, "group_id": group, "migrated": 1})

        # An intended group on the request alone does not prove Host acceptance.
        native = child.copy()
        del native["budget_group_id"]
        observe(service, {"spec": native, "revision": 3, "status": "waiting"})
        gateway.usage.side_effect = [usage]
        self.assertTrue(sync(service, session))
        self.assertTrue(sync(service, session))
        gateway.bind_budget_group.assert_called_once_with(group, ["aux"], group + ":members:aux")
        self.assertEqual(service._usage(session)["known_total_tokens"], 106)

    def test_only_an_actual_wait_on_the_holder_needs_attention(self):
        service, runs, parent, child, wait = self.session()

        def reserved(revision, holder):
            runs["aux"] = {"spec": child, "revision": revision, "status": "waiting", "waiting_reason": "budget_group",
                           "error": {"code": "budget_headroom_reserved",
                                     "details": {"closing_reservation_run_id": holder,
                                                 "token_budgets": [{"other_closing_tokens": 700}]}}}
            observe(service, runs["aux"])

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

    def test_wait_reports_the_delegated_shortfall_until_that_revision_moves_on(self):
        service, runs, parent, child, wait = self.session()
        error = {"code": "budget_input_too_large", "message": "Input exceeds available tokens."}
        for revision, reason in enumerate(("budget_group", "budget"), start=2):
            runs["aux"] = {"spec": child, "revision": revision, "status": "waiting",
                           "waiting_reason": reason, "error": error}
            observe(service, runs["aux"])
            self.assertEqual(service.list_sessions()[0]["status"], "waiting_for_condition")
            self.assertEqual(wait()["status"], "waiting_for_condition")
            session = service.list_sessions(status="budget_exhausted")
            self.assertEqual(len(session), 1)
            main = session[0]["main_run"]
            self.assertEqual(main["id"], parent)
            self.assertEqual(main["waiting_reason"], "external_tools")
            cause = {"run_id": "aux"}
            if reason == "budget":
                cause["budget_scope"] = "run"
            self.assertEqual(main["error"], {**error, "details": cause})
        observe(service, {"spec": child, "revision": 4, "status": "ready"})
        session = service.list_sessions()[0]
        self.assertEqual(session["status"], "waiting_for_condition")
        self.assertIsNone(session["main_run"]["error"])
