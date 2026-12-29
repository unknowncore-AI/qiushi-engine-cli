import json
from pathlib import Path
import tempfile
import unittest

from aros_research.context.conversation import goal_editor
from aros_research.context.history_selection import select_history
from aros_research.context.history_view import inherited
from aros_research.core import ResearchService
from aros_research.core.store import now
from aros_research.database import connect
from aros_research.history import _records_at_commit


def check_frozen_citations(case, frozen):
    message, = frozen["conversation"]

    def citation(version):
        ref = {"origin": "lab", "object_id": "sample", "version_id": version}
        return {"scope": {"user_id": "u", "workspace_id": "w", "project_id": "prior"},
                "ref": ref, "title": "Scan", "location": {"ref": ref, "offset": 12}}

    frozen["conversation"] = [
        {**message, "id": "first", "sources": json.dumps([citation("v1")])},
        {**message, "id": "second", "sources": [citation("v2")]},
        {**message, "id": "plain"},
        {**message, "id": "direct", "recipient": "Agent4", "sources": [citation("v3")]},
    ]
    state = {"id": "child", "inherited_context": frozen}
    for actor in ("SessionSpirit", "Agent4"):
        view = select_history(state, actor=actor).render()
        rows = json.loads(view.split("\n", 1)[1])["inherited_context"]["conversation"]
        expected = [[citation("v1")], [citation("v2")], None]
        if actor == "Agent4":
            expected.append([citation("v3")])
        case.assertEqual([row.get("sources") for row in rows], expected)


class ForkDialogueTests(unittest.TestCase):
    def test_fork_keeps_each_visible_human_message_bound_to_its_original_citation(self):
        step = {"id": "s", "ordinal": 1, "role": "Agent2", "phase": "Explore", "artifacts": [],
                "meta_trace": {"Deep-Reasoning": "Calibrated.",
                               "Research-Relay": {"tx_task": "Read", "rx_task": "Compare"}}}
        frozen = {"origin": {"session_id": "parent", "step_id": "s", "snapshot_id": "snap"}, "steps": [step]}
        message = {"actor": "human", "kind": "communication", "content": [{"type": "text", "text": "This one."}]}
        frozen["conversation"] = [message]
        check_frozen_citations(self, frozen)

    def test_choice_is_frozen_at_commit_and_mode_has_no_human_author(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        db = connect(root / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        sid = service.create_session("Measure", workspace_root=str(root), model={"model": "local"},
            scope={"user_id": "owner", "workspace_id": "w"}, sync_instruction_files=False)["id"]
        service.store.message(sid, "human", [{"type": "text", "text": "Mode changed."}], kind="mode_revision")
        service.store.message(sid, "runtime", [{"type": "text", "text": "Mode restored."}], kind="mode_revision")
        choices = [{"label": "Reference", "value": scale} for scale in ("dry", "wet")]
        decision = service.request_decision(sid, "Choose", [], actor="Agent2", questions=[
            {"id": "reference", "question": "Which sample?", "options": choices}])
        service.resolve_decision(decision["id"], answers=[{"question_id": "reference",
            "selected_options": ["wet"], "text": "Only below 300 K."}])
        step = {"session_id": sid, "id": "s", "ordinal": 1, "role": "Agent2", "phase": "Explore", "artifacts": [],
                "meta_trace": {"Deep-Reasoning": "Calibrated.",
                               "Research-Relay": {"tx_task": "Read", "rx_task": "Compare"}}}
        service.start_loop(sid, include_snapshot=False)
        step["committed_at"] = now()
        db.execute("""INSERT INTO research_steps(id,session_id,loop_id,ordinal,role,phase,status,checkpoint,
                      created_at,committed_at)
                   SELECT :id,:session_id,id,:ordinal,:role,:phase,'committed','{}',:committed_at,:committed_at
                   FROM research_loops WHERE session_id=:session_id""",
                   {k: v for k, v in step.items() if k not in ("meta_trace", "artifacts")})
        service.store.event(sid, "step_committed", {"step_id": step["id"]})
        service.message(sid, "A later correction.")
        rows, _, _ = _records_at_commit(service, step)
        inherited = {"origin": {"session_id": sid, "step_id": step["id"], "snapshot_id": "snap"},
                     "steps": [step], "conversation": rows}
        prompt = select_history({"id": "copy", "inherited_context": inherited}, actor="Agent3").render()
        visible = json.loads(prompt.split("\n", 1)[1])["inherited_context"]["conversation"]
        self.assertEqual([m["actor"] for m in visible if m["kind"] == "mode_revision"], ["runtime"] * 2)
        reply, = [m for m in visible if m["kind"] == "decision_reply"]
        self.assertEqual(reply["in_reply_to"]["questions"][0]["selected_options"], choices[1:])
        self.assertIn("Only below 300 K.", prompt)
        self.assertNotIn("later correction", prompt)

    def test_a_legacy_revision_number_has_no_meaning_outside_its_owner(self):
        old = {"revision": 4, "content": {"understanding": "Use the slower scan."}}
        self.assertEqual(inherited({"spirit_memory": old})["spirit_memory"], {"content": old["content"]})
        saved = {**old, "session_id": "original"}
        self.assertEqual(inherited({"spirit_memory": saved})["spirit_memory"], saved)

    def test_source_is_not_guessed_from_equal_goal_text(self):
        source = {"actor": None, "source_message_id": None}
        goal = {"revision": 5, "goal": "Use the cold sample."}
        session = {"goal_revision": 2, "goal_source": source, "goal": goal["goal"], "original_goal": "Measure",
                   "inherited_context": {"origin": {"step_id": "chosen"}, "goal_versions": [goal],
                                         "checkpoint": {"goal_revision": 5}}}
        self.assertEqual(goal_editor(session, source), source)
        goal.update(actor="Agent4", source_actor="human")
        self.assertEqual(goal_editor(session, source), {**source, "actor": "Agent4", "source_actor": "human"})
        self.assertEqual(goal_editor({**session, "goal_revision": 3}, source), source)
