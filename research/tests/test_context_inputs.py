"""Keep live replies visible until a model response actually follows them."""
from copy import deepcopy
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase

from aros_research.context_recovery import ContextRecovery
from aros_research.continuation import _compressible
from aros_research.core.dispatch import admit_step
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.spirit.boundary import _observed_human_seq


def message(key, role, text, **fields):
    return dict(message_id=key, role=role, content=[dict(type="text", text=text)], **fields)


class ContextInputsTests(TestCase):
    def test_adopted_context_keeps_additions_and_reuses_the_saved_messages(self):
        from unittest.mock import Mock
        from aros_research.continuation import ContinuationService
        from aros_research.ttcs._runs import encode

        path = Path(self.enterContext(TemporaryDirectory())) / "continuation.sqlite"
        gateway, publisher = Mock(), Mock()
        gateway.get.return_value = {
            "spec": {"run_id": "run", "scope": {"user_id": "owner"}, "model": {}, "messages": []},
            "messages": [message("first", "user", "Retain the full original question."),
                         message("past", "assistant", "Earlier observation"),
                         message("last", "assistant", "Latest measurement")],
            "turn_count": 2, "last_event_seq": 5, "revision": 5,
            "status": "waiting", "waiting_reason": "context_limit"}
        publisher.publish_text.return_value = {"object_id": "memory", "version_id": "first"}
        service = ContinuationService(path, gateway, publisher)
        service.submit("job", run_id="run", model={}, budget={}, memory_target_tokens=256,
                       source_message_ids=["past"])
        current = gateway.get.return_value
        correction = message("later", "user", "Exclude the second reading only below 15 K.")
        current["messages"].append(correction)
        current["revision"] += 1
        gateway.update_context.side_effect = ConnectionError("Receipt lost")
        with self.assertRaises(ConnectionError):
            service.apply("job")
        issued = gateway.update_context.call_args.kwargs
        service = ContinuationService(path, gateway, publisher)
        self.assertEqual(service._row("job")["record"]["command"], issued)
        gateway.update_context.side_effect = None
        gateway.update_context.return_value = {"spec": current["spec"], "context_source_ref": issued["source_ref"],
                                               "revision": 7, "context_version": 1, "turn_count": 2}
        applied = service.apply("job")
        self.assertEqual(applied["status"], "applied")
        self.assertEqual(gateway.update_context.call_args.kwargs, issued)
        record = service._row("job")["record"]
        command = record["command"]
        self.assertNotIn("messages", command)
        self.assertEqual(command["command_id"], issued["command_id"])
        self.assertIn(correction, command["additional_messages"])
        messages = {m["message_id"]: m for m in record["snapshot"]["messages"]}
        for item in command["additional_messages"]:
            self.assertNotIn(item["message_id"], messages)
            messages[item["message_id"]] = item
        selected = json.loads(record["publication"]["text"])["selected_messages"]
        self.assertEqual(encode([messages[m["message_id"]] for m in selected]), encode(issued["messages"]))
        self.assertEqual(service.apply("job"), applied)
        self.assertEqual(gateway.update_context.call_count, 2)
        publisher.publish_text.assert_called_once()

    def test_admission_recheck_preserves_goal_attribution_budget_and_concurrent_input(self):
        from aros_research.spirit.dialogue import _dialogue_source

        root = self.enterContext(TemporaryDirectory())
        db = connect(Path(root) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        sid = service.create_session("Resolve two lines", scope=dict(user_id="u", workspace_id="w"),
            workspace_root=root, model={"model": "fixture"}, max_total_tokens=12000,
            sync_instruction_files=False)["id"]
        service.start_loop(sid, include_snapshot=False)
        run = admit_step(service, sid, execution_allowed=True)
        with service.store.transaction(sid):
            source = service.store.message(sid, "human", [{"type": "text", "text": "Allow drift."}])
            db.execute("UPDATE research_runs SET usage=:usage WHERE id=:run",
                       {"usage": json.dumps({"total_tokens": 137}), "run": run})
        service.revise_goal(sid, "Fit both lines with drift", reason="Shared baseline",
            expected_revision=1, source_message_id=source, author="Agent1", include_snapshot=False)
        with service.store.transaction(sid):
            service.store.message(sid, "human", [{"type": "text", "text": "More data " * 3000}])
        full = service.context_state(sid)
        core = service.context_state(sid, recheck="core")
        dialogue = service.context_state(sid, recheck="dialogue")
        branch = service.context_state(sid, recheck="branch")
        self.assertEqual(core["goal_source"]["actor"], "Agent1")
        self.assertNotIn("steps", branch)
        for state in (core, dialogue, branch):
            self.assertEqual(state["goal_source"], full["goal_source"])
            self.assertEqual(state["usage"]["known_total_tokens"], 137)
        self.assertNotIn("artifacts", core["steps"][0])
        self.assertNotIn("More data", json.dumps(core["conversation"]))
        self.assertNotIn("More data", json.dumps(dialogue["conversation"]))
        self.assertIn("More data", json.dumps(full["conversation"]))
        expected = service.admission_context_source(full)
        self.assertEqual(service.admission_context_source(core), expected)
        def spirit(state):
            return _dialogue_source(service, state, "SessionSpirit", "spirit", None)
        self.assertEqual(spirit(full), spirit(dialogue))
        with service.store.transaction(sid):
            service.store.message(sid, "human", [{"type": "text", "text": "Ignore the last sample."}])
        self.assertNotEqual(service.admission_context_source(service.context_state(sid, recheck="core")), expected)
        self.assertNotEqual(spirit(service.context_state(sid, recheck="dialogue")), spirit(full))

    def test_dialogue_recheck_keeps_addressing_and_the_resolved_question(self):
        from aros_research.spirit.dialogue import _dialogue_source

        root = self.enterContext(TemporaryDirectory())
        db = connect(Path(root) / "dialogue.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        sid = service.create_session("Calibrate the grid", scope=dict(user_id="u", workspace_id="w"),
            workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        with service.store.transaction(sid):
            addressed = service.store.message(sid, "human", [{"type": "text", "text": "Check sidebands"}],
                                               recipient="Agent2")
            def edit(sources):
                return service.store.message(sid, "Agent1", [{"type": "text", "text": "Earlier calibration"}],
                    kind="goal_revision", source_message_id=addressed, sources=sources)

            stale = edit([])
            attached = edit([{"uri": "workspace:///Knowledge/reference.csv"}])
        question = service.request_decision(sid, "Which grid?", ["1°", "2°"], actor="Agent1")
        service.resolve_decision(question["id"], "2°")
        original = service.context_state(sid)
        checked = service.context_state(sid, recheck="dialogue")
        self.assertTrue(any(m.get("in_reply_to") for m in original["conversation"]))
        for actor in ("Agent1", "Agent2", "SessionSpirit"):
            kind = "spirit" if actor == "SessionSpirit" else "dialogue"
            source = _dialogue_source(service, original, actor, kind, None)
            self.assertEqual(_dialogue_source(service, checked, actor, kind, None), source)
            selected = {m["id"] for m in source["conversation"]}
            self.assertEqual(addressed in selected, actor == "Agent2")
            self.assertIn(attached, selected)
            self.assertNotIn(stale, selected)
        changed = deepcopy(checked)
        next(m for m in changed["conversation"] if m.get("in_reply_to"))["in_reply_to"]["question"] = "Which offset?"
        self.assertNotEqual(_dialogue_source(service, changed, "SessionSpirit", "spirit", None), source)

    def test_spirit_retries_with_the_input_saved_during_preparation(self):
        from unittest.mock import patch
        from aros_research.spirit.dialogue import DialoguePreparationChanged, spirit

        root = self.enterContext(TemporaryDirectory())
        path = Path(root) / "research.sqlite"
        db = connect(path)
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        sid = service.create_session("Locate the peak", scope=dict(user_id="u", workspace_id="w"),
            workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        second_db = connect(path)
        self.addCleanup(second_db.close)
        second = ResearchService(second_db, None)
        correction = "Use the recalibrated wavelength 632.81 nm"

        def saved_before_commit(*_):
            second.message(sid, correction, command_id="correct-peak")
            return False

        with patch("aros_research.job_results.dialogue_can_receive", side_effect=saved_before_commit):
            with self.assertRaises(DialoguePreparationChanged):
                spirit(service, sid, command_id="start-preparation")
        self.assertIsNone(service.store.one("SELECT id FROM research_runs WHERE session_id=:s", {"s": sid}))
        run = spirit(service, sid, command_id="start-preparation")
        self.assertEqual(spirit(second, sid, command_id="start-preparation")["id"], run["id"])
        spec = json.loads(service.store.require("research_runs", run["id"])["spec"])
        self.assertIn(correction, json.dumps(spec["messages"]))

    def test_automatic_cut_keeps_answered_questions_with_their_exact_choices_when_they_fit(self):
        from aros_research.continuation_sources import select_groups

        def pair(key, name, arguments, result):
            call = dict(tool_call_id=key, name=name, arguments=arguments)
            return [message(key, "assistant", "", tool_calls=[call]),
                    message(key + "-reply", "tool", json.dumps(result), tool_call_id=key)]

        def archive(*groups):
            live = pair("last", "read", {}, "Live reading")
            snapshot = dict(spec=dict(messages=[]), messages=[m for group in groups for m in group] + live)
            choices = _compressible(snapshot, None, set())
            return select_groups(snapshot, {}, choices, {}, None)

        answer = dict(status="resolved", decision_id="2", human_response="Delay",
                      answers=[dict(question_id="signal", selected_options=["envelope"])])
        choice = pair("choice", "active", dict(mode="decision", inquiry_id="2"), answer)
        earlier = pair("other", "active", dict(mode="decision"), dict(answer, decision_id="1",
                       answers=[dict(question_id="reference", selected_options=["phase"])]))
        reading = pair("data", "read", {}, "measurement " * 300)
        self.assertEqual(archive(earlier, choice, reading), [reading])
        self.assertEqual(archive(pair("start", "session", dict(action="start_loop"), answer), reading), [reading])

        # An unrelated tool can return the same text. A withdrawal has no answer.
        copied = pair("copy", "read", {}, answer)
        withdrawn = pair("cancelled", "active", dict(mode="decision"), dict(status="withdrawn", reason="Delay"))
        # Both calls belong to one assistant message. Match each reply by its call ID.
        withdrawn[0]["tool_calls"].extend(copied[0]["tool_calls"])
        mixed = [withdrawn[0], copied[1], withdrawn[1]]
        inquiry = pair("open", "active", dict(mode="inquiry"), dict(status="open", inquiry_id="3"))
        self.assertEqual(archive(mixed, inquiry, choice, reading), [mixed, inquiry, reading])
        large = pair("long", "active", dict(mode="decision"), dict(answer, human_response="x" * 10000))
        self.assertEqual(archive(large, reading), [large])

    def test_a_correction_after_a_tool_does_not_consume_the_result(self):
        pair = [message("request", "assistant", "", tool_calls=[dict(tool_call_id="read")]),
                message("output", "tool", "coefficient = 0.3", tool_call_id="read")]
        correction = message("condition", "user", "Include the uncertainty.")
        snapshot = dict(messages=[*pair, correction], spec=dict(messages=[]))
        self.assertEqual(_compressible(snapshot, None, set()), [])
        snapshot["spec"]["messages"] = deepcopy(pair)
        self.assertEqual(_compressible(snapshot, None, set()), [pair])
        pair[1]["content"][0]["text"] = "coefficient = 0.4"
        self.assertEqual(_compressible(snapshot, None, set()), [])
        snapshot["messages"].append(message("answer", "assistant", "The reading changed."))
        self.assertEqual(_compressible(snapshot, None, set()), [pair])

    def test_live_inputs_are_one_pending_batch_and_keep_their_delivered_content(self):
        root = self.enterContext(TemporaryDirectory())
        db = connect(Path(root) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        sid = service.create_session(goal="Compare the series", scope=dict(user_id="u", workspace_id="w"),
            workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        service.start_loop(sid, include_snapshot=False)
        rid = admit_step(service, sid, execution_allowed=True)
        run = service.store.require("research_runs", rid)
        spec = json.loads(run["spec"])
        with service.store.transaction(sid):
            for value in ("Use the second column.", "Retain missing entries."):
                mid = service.store.message(sid, "human", [dict(type="text", text=value)])
                service._deliver_message(mid)
        receipts = service.store.all("""SELECT payload FROM research_outbox
            WHERE run_id=:run AND operation='input' ORDER BY seq""", {"run": rid})
        first, second = [json.loads(row["payload"]) for row in receipts]
        native = [*spec["messages"], first, second]
        snapshot = dict(messages=native, spec=spec)
        owner = ContextRecovery(None, service)
        before = owner._derived(run, snapshot)
        self.assertNotIn(first["message_id"], before)
        self.assertNotIn(second["message_id"], before)
        native.append(message("seen", "assistant", "Understood."))
        after = owner._derived(run, snapshot)
        self.assertIn(first["message_id"], after)
        self.assertNotIn(second["message_id"], after)
        self.assertIsNotNone(_observed_human_seq(service, {**run, "snapshot": snapshot}, {}))
        first["content"][-1]["text"] = "Use the last column."
        self.assertIsNone(_observed_human_seq(service, {**run, "snapshot": snapshot}, {}))
