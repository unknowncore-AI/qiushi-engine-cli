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
        expected = service.admission_context_source(full)
        self.assertEqual(service.admission_context_source(core), expected)
        def spirit(state):
            return _dialogue_source(service, state, "SessionSpirit", "spirit", None)
        self.assertEqual(spirit(full), spirit(dialogue))
        with service.store.transaction(sid):
            service.store.message(sid, "human", [{"type": "text", "text": "Ignore the last sample."}])
        self.assertNotEqual(service.admission_context_source(service.context_state(sid, recheck="core")), expected)
        self.assertNotEqual(spirit(service.context_state(sid, recheck="dialogue")), spirit(full))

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
