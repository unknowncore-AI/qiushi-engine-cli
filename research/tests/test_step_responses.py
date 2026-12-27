import json
from pathlib import Path
import tempfile
import unittest

from aros_research import outputs
from aros_research.core.dispatch import admit_step, prepare_run
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.spirit.publication import publish_result
from aros_research.views import conversation, step_view


class StepResponseTests(unittest.TestCase):
    def setUp(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        db = connect(Path(root.name) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        session = service.create_session(goal="Compare the fits.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root.name, model={"model": "fixture"}, sync_instruction_files=False)
        sid = session["id"]
        service.start_loop(sid, include_snapshot=False)
        run = admit_step(service, sid, execution_allowed=True)
        step = service.store.require("research_runs", run)["step_id"]

        self.service, self.sid, self.run, self.step = service, sid, run, step

    def test_files_and_an_uncited_update_are_distinct_until_a_handoff_attaches_them(self):
        service, sid, run, step = self.service, self.sid, self.run, self.step
        files = {"source_run_id": run, "artifacts": [{"path": "curve.csv"}], "files": []}
        with service.store.transaction(sid):
            review = prepare_run(service, service.context_state(sid), actor="SessionSpirit", kind="spirit",
                                 messages=[], step=service.store.require("research_steps", step), step_handoff=True)
            service.db.execute("""UPDATE research_steps SET status='committed',meta_trace=:record,trace_record=:trace
                WHERE id=:step""", {"step": step, "record": json.dumps({"artifacts": files["artifacts"]}),
                                     "trace": json.dumps({"outputs": files})})

            def send(text, source=run, recipient=None):
                return service.store.message(sid, "Agent1", [{"type": "text", "text": text}], step_id=step,
                                             recipient=recipient, source_run_id=source, source_tool_call_id="send")
            send("Starting")
            chosen = send("Fit β")
            send("Discussion", source="parallel")
            send("Private", recipient="Agent2")

        note = step_view(service, sid, step, view="record")["trace"]["last_communication"]
        self.assertEqual((note["id"], note["text"], note["source_run_id"]), (chosen, "Fit β", run))
        self.assertEqual(conversation(service, sid, response_step_id=step)["items"], [])
        with service.store.transaction(sid):
            outputs.associate(service, chosen, {**files, "source_run_id": review["id"]})
        reply, = conversation(service, sid, response_step_id=step)["items"]
        self.assertEqual((reply["id"], reply["actor"], reply["source_run_id"]), (chosen, "Agent1", run))
        self.assertEqual(reply["outputs"]["source_run_id"], review["id"])

    def test_misquoted_update_does_not_hide_the_current_runs_files(self):
        service, sid = self.service, self.sid
        with service.store.transaction(sid):
            run = service.store.require("research_runs", self.run)
            run["snapshot"] = {}
            other = service.store.message(sid, run["actor"], [{"type": "text", "text": "Other fit"}],
                                          step_id=self.step, source_run_id="parallel", source_tool_call_id="send")
            record = {"Method": "Meta-Trace", "published_message_id": other, "artifacts": [{"path": "fit.csv"}]}
            publish_result(service, run, record)

        reply, = conversation(service, sid, response_step_id=self.step)["items"]
        self.assertNotEqual(reply["id"], other)
        self.assertEqual(reply["content"], [])
        self.assertEqual(reply["source_run_id"], self.run)
        self.assertEqual(reply["outputs"]["artifacts"], record["artifacts"])
        self.assertIsNone(outputs.messages(service, [{"id": other}])[0]["outputs"])

    def test_selected_responses_keep_their_own_outputs_and_cursor(self):
        service, sid, run, step = self.service, self.sid, self.run, self.step

        def post(text, source, kind="response"):
            return service.store.message(sid, "Agent1", [{"type": "text", "text": text}],
                                         kind=kind, step_id=step, source_run_id=source)

        with service.store.transaction(sid):
            older = post("Earlier result", None)
            final = post("Final result", run)
            outputs.associate(service, final, {"source_run_id": run, "artifacts": [{"path": "fit.csv"}]})
            post("Side dialogue", "independent")
            post("Progress", run, kind="communication")

        page = conversation(service, sid, response_step_id=step, limit=1)
        self.assertTrue(page["has_more"])
        self.assertEqual([item["id"] for item in page["items"]], [final])
        self.assertEqual(page["items"][0]["outputs"]["artifacts"], [{"path": "fit.csv"}])
        prior = conversation(service, sid, response_step_id=step, before=page["next_before"])
        self.assertEqual([item["id"] for item in prior["items"]], [older])
        self.assertIsNone(prior["items"][0]["outputs"])
        self.assertEqual(conversation(service, sid, response_step_id="unrelated")["items"], [])
        with self.assertRaises(ValueError):
            conversation(service, sid, response_step_id=step, message_ids=[final])

        with service.store.transaction(sid):
            review = prepare_run(service, service.context_state(sid), actor="SessionSpirit", kind="spirit",
                                 messages=[], step=service.store.require("research_steps", step), step_handoff=True)
            published = service.store.message(sid, "SessionSpirit", [{"type": "text", "text": "Revised fit"}],
                                              step_id=step, source_run_id=review["id"], source_tool_call_id="send")
            outputs.associate(service, published, {"source_run_id": review["id"], "artifacts": [{"path": "final.csv"}]})
            service.store.message(sid, "SessionSpirit", [{"type": "text", "text": "Later note"}],
                                  step_id=step, source_run_id=review["id"], source_tool_call_id="note")
        handoff = conversation(service, sid, response_step_id=step, limit=1)
        self.assertEqual([item["id"] for item in handoff["items"]], [published])
        self.assertEqual(handoff["items"][0]["outputs"]["artifacts"], [{"path": "final.csv"}])
