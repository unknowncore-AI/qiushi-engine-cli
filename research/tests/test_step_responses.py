import json
from pathlib import Path
import tempfile
import unittest

from aros_research import outputs
from aros_research.core.dispatch import admit_step, prepare_run
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.spirit.publication import publish_active, publish_result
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

    def _closing_run(self, record=None):
        from aros_research.spirit import boundary
        service = self.service
        with service.store.transaction(self.sid):
            service.db.execute("UPDATE research_runs SET status='completed',consumed=1 WHERE id=:run",
                               {"run": self.run})
            service.db.execute("UPDATE research_steps SET status='committed',meta_trace=:record WHERE id=:step",
                               {"step": self.step, "record": json.dumps(record or {})})
        boundary.prepare(service, self.sid)
        return service.store.one("SELECT * FROM research_runs WHERE kind='spirit' AND step_id=:step", {"step": self.step})

    def _finish(self, review, **fields):
        from aros_research.spirit.boundary import consume_review
        from aros_research.loop_work import refresh
        refresh(self.service, self.sid)
        snapshot = {"revision": 1, "spec": json.loads(review["spec"])}
        with self.service.store.transaction(self.sid):
            consume_review(self.service, {**review, "status": "completed", "snapshot": snapshot},
                {"Method": "Spirit-Response", "understanding": "Comparison complete.",
                 "handoff": {"state": "End"}, **fields})
        return step_view(self.service, self.sid, self.step, view="record")["trace"].get("reused_publication")

    def test_workspace_files_are_not_publications_and_explicit_delivery_keeps_its_paths(self):
        sid = self.sid
        uri = f"workspace:///Sessions/{sid}/workspace/fit.csv"
        with self.service.store.transaction(sid):
            self.service.db.execute("""UPDATE research_steps SET artifacts=:assets, trace_record=:trace
                WHERE id=:step""", {"step": self.step, "assets": json.dumps([{"uri": uri}]),
                    "trace": json.dumps({"outputs": {"source_run_id": self.run, "files": [], "artifacts": []}})})
        review = self._closing_run({"Research-Relay": {"state": "End"}})
        instructions = json.loads(review["spec"])["messages"][-1]["content"][0]["text"]
        self.assertIn("no user-facing reply or declared file outputs", instructions)
        self.assertIn("top-level message", instructions)
        self.assertIn("top-level artifacts", instructions)
        self.assertNotIn(uri, instructions)
        self.assertEqual(conversation(self.service, sid, response_step_id=self.step)["items"], [])
        self._finish(review, message="Use the calibrated curve.", artifacts=[{"uri": uri}])
        reply, = conversation(self.service, sid, response_step_id=self.step)["items"]
        self.assertEqual(reply["content"][0]["text"], "Use the calibrated curve.")
        file, = reply["outputs"]["files"]
        self.assertEqual((file["mode"], file["path"]), ("current", f"Sessions/{sid}/workspace/fit.csv"))

    def test_file_notice_is_specific_to_the_step_and_its_author(self):
        from aros_research.spirit.boundary import _file_notice

        assets = [{"uri": "workspace:///Sessions/s/workspace/table.csv"}]
        step = {"id": "s1", "run_id": "core", "trace_record": json.dumps({"outputs": None})}
        current = {**step, "meta_trace": {"Research-Relay": {"state": "End"}}, "artifacts": assets}
        def notice(messages=(), **changes):
            return _file_notice(step, {"steps": [{**current, **changes}], "conversation": messages})

        note = {"step_id": "s1", "actor": "Agent1", "kind": "communication", "recipient": None}
        self.assertEqual(notice([note]), "")
        self.assertTrue(notice([{**note, "step_id": "earlier"}, {**note, "actor": "human"},
                                {**note, "recipient": "Agent4"}]))
        self.assertEqual(notice(meta_trace={"Research-Relay": {"state": "Continue"}}), "")
        self.assertEqual(notice(artifacts=[{"uri": "execution:///tmp/result"}]), "")
        self.assertEqual(notice(run_id="replacement"), "")
        step["trace_record"] = json.dumps({"outputs": {"source_run_id": "core", "files": [{"path": "table.csv"}]}})
        self.assertEqual(notice(), "")
        step["trace_record"] = json.dumps({"outputs": {"source_run_id": "core", "file_errors": [
            {"artifact_index": 0, "path": "absent.csv", "code": "missing"}]}})
        self.assertIn("absent.csv", notice())
        step["trace_record"] = None
        self.assertEqual(notice(), "")

    def _consume_review(self, review, record):
        from aros_research.core.dispatch import consume

        service, sid = self.service, self.sid
        spec = json.loads(review["spec"])
        content = [{"type": "text", "text": json.dumps(record)}]
        snapshot = {"revision": 1, "spec": spec, "result": {"content": content},
                    "messages": [*spec["messages"], {"role": "assistant", "message_id": review["id"] + ":end",
                                                     "content": content}]}
        with service.store.transaction(sid):
            service.db.execute("UPDATE research_runs SET status='completed',snapshot=:value WHERE id=:run",
                               {"value": json.dumps(snapshot), "run": review["id"]})
        consume(service, review["id"])

    def test_failed_handoff_reports_only_the_current_unretried_review(self):
        from aros_research.spirit.boundary import prepare
        from aros_research.views import progress, session_view

        service, sid = self.service, self.sid
        review = self._closing_run()
        end = {"state": "End", "next_loop": {"stage": "delivery", "mode": "writing"}}
        for attempt, record in enumerate((end, {"Method": "Spirit-Response", "handoff": end}, end)):
            self._consume_review(review, record)
            if attempt < 2:
                self.assertNotIn("handoff_error", progress(service, sid))
                prepare(service, sid)
                review = service.store.one("SELECT * FROM research_runs WHERE parent_run_id=:run",
                                           {"run": review["id"]})

        receipt = service.store.require("research_commands", "spirit-completion:" + review["id"])
        reason = json.loads(receipt["result"])["error"]
        expected = {"run_id": review["id"], "step_id": self.step, "message": reason}
        for view in (service.snapshot(sid), session_view(service, sid, view="workspace"),
                     progress(service, sid), service.list_sessions()[0]):
            self.assertEqual(view["status"], "needs_attention")
            self.assertEqual(view["handoff_error"], expected)
            self.assertIsNone(view["main_run"])
        self.assertIn("handoff", reason)
        self.assertIn("understanding", reason)
        service.retry_step(sid, command_id="retry", include_snapshot=False)
        resumed = progress(service, sid)
        self.assertEqual(resumed["status"], "running")
        self.assertNotIn("handoff_error", resumed)

    def test_explicit_fulfilment_requires_a_publication_even_without_a_separate_delivery_loop(self):
        from aros_research.spirit.boundary import _outcome

        review = self._closing_run()
        self._finish(review, handoff={"state": "End", "delivery": "fulfilled"}, message="  ", artifacts=[{}])
        self.assertEqual(_outcome(self.service, review["id"])["status"], "protocol_correction")
        self.assertEqual(conversation(self.service, self.sid, response_step_id=self.step)["items"], [])

    def _delivery_after_research(self, scheduled):
        from aros_research.core.loops import continue_handoff

        first = self._closing_run()
        route = {"state": "End"}
        if scheduled:
            route["next_loop"] = {"stage": "delivery", "mode": "writing"}
        self._consume_review(first, {"Method": "Spirit-Response", "handoff": route,
                                     "understanding": "The estimate is ready.", "message": "Early estimate."})
        if scheduled:
            continue_handoff(self.service, self.sid)
        else:
            self.service.start_loop(self.sid, include_snapshot=False)
        self.run = admit_step(self.service, self.sid, execution_allowed=True)
        self.step = self.service.store.require("research_runs", self.run)["step_id"]
        self.assertEqual(self.service.snapshot(self.sid)["loops"][-1]["stage"], "delivery")
        return self._closing_run()

    def test_scheduled_delivery_recovers_an_empty_end_on_the_same_step(self):
        from aros_research.spirit.boundary import prepare

        review = self._delivery_after_research(scheduled=True)
        end = {"Method": "Spirit-Response", "handoff": {"state": "End"}, "understanding": "Done."}
        self._consume_review(review, end)
        retry = prepare(self.service, self.sid)
        self.assertEqual((retry["step_id"], retry["parent_run_id"]), (self.step, review["id"]))
        self.assertIn("no user-facing publication", retry["spec"])
        self._consume_review(retry, {**end, "artifacts": [{"path": "../deliverables/fit.csv"}]})
        item, = conversation(self.service, self.sid, response_step_id=self.step)["items"]
        self.assertEqual(item["outputs"]["files"][0]["path"], f"Sessions/{self.sid}/deliverables/fit.csv")
        events = [event["data"]["status"] for event in self.service.events(self.sid)
                  if event["kind"] == "spirit_completion_reviewed"]
        self.assertEqual(events, ["complete", "protocol_correction", "complete"])

    def test_delivery_rechecks_the_last_core_file_and_replays_when_it_returns(self):
        from aros_research.spirit import boundary

        service, sid = self.service, self.sid
        review = self._delivery_after_research(scheduled=True)
        core = service.store.require("research_runs", self.run)
        saved = outputs.authored(core, {"artifacts": [{"path": "../deliverables/fit.csv"}]})
        with service.store.transaction(sid):
            service.db.execute("UPDATE research_steps SET trace_record=:record WHERE id=:step",
                               {"record": json.dumps({"outputs": saved}), "step": self.step})
        observed = []

        class Host:
            state = "missing"

            def observe_files(self, paths):
                observed.append((service.db.in_transaction, paths))
                return {"items": [{"path": p, "state": self.state} for p in paths]}

        service.gateway = Host()
        self._consume_review(review, {"Method": "Spirit-Response", "understanding": "The fit was exported.",
                                      "handoff": {"state": "End"}})
        self.assertEqual(boundary._outcome(service, review["id"])["status"], "protocol_correction")
        path = f"Sessions/{sid}/deliverables/fit.csv"
        self.assertIn(path, boundary._outcome(service, review["id"])["error"])
        self.assertEqual(observed, [(False, [path])])
        service.gateway.state = "present"
        self.assertIsNone(boundary.prepare(service, sid))
        self.assertEqual(boundary._outcome(service, review["id"])["status"], "complete")
        self.assertEqual(observed, [(False, [path])] * 2)
        self.assertEqual(conversation(service, sid, response_step_id=self.step)["items"], [])

    def test_legacy_files_are_not_external_answers_and_one_returning_copy_suffices(self):
        from aros_research.spirit import boundary

        service, sid = self.service, self.sid
        saved = {"source_run_id": self.run, "artifacts": [{"path": name} for name in ("a.csv", "b.csv")],
                 "files": [{"path": name, "mode": "current"} for name in ("a.csv", "b.csv")]}
        checkpoint = json.loads(service.store.require("research_steps", self.step)["checkpoint"])
        with service.store.transaction(sid):
            service.db.execute("UPDATE research_steps SET checkpoint=:saved WHERE id=:step",
                               {"saved": json.dumps({**checkpoint, "outputs": saved}), "step": self.step})
        review = self._closing_run()

        class Host:
            present = set()

            def observe_files(self, paths):
                return {"items": [{"path": p, "state": "present" if p in self.present else "missing"} for p in paths]}

        service.gateway = Host()
        self._consume_review(review, {"Method": "Spirit-Response", "understanding": "The scan finished.",
                                      "handoff": {"state": "End", "delivery": "fulfilled"}})
        self.assertEqual(boundary._outcome(service, review["id"])["status"], "protocol_correction")
        service.gateway.present.add("b.csv")
        self.assertIsNone(boundary.prepare(service, sid))
        self.assertEqual(boundary._outcome(service, review["id"])["status"], "complete")

    def test_missing_attachment_keeps_the_whole_reply_for_correction(self):
        from aros_research.spirit import boundary

        service, sid = self.service, self.sid
        review = self._delivery_after_research(scheduled=True)
        observations = []

        class Host:
            def observe_files(self, paths):
                observations.append((service.db.in_transaction, paths))
                return {"items": [{"path": p, "state": "missing" if p.endswith("old.csv") else "present"}
                                  for p in paths]}

        service.gateway = Host()
        report = {"uri": f"workspace:///Sessions/{sid}/deliverables/report.md"}
        archive = {"uri": "https://example.org/archive/81"}
        response = {"Method": "Spirit-Response", "understanding": "Comparison complete.",
                    "handoff": {"state": "End"}, "message": "Both files are attached."}
        self._consume_review(review, {**response, "artifacts": [report, archive, {"path": "old.csv"}]})
        self.assertEqual(boundary._outcome(service, review["id"])["status"], "protocol_correction")
        self.assertEqual(conversation(service, sid, response_step_id=self.step)["items"], [])
        self.assertEqual(observations, [(False, [f"Sessions/{sid}/deliverables/report.md",
                                                f"Sessions/{sid}/workspace/old.csv"])])
        retry = boundary.prepare(service, sid)
        self.assertIn("artifacts[2]", retry["spec"])
        self._consume_review(retry, {**response, "artifacts": [report, archive, {"path": "new.csv"}]})
        row, = conversation(service, sid, response_step_id=self.step)["items"]
        self.assertEqual([f["artifact_index"] for f in row["outputs"]["files"]], [0, 2])
        self.assertEqual(row["outputs"]["files"][1]["path"], f"Sessions/{sid}/workspace/new.csv")
        self.assertEqual(service.snapshot(sid)["loop_status"], "completed")

    def test_late_file_can_complete_the_saved_reply_without_another_model_call(self):
        from aros_research.spirit import boundary

        class Host:
            state = "missing"

            def observe_files(self, paths):
                return {"items": [{"path": p, "state": self.state} for p in paths]}

        review = self._closing_run()
        self.service.gateway = Host()
        self._consume_review(review, {"Method": "Spirit-Response", "understanding": "The export finished.",
            "handoff": {"state": "End", "delivery": "fulfilled"}, "artifacts": [{"path": "fit.csv"}]})
        self.assertEqual(boundary._outcome(self.service, review["id"])["status"], "protocol_correction")
        self.service.gateway.state = "present"
        self.assertIsNone(boundary.prepare(self.service, self.sid))
        self.assertEqual(boundary._outcome(self.service, review["id"])["status"], "complete")
        row, = conversation(self.service, self.sid, response_step_id=self.step)["items"]
        self.assertEqual(row["source_run_id"], review["id"])

    def test_unbound_workspace_uri_cannot_stand_in_for_an_external_reference(self):
        from aros_research.spirit import boundary

        review = self._closing_run()
        response = {"Method": "Spirit-Response", "understanding": "Exported.",
                    "handoff": {"state": "End", "delivery": "fulfilled"}}
        self._consume_review(review, {**response, "artifacts": [{"uri": "workspace:///bad%FF.csv"}]})
        self.assertEqual(boundary._outcome(self.service, review["id"])["status"], "protocol_correction")
        retry = boundary.prepare(self.service, self.sid)
        self._consume_review(retry, {**response, "artifacts": [{"note": "Instrument archive, run 12."}]})
        self.assertEqual(self.service.snapshot(self.sid)["loop_status"], "completed")

    def test_unbound_relative_files_cannot_fulfil_direct_or_inherited_delivery(self):
        from aros_research.spirit import boundary

        review = self._closing_run()
        service, sid = self.service, self.sid
        core = service.store.require("research_runs", self.run)
        saved = outputs.authored(core, {"artifacts": [{"path": "..", "path_relative_to": "workspace"},
                                                       {"path": "../../../../report.pdf"}]})
        with service.store.transaction(sid):
            service.db.execute("UPDATE research_steps SET trace_record=:record WHERE id=:step",
                               {"record": json.dumps({"outputs": saved}), "step": self.step})
        response = {"Method": "Spirit-Response", "understanding": "Exported.",
                    "handoff": {"state": "End", "delivery": "fulfilled"}}
        self._consume_review(review, response)
        self.assertEqual(boundary._outcome(service, review["id"])["status"], "protocol_correction")
        retry = boundary.prepare(service, sid)
        broken = [{"path": "../outside", "relative_to": "workspace"},
                  {"file": {"uri": "../../../../lost.csv", "relative_to": "working_directory"}},
                  {"uri": "../lost.csv", "relative_to": "workspace"},
                  {"file": {"path": "../broken.pdf"}}, {"uri": "../../../../lost.csv"},
                  {"path": r"C:\Lab\report.pdf"}]
        self._consume_review(retry, {**response, "artifacts": broken})
        outcome = boundary._outcome(service, retry["id"])
        self.assertEqual(outcome["status"], "protocol_correction")
        self.assertIn(", ".join(f"artifacts[{i}]" for i in range(len(broken))), outcome["error"])
        self.assertEqual(conversation(service, sid, response_step_id=self.step)["items"], [])
        retry = boundary.prepare(service, sid)
        external = {"uri": "https://example.org/archive/12", "relative_to": "workspace"}
        self._consume_review(retry, {**response, "artifacts": [external]})
        self.assertEqual(boundary._outcome(service, retry["id"])["status"], "complete")

    def test_cited_answer_rechecks_its_current_files_before_closing(self):
        from aros_research.spirit import boundary

        service, sid = self.service, self.sid
        core = service.store.require("research_runs", self.run)
        message = publish_active(service, core, "answer", "Fit β")
        path = f"Sessions/{sid}/deliverables/fit.csv"
        saved = outputs.authored(core, {"artifacts": [{"uri": "https://example.org/archive"},
                                                      {"uri": "workspace:///" + path}]})
        with service.store.transaction(sid):
            outputs.associate(service, message["id"], saved)
        review = self._closing_run()
        observed = []

        class Host:
            state = "missing"

            def observe_files(self, paths):
                observed.append(paths)
                return {"items": [{"path": p, "state": self.state} for p in paths]}

        service.gateway = Host()
        self._consume_review(review, {"Method": "Spirit-Response", "understanding": "Already published.",
            "handoff": {"state": "End", "delivery": "fulfilled"}, "published_message_id": 1})
        outcome = boundary._outcome(service, review["id"])
        self.assertEqual(outcome["status"], "protocol_correction")
        self.assertIn("artifacts[1]", outcome["error"])
        self.assertEqual(observed, [[path]])
        self.assertEqual(conversation(service, sid, response_step_id=self.step)["items"], [])
        service.gateway.state = "present"
        self.assertIsNone(boundary.prepare(service, sid))
        self.assertEqual(boundary._outcome(service, review["id"])["status"], "complete")
        row, = conversation(service, sid, response_step_id=self.step)["items"]
        self.assertEqual((row["id"], row["outputs"]), (message["id"], saved))

    def test_citing_older_files_keeps_snapshots_and_does_not_invent_indices(self):
        from aros_research.spirit.publication import delivery_file_error

        service = self.service
        core = service.store.require("research_runs", self.run)
        for mode in ("snapshot", "current"):
            message = publish_active(service, core, mode, mode)
            with service.store.transaction(self.sid):
                file = {"path": "fit.csv", "mode": mode}
                if mode == "snapshot":
                    file.update(snapshot_id="saved", snapshot_path="fit.csv")
                outputs.associate(service, message["id"], {"source_run_id": self.run, "files": [file]})
        review = self._closing_run()
        observed = []

        class Host:
            def observe_files(self, paths):
                observed.extend(paths)
                return {"items": [{"path": p, "state": "missing"} for p in paths]}

        service.gateway = Host()
        self.assertIsNone(delivery_file_error(service, review, {"published_message_id": 1}))
        self.assertEqual(observed, [])
        error = delivery_file_error(service, review, {"published_message_id": 2, "artifacts": []})
        self.assertIn("unavailable", error)
        self.assertNotIn("artifacts[", error)
        self.assertEqual(observed, ["fit.csv"])

    def test_repeated_file_declaration_keeps_the_delivered_snapshot_after_working_copy_removal(self):
        class Host:
            def observe_files(self, paths):
                raise AssertionError("A saved snapshot must not depend on the current workspace")

        service, sid = self.service, self.sid
        core = service.store.require("research_runs", self.run)
        message = publish_active(service, core, "answer", "Fit β")
        path = f"Sessions/{sid}/deliverables/fit.csv"
        artifacts = [{"uri": "workspace:///" + path}]
        saved = {"source_run_id": self.run, "artifacts": artifacts,
                 "files": [{"artifact_index": 0, "path": path, "mode": "snapshot",
                            "snapshot_id": "saved", "snapshot_path": "deliverables/fit.csv"}]}
        with service.store.transaction(sid):
            outputs.associate(service, message["id"], saved)
        review = self._closing_run()
        service.gateway = Host()
        self._consume_review(review, {"Method": "Spirit-Response", "understanding": "Already published.",
            "handoff": {"state": "End", "delivery": "fulfilled"},
            "published_message_id": message["id"], "artifacts": artifacts})
        row, = conversation(service, sid, response_step_id=self.step)["items"]
        self.assertEqual((row["id"], row["outputs"]), (message["id"], saved))

    def test_citation_alone_keeps_failed_snapshot_members_and_checks_only_current_files(self):
        from aros_research.spirit import boundary

        service, sid = self.service, self.sid
        message = publish_active(service, service.store.require("research_runs", self.run), "answer", "Fit β")
        saved = {"source_run_id": self.run,
                 "artifacts": [{"path": "old.csv"}, {"file": {"path": "Knowledge/current.csv"}}],
                 "file_errors": [{"artifact_index": 0, "path": f"Sessions/{sid}/workspace/old.csv",
                                  "snapshot_id": "original", "snapshot_path": "workspace/old.csv", "code": "missing"}],
                 "files": [{"artifact_index": 1, "mode": "current", "path": "Knowledge/current.csv"}]}
        with service.store.transaction(sid):
            outputs.associate(service, message["id"], saved)
        review = self._closing_run()
        paths = []

        class Host:
            def observe_files(self, requested):
                paths.extend(requested)
                return {"items": [{"path": path, "state": "missing"} for path in requested]}

        service.gateway = Host()
        self._consume_review(review, {"Method": "Spirit-Response", "understanding": "Already published.",
            "handoff": {"state": "End", "delivery": "fulfilled"}, "published_message_id": "1"})
        outcome = boundary._outcome(service, review["id"])
        self.assertEqual(outcome["status"], "protocol_correction")
        self.assertIn("artifacts[0], artifacts[1]", outcome["error"])
        self.assertIn("omit published_message_id", outcome["error"])
        self.assertEqual(paths, ["Knowledge/current.csv"])
        self.assertEqual(conversation(service, sid)["items"][-1]["outputs"], saved)

    def test_citing_a_hidden_snapshot_cannot_validate_it_with_the_working_copy(self):
        from aros_research.spirit import boundary

        service, sid = self.service, self.sid
        message = publish_active(service, service.store.require("research_runs", self.run), "answer", "Fit α")
        artifacts = [{"path": "fit.csv"}]
        saved = {"source_run_id": self.run, "artifacts": artifacts,
                 "files": [{"artifact_index": 0, "mode": "snapshot", "snapshot_id": "old",
                            "snapshot_path": "workspace/fit.csv", "path": f"Sessions/{sid}/workspace/fit.csv"}]}
        with service.store.transaction(sid):
            outputs.associate(service, message["id"], saved)
            checkpoint = json.loads(service.store.require("research_steps", self.step)["checkpoint"])
            checkpoint["workspace_capture"] = {"command_id": "step-files:earlier"}
            service.db.execute("UPDATE research_steps SET checkpoint=:value WHERE id=:id",
                               {"value": json.dumps(checkpoint), "id": self.step})
        review = self._closing_run()

        class Host:
            def observe_files(self, paths):
                raise AssertionError("A hidden snapshot does not refer to the current file")

        service.gateway = Host()
        self._consume_review(review, {"Method": "Spirit-Response", "understanding": "Already published.",
            "handoff": {"state": "End", "delivery": "fulfilled"},
            "published_message_id": message["id"], "artifacts": artifacts})
        self.assertEqual(boundary._outcome(service, review["id"])["status"], "protocol_correction")
        self.assertEqual(conversation(service, sid)["items"][-1]["outputs"]["files"], [])

    def test_pending_without_a_scheduled_phase_cannot_silently_end_the_loop(self):
        from aros_research.spirit.boundary import _outcome

        review = self._closing_run()
        self._finish(review, handoff={"state": "End", "delivery": "pending"}, artifacts=1)
        outcome = _outcome(self.service, review["id"])
        self.assertEqual(outcome["status"], "protocol_correction")
        self.assertIn("pending delivery", outcome["error"])

    def test_manual_loop_with_delivery_stage_does_not_imply_a_publication(self):
        review = self._delivery_after_research(scheduled=False)
        self._consume_review(review, {"Method": "Spirit-Response", "handoff": {"state": "End"},
                                      "understanding": "No additional deliverable."})
        self.assertEqual(self.service.snapshot(self.sid)["loop_status"], "completed")
        self.assertEqual(conversation(self.service, self.sid, response_step_id=self.step)["items"], [])

    def test_final_handoff_can_cite_a_core_answer_without_replacing_its_files(self):
        service, sid = self.service, self.sid
        core = service.store.require("research_runs", self.run)
        message = publish_active(service, core, "answer", "Fit β")
        with service.store.transaction(sid):
            outputs.associate(service, message["id"], {"source_run_id": self.run,
                "artifacts": [{"path": "fit.csv"}], "files": []})
        review = self._closing_run()
        publish_active(service, review, "note", "This is a separate note.")
        self.assertEqual(self._finish(review, published_message_id=1, artifacts=[]),
                         {"run_id": review["id"], "published_message_id": message["id"]})
        reply, = conversation(service, sid, response_step_id=self.step)["items"]
        self.assertEqual((reply["id"], reply["kind"], reply["source_run_id"]),
                         (message["id"], "communication", self.run))
        self.assertEqual(reply["outputs"]["source_run_id"], self.run)
        self.assertEqual(reply["outputs"]["artifacts"], [{"path": "fit.csv"}])

    def test_repeated_closing_text_reuses_only_the_same_spirit_publication(self):
        review = self._closing_run()
        message = publish_active(self.service, review, "answer", "Fit γ")
        self.assertEqual(self._finish(review, message="Fit γ"),
                         {"run_id": review["id"], "published_message_id": message["id"]})
        reply, = conversation(self.service, self.sid, response_step_id=self.step)["items"]
        self.assertEqual(reply["id"], message["id"])
        self.assertIsNone(reply["outputs"])

    def test_wrong_owner_cannot_turn_an_ordinary_update_into_a_closing_answer(self):
        review = self._closing_run()
        publish_active(self.service, review, "note", "An update.")
        with self.service.store.transaction(self.sid):
            other = self.service.store.message(self.sid, "SessionSpirit", [{"type": "text", "text": "Another update"}],
                                               step_id=self.step, source_run_id="parallel", source_tool_call_id="other")
        before = conversation(self.service, self.sid)["items"]
        self.assertIsNone(self._finish(review, published_message_id=other))
        from aros_research.spirit.boundary import _outcome
        self.assertEqual(_outcome(self.service, review["id"])["status"], "protocol_correction")
        self.assertEqual(conversation(self.service, self.sid, response_step_id=self.step)["items"], [])
        self.assertEqual(conversation(self.service, self.sid)["items"], before)

    def test_public_updates_are_available_without_files_or_a_closing_answer(self):
        service, sid, step = self.service, self.sid, self.step
        review = self._closing_run()

        def send(actor, run, text, **kwargs):
            with service.store.transaction(sid):
                return service.store.message(sid, actor, [{"type": "text", "text": text}],
                    source_run_id=run, source_tool_call_id="active-" + text, **kwargs)

        def update():
            return step_view(service, sid, step, view="record")["trace"]["last_communication"]

        first = send("Agent1", self.run, "Measured", step_id=step)
        self.assertEqual(update()["id"], first)
        last = send("SessionSpirit", review["id"], "Comparison", step_id=step)
        self._finish(review)
        send("SessionSpirit", "parallel", "Other task", step_id=step)
        send("SessionSpirit", review["id"], "Private", step_id=step, recipient="Agent2")
        send("SessionSpirit", review["id"], "Later question")
        self.assertEqual((update()["id"], update()["text"]), (last, "Comparison"))
        self.assertEqual(conversation(service, sid, response_step_id=step)["items"], [])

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

    def test_handoff_receipt_distinguishes_message_from_published_files(self):
        review = self._closing_run()

        def send():
            value = self.service.handle_active(
                self.sid, {"mode": "communication", "message": "[Fit](workspace:///fit.csv)"},
                actor=review["actor"], run_id=review["id"], tool_call_id="notice",
            )
            return json.loads(value["result"]["content"][0]["text"])

        receipt = send()
        self.assertEqual(send(), receipt)
        self.assertNotIn("final_response", receipt)
        self.assertIn("artifacts", receipt["instruction"])
        publication = self._finish(review, published_message_id=receipt["published_message_id"])
        row, = conversation(self.service, self.sid, response_step_id=self.step)["items"]
        self.assertEqual(publication["published_message_id"], row["id"])
        self.assertIsNone(row["outputs"])

    def test_nested_handoff_deliverables_and_string_artifacts_recover_into_closing_publication(self):
        from aros_research.spirit.boundary import prepare

        service, sid = self.service, self.sid
        uri = f"workspace:///Sessions/{sid}/deliverables/calibration.csv"
        review = self._closing_run({"Research-Relay": {"state": "End"}})

        response = {"Method": "Spirit-Response", "understanding": "The two wavelength estimates agree."}
        reply = {**response, "message": "The corrected peak is at 1528 nm.", "handoff": {"state": "End"}}
        for invalid, explanation in (
                ({**response, "handoff": {"state": "End", "deliverables": [uri]}}, "handoff.deliverables"),
                ({**reply, "artifacts": [uri]}, "reference objects")):
            self._consume_review(review, invalid)
            self.assertEqual(service.snapshot(sid)["status"], "running")
            self.assertEqual(conversation(service, sid, response_step_id=self.step)["items"], [])
            correction = prepare(service, sid)
            self.assertEqual(correction["parent_run_id"], review["id"])
            self.assertIn(explanation, json.dumps(json.loads(correction["spec"])["messages"]))
            review = correction

        self._consume_review(review, {**reply, "artifacts": [{"uri": uri}]})
        state = service.snapshot(sid)
        self.assertEqual(state["status"], "idle")
        self.assertEqual([(loop["stage"], loop["status"]) for loop in state["loops"]], [("research", "completed")])
        reply, = conversation(service, sid, response_step_id=self.step)["items"]
        self.assertEqual(reply["content"][0]["text"],
                         "The corrected peak is at 1528 nm.")
        file, = reply["outputs"]["files"]
        self.assertEqual((file["mode"], file["path"]), ("current", f"Sessions/{sid}/deliverables/calibration.csv"))
