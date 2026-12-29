import json
from pathlib import Path
import tempfile
import unittest

from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.views import conversation


class ReplySelectionTests(unittest.TestCase):
    def test_navigator_retains_the_resolved_choice_at_the_step_boundary(self):
        from aros_research.core.dispatch import admit_step
        from aros_research.long_memory.human_inputs import attach
        from aros_research.long_memory.model_view import record

        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        db = connect(root / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        sid = service.create_session("Compare", workspace_root=str(root), model={"model": "fixture"},
            scope={"user_id": "u", "workspace_id": "w"}, sync_instruction_files=False)["id"]
        service.start_loop(sid, include_snapshot=False)
        run = admit_step(service, sid, execution_allowed=True)
        step = service.store.require("research_runs", run)["step_id"]
        service.store.message(sid, "human", [{"type": "text", "text": "Auto"}], kind="mode_revision")
        options = [{"label": "Spectrum", "value": value} for value in ("blue", "red")]
        question = service.request_decision(sid, "Detector", [], actor="Agent3",
            questions=[{"id": "band", "question": "Which band?", "options": options}])
        service.resolve_decision(question["id"], answers=[{"question_id": "band",
            "selected_options": ["red"], "text": "Only below saturation."}])
        db.execute("UPDATE research_steps SET status='committed' WHERE id=:step", {"step": step})
        service.store.event(sid, "step_committed", {"step_id": step})
        service.message(sid, "Later correction")
        saved, = attach(service, sid, [{"id": step}])
        opening, answer = record(saved)["human_inputs"]
        self.assertEqual(opening["kind"], "original_goal")
        self.assertEqual(answer["in_reply_to"]["actor"], "Agent3")
        self.assertEqual(answer["in_reply_to"]["questions"][0]["selected_options"], [options[1]])
        self.assertIn("Only below saturation.", answer["content"][0]["text"])

    def test_only_the_answered_message_carries_its_values_in_question_order(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        db = connect(Path(root.name) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        options = [{"label": "Spectrum", "value": value} for value in ("blue", "red")]
        questions = [{"id": key, "question": key + "?", "options": options} for key in ("z", "a")]
        for sid, value in (("one", "red"), ("two", "blue")):
            service.create_session("Compare", session_id=sid, workspace_root=root.name,
                scope={"user_id": "u", "workspace_id": "w"}, model={"model": "fixture"},
                sync_instruction_files=False)
            question = service.request_decision(sid, "Detector", [], actor="Agent1", questions=questions)
            service.resolve_decision(question["id"], answers=[
                {"question_id": "a", "selected_options": [value]}, {"question_id": "z", "text": "Spectrum"}])

        for sid, value in (("one", "red"), ("two", "blue")):
            before, = conversation(service, sid, limit=1)["items"]
            self.assertEqual(before["active_number"], 1)
            self.assertNotIn("decision_answers", before)
            reply, = conversation(service, sid, limit=1, include_selections=True)["items"]
            self.assertEqual(reply.pop("decision_answers"), [
                {"question_id": "z", "selected_options": []},
                {"question_id": "a", "selected_options": [value]}])
            self.assertEqual(reply, before)
            model_reply = service.context_state(sid)["conversation"][-1]
            self.assertEqual(model_reply["in_reply_to"]["selected_options"], {"a": [value]})
            plain = service.request_decision(sid, "Again?", [], actor="Agent2", questions=questions)
            service.resolve_decision(plain["id"], "Spectrum")
            page = conversation(service, sid, include_selections=True)
            self.assertEqual([m["id"] for m in page["items"] if "decision_answers" in m], [reply["id"]])
            plain_reply = service.context_state(sid)["conversation"][-1]
            self.assertNotIn("selected_options", plain_reply["in_reply_to"])

    def test_open_inquiry_supplies_the_selected_value_to_the_active_main(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        db = connect(root / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        sid = service.create_session("Compare", workspace_root=str(root), model={"model": "fixture"},
            scope={"user_id": "u", "workspace_id": "w"}, sync_instruction_files=False)["id"]
        run = service.spirit(sid)["id"]
        options = [{"label": "Spectrum", "value": value} for value in ("blue", "red")]
        inquiry = service.request_decision(sid, "Detector", [], actor="SessionSpirit", run_id=run,
            inquiry=True, questions=[{"id": "band", "question": "Which band?", "options": options}])
        service.resolve_decision(inquiry["id"], answer="Keep the baseline.",
                                 answers=[{"question_id": "band", "selected_options": ["red"]}])
        wire = service.store.one("SELECT payload FROM research_outbox WHERE operation='input' AND run_id=:run",
                                 {"run": run})
        header, body = json.loads(wire["payload"])["content"]
        self.assertEqual(json.loads(header["text"].split(" in reply to #1 ")[1])["selected_options"],
                         {"band": ["red"]})
        self.assertIn("Keep the baseline.", body["text"])
