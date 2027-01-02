"""The last applicable Spirit response owns the transition out of a research Loop."""
import json
from pathlib import Path
import tempfile
import unittest

from aros_research import loop_work
from aros_research.core import loops
from aros_research.core.dispatch import admit_step, prepare_run
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.spirit import boundary


class WorkEndTests(unittest.TestCase):
    def setUp(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        db = connect(Path(root.name) / "research.sqlite")
        self.addCleanup(db.close)
        self.service = service = ResearchService(db, None)
        self.sid = sid = service.create_session(goal="Compare two results.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root.name, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        self.early = self.instruction()
        service.start_loop(sid, stage="research", delivery=True, include_snapshot=False)
        run = admit_step(service, sid, execution_allowed=True)
        step = service.store.require("research_runs", run)["step_id"]
        with service.store.transaction(sid):
            db.execute("UPDATE research_steps SET status='committed',meta_trace='{}' WHERE id=:step", {"step": step})
            db.execute("UPDATE research_runs SET consumed=1,status='completed' WHERE id=:id", {"id": run})
        self.step = service.store.require("research_steps", step)

    def instruction(self):
        with self.service.store.transaction(self.sid):
            return self.service.store.message(self.sid, "human", [{"type": "text", "text": "Stop now."}])

    def review(self, parent=None):
        service, sid = self.service, self.sid
        with service.store.transaction(sid):
            session = service.context_state(sid)
            loop = loops.context(service, session)
            self.assertTrue(loop["delivery"])
            run = prepare_run(service, session, actor="SessionSpirit", kind="spirit", messages=[],
                              step=self.step, step_handoff=True, parent=parent)
            seq = service.store.one("SELECT MAX(seq) AS seq FROM research_messages WHERE session_id=:sid", {"sid": sid})
            service.store.save_run_context(run["id"], {"step_handoff": {
                "step_id": self.step["id"], "loop_id": loop["id"], "routing": True, "stage": "research",
                "goal_revision": session["goal_revision"], "delivery_goal_revision": loop["goal_revision"],
                "human_seq": seq["seq"]}})
            service.db.execute("UPDATE research_runs SET status='completed',consumed=1 WHERE id=:id", {"id": run["id"]})
        return {**run, "status": "completed", "snapshot": {"revision": 1, "spec": {"messages": []}}}

    def finish(self, run, *, stop=None, message=None, published_message_id=None, artifacts=None, **handoff):
        record = {"Method": "Spirit-Response", "handoff": {"state": "End", **handoff}, "understanding": "Compared."}
        if message is not None:
            record["message"] = message
        if published_message_id is not None:
            record["published_message_id"] = published_message_id
        if artifacts is not None:
            record["artifacts"] = artifacts
        if stop:
            record.update(completion="stop", source_message_id=stop)
        loop_work.refresh(self.service, self.sid)
        with self.service.store.transaction(self.sid):
            self.assertTrue(boundary.consume_review(self.service, run, record))
        return boundary._outcome(self.service, run["id"])["status"]

    def test_restored_wait_belongs_only_to_the_latest_step_and_review(self):
        from aros_research.views import progress, session_view, watch

        service, sid = self.service, self.sid
        previous = self.review()
        latest = self.review(parent=previous["id"])
        with service.store.transaction(sid):
            for run, status in ((previous, "waiting_for_work"), (latest, "continue")):
                service.store.remember("spirit-completion:" + run["id"], "spirit_completion", {}, {"status": status})
            service.store.remember("spirit-completion:unrelated", "spirit_completion", {},
                                   {"status": "complete", "completion_reason": "sample\x00text"})

        def check(expected):
            for page in (progress(service, sid), watch(service, sid), service.snapshot(sid),
                         session_view(service, sid, view="workspace", panel=True), service.list_sessions()[0]):
                self.assertIsNone(page["main_run"])
                self.assertEqual(page["status"], "waiting_for_condition" if expected else "running")
                if expected:
                    self.assertEqual(page["pending_work"]["review_run_id"], latest["id"])
                else:
                    self.assertIsNone(page["pending_work"])

        check(False)
        with service.store.transaction(sid):
            service.store.remember("spirit-completion-replay:" + latest["id"], "spirit_completion", {},
                                   {"status": "waiting_for_work"})
        check(True)
        with service.store.transaction(sid):
            service.db.execute("""INSERT INTO research_steps
                (id,session_id,loop_id,ordinal,role,phase,status,checkpoint,created_at)
                SELECT 'later',session_id,loop_id,ordinal+1,role,phase,'prepared',checkpoint,created_at
                FROM research_steps WHERE id=:step""", {"step": self.step["id"]})
        check(False)

    def test_end_reads_an_authored_reason_inside_the_route_without_replacing_a_top_level_one(self):
        route = {"state": "End", "delivery": "fulfilled", "understanding": "The measurements agree."}
        response = {"Method": "Spirit-Response", "handoff": route}
        record = boundary.handoff_response(response)
        self.assertEqual(record["understanding"], route["understanding"])
        self.assertNotIn("understanding", response)
        self.assertIsNone(boundary._handoff_error({"routing": True}, record))
        explicit = {**response, "understanding": "A control still disagrees."}
        self.assertEqual(boundary.handoff_response(explicit), explicit)
        for missing in (None, "  ", {"message": "Finished"}):
            invalid = {**response, "handoff": {**route, "understanding": missing}}
            self.assertIsNotNone(boundary._handoff_error({"routing": True}, boundary.handoff_response(invalid)))

    def test_misplaced_fields_are_corrected_without_adopting_a_nested_decision(self):
        reason = {"result": "The two measurements agree.", "scope": ["blue", "red"]}
        route = {"state": "End"}
        response = {"Method": "Spirit-Response"}
        for field, container, value in (("handoff", "understanding", route),
                                        ("understanding", "handoff", reason)):
            enclosing = route if container == "handoff" else reason
            nested = {**response, container: {**enclosing, field: value}}
            error = boundary._handoff_error({"routing": True}, boundary.handoff_response(nested))
            self.assertIn(f"{container}.{field}", error)
            self.assertIn("top level", error)
            self.assertNotIn("measurements", error)
        corrected = {**response, "handoff": route, "understanding": reason}
        self.assertIsNone(boundary._handoff_error({"routing": True}, corrected))

    def test_closing_publication_is_explicit_and_separate_from_routing(self):
        route = {"state": "End"}
        corrected = {"Method": "Spirit-Response", "understanding": "Finished.", "handoff": route}
        review = {"routing": True}
        internal = {"message": "Check the source.", "files": ["private/curve.csv"]}
        for handoff in ({"state": "Continue", "agent": "Agent1", "phase": "Explore"},
                        {**route, "next_loop": {"stage": "delivery", "mode": "writing"}},
                        {**route, "delivery": "pending"}):
            self.assertIsNone(boundary._handoff_error(review, {**corrected, "handoff": {**handoff, **internal}}))
        ambiguous = {**corrected, "handoff": {**route, **internal}}
        error = boundary._handoff_error(review, ambiguous)
        self.assertIn("handoff.message", error)
        self.assertIn("handoff.files", error)
        self.assertNotIn("Check the source", error)
        self.assertIsNone(boundary._handoff_error(review, {**ambiguous, "message": "Done",
                                                         "artifacts": [{"path": "spectrum.csv"}]}))
        self.assertIsNone(boundary._handoff_error(review, {**ambiguous, "completion": "stop"}))
        self.assertIsNone(boundary._handoff_error({**review, "delivery_goal_revision": 1, "goal_revision": 1},
                                                 ambiguous))
        for field, secret in (("message", "Confidential spectral fit"),
                              ("published_message_id", 1),
                              ("artifacts", [{"path": "private/curve.csv"}]),
                              ("deliverables", ["private/curve.csv"]),
                              ("files", ["private/curve.csv"]),
                              ("outputs", {"files": ["private/curve.csv"]})):
            nested = {**corrected, "handoff": {**route, field: secret}}
            error = boundary._handoff_error({"routing": True}, nested)
            self.assertIn(f"handoff.{field}", error)
            self.assertIn("top level", error)
            self.assertNotIn("private", error)
            self.assertNotIn("Confidential", error)
        for alias in ("deliverables", "files"):
            misnamed = {**corrected, alias: [{"path": "private/curve.csv"}]}
            error = boundary._handoff_error({"routing": True}, misnamed)
            self.assertIn(alias, error)
            self.assertIn("artifacts", error)
            self.assertNotIn("private", error)
        for bad_artifacts in (["private/curve.csv"], "private/curve.csv", [None]):
            error = boundary._handoff_error({"routing": True}, {**corrected, "artifacts": bad_artifacts})
            self.assertIn("artifacts", error)
            self.assertNotIn("private", error)
        self.assertIn("message", boundary._handoff_error({"routing": True}, {**corrected, "message": ["not a string"]}))
        empty_nested = {**corrected, "handoff": {**route, "message": "  ", "artifacts": [], "deliverables": []}}
        self.assertIsNone(boundary._handoff_error({"routing": True}, empty_nested))
        valid_refs = {**corrected, "artifacts": [{"path": "../deliverables/curve.csv"},
                                                 {"ref": {"object_id": "protocol", "version_id": "v1"}}]}
        self.assertIsNone(boundary._handoff_error({"routing": True}, valid_refs))

    def test_stop_is_bound_to_the_current_loop_and_expires_with_its_goal(self):
        current = self.instruction()
        old = self.review()
        self.assertEqual(self.finish(old, stop=self.early), "protocol_correction")
        retry = self.review(old["id"])
        self.assertEqual(self.finish(retry, stop=current), "stop")
        session = self.service.snapshot(self.sid)
        self.assertEqual(session["stopped_by_message_id"], current)
        self.assertIsNone(session["handoff_status"])
        self.service.revise_goal(self.sid, "Consider a third result.", reason="new data", expected_revision=1)
        self.assertNotIn("stopped_by_message_id", self.service.snapshot(self.sid))

    def test_late_review_cannot_overwrite_retry_even_with_clock_skew(self):
        old = self.review()
        retry = self.review(old["id"])
        with self.service.store.transaction(self.sid):
            self.service.db.execute("UPDATE research_runs SET created_at='2020-01-01' WHERE id=:id", {"id": retry["id"]})
        self.assertEqual(self.finish(old, delivery="pending"), "superseded")
        self.assertEqual(self.finish(retry, delivery="fulfilled"), "protocol_correction")
        retry = self.review(retry["id"])
        self.assertEqual(self.finish(retry, delivery="fulfilled", message="The comparison is complete."), "complete")
        self.assertIsNone(self.service.snapshot(self.sid)["handoff_status"])
        loops.continue_handoff(self.service, self.sid)
        self.assertEqual(len(self.service.snapshot(self.sid)["loops"]), 1)

    def test_fulfilled_delivery_cannot_finish_without_a_publication(self):
        run = self.review()
        self.assertEqual(self.finish(run, delivery="fulfilled"), "protocol_correction")
        outcome = boundary._outcome(self.service, run["id"])
        self.assertIn("no user-facing publication", outcome["error"])

        run = self.review(run["id"])
        self.assertEqual(self.finish(run, delivery="fulfilled", artifacts=[]), "protocol_correction")

    def test_empty_paths_do_not_stand_in_for_an_external_delivery(self):
        run = self.review()
        self.assertEqual(self.finish(run, delivery="fulfilled", artifacts=[{"path": ""}, {"uri": "   "}]),
                         "protocol_correction")
        external = [{"note": "Results are in the shared instrument archive, collection 81."},
                    {"uri": "https://example.org/archive/81"}]
        self.assertEqual(self.finish(self.review(run["id"]), delivery="fulfilled", artifacts=external), "complete")
        reply, = [m for m in self.service.snapshot(self.sid)["conversation"] if m["kind"] == "response"]
        self.assertEqual(reply["outputs"]["artifacts"], external)

    def test_fulfilled_delivery_keeps_the_current_core_answer_without_republishing_it(self):
        from aros_research.views import conversation

        with self.service.store.transaction(self.sid):
            original = self.service.store.message(self.sid, self.step["role"], [{"type": "text", "text": "Fit β"}],
                kind="response", step_id=self.step["id"], source_run_id=self.step["run_id"])
        self.assertEqual(self.finish(self.review(), delivery="fulfilled"), "complete")
        answer, = conversation(self.service, self.sid, response_step_id=self.step["id"])["items"]
        self.assertEqual(answer["id"], original)

    def test_fulfilled_delivery_only_counts_files_bound_to_this_goal_and_step(self):
        checkpoint = json.loads(self.step["checkpoint"])
        checkpoint["outputs"] = {"source_run_id": self.step["run_id"],
                                 "files": [{"path": "fit.csv", "mode": "snapshot"}]}
        def write_capture(run):
            checkpoint["workspace_capture"] = {"command_id": "step-files:" + run}
            with self.service.store.transaction(self.sid):
                self.service.db.execute("UPDATE research_steps SET checkpoint=:value WHERE id=:step",
                    {"value": json.dumps(checkpoint), "step": self.step["id"]})

        write_capture("superseded")
        review = self.review()
        self.assertEqual(self.finish(review, delivery="fulfilled"), "protocol_correction")
        write_capture(self.step["run_id"])
        self.assertEqual(self.finish(self.review(review["id"]), delivery="fulfilled"), "complete")

    def test_a_failed_file_does_not_hide_an_independent_core_reference(self):
        outputs = {"source_run_id": self.step["run_id"], "artifacts": [{"path": "missing.csv"}],
                   "files": [], "file_errors": [{"artifact_index": 0, "code": "missing"}]}
        def publish():
            with self.service.store.transaction(self.sid):
                self.service.db.execute("UPDATE research_steps SET trace_record=:value WHERE id=:step",
                    {"value": json.dumps({"outputs": outputs}), "step": self.step["id"]})

        publish()
        review = self.review()
        self.assertEqual(self.finish(review, delivery="fulfilled"), "protocol_correction")
        outputs["artifacts"].append({"uri": "https://example.org/archive/81"})
        publish()
        self.assertEqual(self.finish(self.review(review["id"]), delivery="fulfilled"), "complete")

    def test_old_answer_does_not_fulfil_a_revised_goal(self):
        with self.service.store.transaction(self.sid):
            self.service.store.message(self.sid, self.step["role"], [{"type": "text", "text": "Fit α"}],
                kind="response", step_id=self.step["id"], source_run_id=self.step["run_id"])
        self.service.revise_goal(self.sid, "Apply the correction.", reason="New conditions", expected_revision=1)
        self.assertEqual(self.finish(self.review(), delivery="fulfilled"), "protocol_correction")

    def test_changed_goal_does_not_silently_cancel_a_delivery(self):
        self.service.revise_goal(self.sid, "Include uncertainty.", reason="clarification", expected_revision=1)
        first = self.review()
        self.assertEqual(self.finish(first), "protocol_correction")
        self.assertEqual(self.finish(self.review(first["id"]), delivery="pending"), "complete")
        state = self.service.snapshot(self.sid)
        self.assertEqual(state["loop_goal_revision"], 2)
        self.assertEqual(state["handoff_status"], "pending")
        self.assertIn(self.sid, self.service.pending_sessions())
        loops.continue_handoff(self.service, self.sid)
        loops.continue_handoff(self.service, self.sid)
        self.assertEqual([loop["stage"] for loop in self.service.snapshot(self.sid)["loops"]], ["research", "delivery"])

    def test_withdrawn_delivery_cannot_be_promised_again_in_the_same_handoff(self):
        run = self.review()
        self.assertEqual(self.finish(run, delivery="withdrawn", next_loop={"stage": "delivery", "mode": "writing"}),
                         "protocol_correction")
        self.assertEqual(self.finish(self.review(run["id"]), delivery="withdrawn"), "complete")
        self.assertIsNone(self.service.snapshot(self.sid)["handoff_status"])

    def test_new_delivery_is_checked_even_without_an_earlier_commitment(self):
        review = {"routing": True, "stage": "research", "goal_revision": 1}
        handoff = {"state": "End", "next_loop": {"stage": "delivery", "mode": "writing"}}
        result = {"Method": "Spirit-Response", "understanding": "Estimate ready.", "handoff": handoff}
        self.assertIsNone(boundary._handoff_error(review, result))
        for state in ("withdrawn", "fulfilled"):
            handoff["delivery"] = state
            self.assertIn("outstanding delivery", boundary._handoff_error(review, result))

    def test_answer_after_completion_returns_to_the_same_step_before_delivery(self):
        service, sid = self.service, self.sid
        question = service.request_decision(sid, "Send a report?", ["Summary only", "Full report"],
                                            actor="Agent1", inquiry=True)
        previous = self.review()
        self.assertEqual(self.finish(previous, delivery="pending"), "complete")
        service.resolve_decision(question["id"], "Keep only the estimate.", command_id="preference")
        loops.continue_handoff(service, sid)
        self.assertIsNone(admit_step(service, sid, execution_allowed=True))
        retry = boundary.prepare(service, sid)
        self.assertEqual((retry["step_id"], retry["parent_run_id"]), (self.step["id"], previous["id"]))
        self.assertIn("Keep only the estimate.", retry["spec"])
        self.assertIsNone(boundary.prepare(service, sid))
        self.assertEqual(len(service.snapshot(sid)["loops"]), 1)
        with service.store.transaction(sid):
            service.db.execute("UPDATE research_runs SET status='completed',consumed=1 WHERE id=:id", {"id": retry["id"]})
        self.assertEqual(self.finish({**retry, "status": "completed", "snapshot": {}}, delivery="withdrawn"), "complete")
        loops.continue_handoff(service, sid)
        state = service.snapshot(sid)
        self.assertIsNone(state["handoff_status"])
        self.assertEqual((len(state["loops"]), len(state["steps"])), (1, 1))
