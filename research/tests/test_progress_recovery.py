"""Progress and Copilot must agree on which observations to keep."""
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import Mock, patch

from aros_research import spectrum_sources, step_explanations
from aros_research.core.dispatch import admit_step, prepare_run
from aros_research.core.service import ResearchService
from aros_research.core.store import encode
from aros_research.database import connect
from aros_research.observers import copilot, runs
from aros_research.observers.recovery import _progress_reader_job
from aros_research.observers.lineage import lineage
from aros_research.progress import context, service as progress, sources, spectrum


class ProgressRecovery(TestCase):
    def setUp(self):
        root = Path(self.enterContext(TemporaryDirectory()))
        db = connect(root / "research.sqlite")
        self.addCleanup(db.close)
        self.service = ResearchService(db, None)
        self.sid = self.service.create_session("Check the residuals.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=str(root), model={"model": "fixture"}, sync_instruction_files=False)["id"]

    def _progress_admission(self):
        service = self.service
        job = progress.admit(service, self.sid)
        run = service.store.require("research_progress_jobs", job)["run_id"]
        service.gateway = gateway = Mock()
        gateway.pending_tools.return_value = []
        gateway.usage.return_value = {}
        gateway.create.side_effect = lambda spec, command: {
            "spec": spec, "status": "ready", "revision": 1, "last_event_seq": 1, "messages": []}
        return job, run, gateway

    def test_observer_progress_reader_does_not_load_the_landscape_receipt(self):
        service, sid = self.service, self.sid
        job, _run, _gateway = self._progress_admission()
        request = {"session_id": sid, "source_refs": {"observation": {"event_seq": 1}}}
        with service.store.transaction(sid):
            service.db.execute("""UPDATE research_progress_jobs
                SET request=:request,landscape=:landscape,error=:error WHERE id=:id""",
                {"id": job, "request": encode(request), "landscape": encode({"summary": "x" * 200000}),
                 "error": encode({"message": "old"})})
        row = _progress_reader_job(service, {"id": job, "session_id": sid})
        self.assertEqual(row["id"], job)
        self.assertEqual(json.loads(row["request"]), request)
        self.assertNotIn("landscape", row)
        self.assertNotIn("error", row)

    def test_review_enters_the_background_queue_while_an_older_page_drains(self):
        from contextlib import nullcontext
        from types import SimpleNamespace
        from aros_research.worker import ResearchWorker

        service, sid = self.service, self.sid
        service.start_loop(sid, include_snapshot=False)
        core = admit_step(service, sid, execution_allowed=True)
        step = service.store.require("research_steps", service.store.require("research_runs", core)["step_id"])
        with service.store.transaction(sid):
            run = prepare_run(service, service.context_state(sid), actor="SessionSpirit",
                              kind="spirit", step=step, messages=[])

        worker = ResearchWorker(SimpleNamespace(service=lambda **_: nullcontext(service)))
        self.addCleanup(worker.close)
        worker.discovered["progress"] = {("progress_admit", "other")}
        worker.paged_sources.add("progress")
        key = ("progress_admit", sid)

        def consume(service, run_id):
            service.db.execute("UPDATE research_runs SET consumed=1 WHERE id=:id", {"id": run_id})

        with patch("aros_research.core.execution_control.interrupted", return_value=False), \
                patch("aros_research.core.dispatch.collect_run", side_effect=consume):
            self.assertTrue(worker._advance_tools(run["id"]))
        self.assertIn(key, worker.requested)
        self.assertEqual(worker.discovery.requests().scopes[key]["user_id"], "u")

        # Re-enter through discovery during the first submission, then let
        # another review arrive while this observer is still running.
        calls = []

        def submit(service, job):
            calls.append(job)
            if len(calls) == 1:
                self.assertIn(("progress_job", job), progress.pending(service))
                worker._advance_progress("progress_job", job)

        with patch("aros_research.progress.advance", side_effect=submit):
            worker._advance_progress(*key)
            worker._advance_progress(*key)
            self.assertEqual(len(calls), 1)
            worker._advance_progress("progress_job", calls[0])
            self.assertEqual(calls, [calls[0], calls[0]])

    def test_first_explanation_rejoins_a_preview_without_promoting_failed_work(self):
        def item(seq, kind, attempted=False):
            return {"id": str(seq), "event_seq": seq, "kind": kind, "attempted": attempted}

        queue = [item(5, "human_message"), item(6, "spirit_record"), item(8, "spirit_record"),
                 item(1, "meta_trace", True), item(2, "meta_trace", True), item(3, "meta_trace", True)]
        targets = [
            {"source_id": "6", "source_ids": ["6", "2"], "previous_source_version": None},
            {"source_id": "8", "source_ids": ["8", "1"], "previous_source_version": "retained"},
        ]
        progress._join_previews(queue, targets)
        self.assertEqual([item["event_seq"] for item in queue], [5, 2, 6, 8, 1, 3])

    def test_progress_poll_skips_goal_text_while_an_update_is_active_or_paused(self):
        service, sid = self.service, self.sid
        job, _, _ = self._progress_admission()
        read = service.store.one

        def control_only(*args, **kwargs):
            row = read(*args, **kwargs)
            self.assertFalse({"original_goal", "goal"}.intersection(row or {}))
            return row

        with patch.object(service.store, "one", control_only):
            self.assertEqual(progress.admit(service, sid), job)
            self.assertIsNone(progress.admit(service, sid, new_only=True))
        service.pause(sid, include_snapshot=False)
        with patch.object(service.store, "one", control_only):
            self.assertIsNone(progress.admit(service, sid))

    def test_progress_admission_honors_pause_and_defers_live_runs(self):
        service = self.service
        job, run, gateway = self._progress_admission()
        service.pause(self.sid, include_snapshot=False)
        self.assertEqual(progress.advance(service, job)["state"], "running")
        gateway.create.assert_not_called()
        gateway.state.assert_not_called()
        gateway.control_domain.return_value = {"session_id": self.sid}
        service.resume(self.sid, expected_domain_revision=1, include_snapshot=False)
        gateway.state.return_value = {"run_id": run, "status": "running", "revision": 2}
        self.assertEqual(progress.advance(service, job)["state"], "running")
        gateway.create.assert_called_once()
        gateway.get.assert_not_called()
        gateway.usage.assert_not_called()

    def test_progress_collects_a_run_that_finished_while_admission_was_recorded(self):
        service, sid = self.service, self.sid
        job, run, gateway = self._progress_admission()

        def finished(run_id):
            saved = service.store.one("SELECT status FROM research_observer_runs WHERE run_id=:run", {"run": run_id})
            self.assertEqual(saved["status"], "ready")
            return {"run_id": run_id, "status": "completed", "revision": 6}

        gateway.state.side_effect = finished
        gateway.get.return_value = {
            "spec": {"run_id": run, "domain": {"kind": "observer", "session_id": sid}, "model": {"model": "fixture"}},
            "status": "completed", "revision": 6, "last_event_seq": 12, "messages": [],
            "result": {"content": [{"type": "text", "text": encode({
                "summary": "Check the residuals.", "focus": "", "phases": [], "next": []})}]}}
        published = progress.advance(service, job)
        self.assertEqual((published["state"], published["run_id"]), ("published", run))
        self.assertEqual(progress.advance(service, job), published)
        gateway.create.assert_called_once()
        gateway.get.assert_called_once_with(run)
        gateway.usage.assert_called_once_with(run)

        # Refresh describes the published result even if the next study has a new goal.
        service.gateway = None
        service.revise_goal(sid, "Check the noise floor.", reason="New data", expected_revision=1)
        refreshed = progress.refresh(service, sid, command_id="refresh")
        self.assertEqual(progress.refresh(service, sid, command_id="again"), refreshed)
        saved = service.store.require("research_progress_jobs", refreshed)
        self.assertEqual(json.loads(saved["request"])["goal"]["revision"], 1)

    def test_progress_keeps_the_publication_and_shows_a_live_wait_after_clock_rollback(self):
        service, sid = self.service, self.sid
        active = progress.admit(service, sid)
        run = service.store.require("research_progress_jobs", active)["run_id"]
        with service.store.transaction(sid):
            service.db.execute("""INSERT INTO research_observer_runs
                (run_id,session_id,role,owner_id,spec,status,created_at)
                VALUES('previous-run',:sid,'progress','previous','{}','completed','2099-01-01')""", {"sid": sid})
            service.db.execute("""INSERT INTO research_progress_jobs
                (id,session_id,base_revision,run_id,from_event,through_event,request,state,landscape,created_at)
                VALUES('previous',:sid,0,'previous-run',0,1,'{}','published',:landscape,'2099-01-01')""",
                {"sid": sid, "landscape": encode({"summary": "Earlier result", "phases": [], "sources": []})})
            service.db.execute("""UPDATE research_progress_state SET published_job_id='previous',revision=1
                WHERE session_id=:sid""", {"sid": sid})
            service.db.execute("""UPDATE research_observer_runs SET status='waiting',snapshot=:snapshot
                WHERE run_id=:run""", {"run": run, "snapshot": encode({"waiting_reason": "model_recovery"})})
            service.store.event(sid, "progress_updated", {"job_id": active})

        panel = progress.view(service, sid)
        self.assertEqual(panel["record"]["landscape"]["summary"], "Earlier result")
        self.assertEqual(panel["update"], {"run_id": run, "state": "waiting",
                                          "waiting_reason": "model_recovery", "error": None})
        self.assertEqual(panel["cursor"], str(service.store.event_cursor(sid)))

        failure = {"status": "failed", "error": {"code": "failed", "message": "Retry failed"}}
        with patch.object(runs, "advance", return_value=failure):
            self.assertEqual(progress.advance(service, active)["state"], "failed")
        after = progress.view(service, sid)
        self.assertEqual(after["record"], panel["record"])
        self.assertEqual(after["update"]["run_id"], run)
        self.assertEqual(after["update"]["state"], "failed")
        with service.store.transaction(sid):
            self.assertEqual(progress._refresh_target(service, sid, "retry")[2]["id"], active)

    def test_running_observer_advances_the_trace_only_when_new_events_arrive(self):
        service = self.service
        service.gateway = gateway = Mock()
        with service.store.transaction(self.sid):
            run_id = runs.create(service, self.sid, role="progress", owner_id="tracer", messages=[], model={"model": "test"})
        state = {"run_id": run_id, "revision": 3, "status": "running", "last_event_seq": 4,
                 "active_attempt_id": "request", "domain": {"kind": "observer", "session_id": self.sid}}
        gateway.state.return_value = state
        gateway.create.return_value = gateway.get.return_value = {
            "spec": {"run_id": run_id, "domain": state["domain"], "model": {"model": "test"}},
            "status": "running", "revision": 3, "last_event_seq": 4, "messages": []}
        gateway.pending_tools.return_value = []
        first = runs.advance(service, run_id, {})
        with patch.object(service.store, "transaction", wraps=service.store.transaction) as transaction:
            self.assertEqual(runs.advance(service, run_id, {}), first)
            transaction.assert_not_called()
        state["last_event_seq"] = 8
        self.assertEqual(runs.advance(service, run_id, {}), first)
        gateway.get.assert_not_called()
        trace = service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id",
                                  {"id": f"trace-native:{self.sid}:{run_id}"})
        self.assertEqual(json.loads(trace["payload"])["through_event"], 8)

        gateway.pending_tools.return_value = [{"tool_call_id": "read-1"}]
        gateway.get.side_effect = TimeoutError("Read interrupted")
        with self.assertRaises(TimeoutError):
            runs.advance(service, run_id, {})
        gateway.get.assert_called_once_with(run_id)

    def test_superseded_review_cannot_hide_its_replacement(self):
        service, sid = self.service, self.sid
        service.start_loop(sid, include_snapshot=False)
        run = admit_step(service, sid, execution_allowed=True)
        step_id = service.store.require("research_runs", run)["step_id"]
        step = service.store.require("research_steps", step_id)
        with service.store.transaction(sid):
            def review(parent, status, created):
                row = prepare_run(service, service.context_state(sid), actor="SessionSpirit", kind="spirit",
                                  parent=parent, step=step, messages=[])
                service.db.execute("""UPDATE research_runs SET status=:status,created_at=:at,consumed=1
                    WHERE id=:run""", {"status": status, "at": created, "run": row["id"]})
                return row["id"]

            original = review(None, "failed", "2026-01-02T00:00:00Z")
            current = review(original, "completed", "2026-01-01T00:00:00Z")
        self.assertTrue(spectrum_sources.Ownership(service, sid).complete(step_id))
        self.assertEqual(lineage(service, sid)["steps"][0]["guidance"]["run_id"], current)

    def test_narrow_rewrite_keeps_the_latest_correction_and_every_source(self):
        notes = "Calibration run. " * 160
        change = notes + "Do not subtract the reference. Use 0.33 s instead of 1 s." + notes
        records = [("human_message", 9, change), ("spirit_record", 12, notes * 4),
                   ("human_message", 2, "Early estimate. " * 420)]
        originals = {str(seq): {"id": str(seq), "kind": kind, "text": text, "event_seq": seq, "ref": {}}
                     for kind, seq, text in records}
        session_goal = {"text": "Measure drift."}
        request = {"session_id": self.sid, "previous": None, "explanations_only": True,
                   "goal": {"revision": 1, "original": session_goal, "current": session_goal},
                   "step_explanations": [{"ordinal": 0, "source_id": "9", "source_ids": list(originals),
                                          "languages": ["en"]}],
                   "fresh": [sources.queue_item(item) for item in originals.values()]}
        self.assertNotIn("0.33", request["fresh"][0]["text"])
        sample = {**request, "fresh": [{**originals["9"], "excerpt": False},
            *({**item, "text": notes[:110], "excerpt": True} for item in request["fresh"][1:])]}
        tools = [{"name": "research_read"}]
        limit = context.text_size(encode(context.messages_for(sample))) + context.text_size(encode(tools))
        messages = context.rewrite_messages(request, tools, originals, {}, trace_capacity=limit)
        wire = json.loads(next(m["content"][0]["text"] for m in messages if m["message_id"] == "progress-update"))
        self.assertEqual(wire["fresh"][0]["text"], change)
        self.assertTrue(all(item["text"] for item in wire["fresh"]))
        self.assertEqual(request["source_refs"], sample["source_refs"])
        self.assertLessEqual(context.text_size(encode(messages)) + context.text_size(encode(tools)), limit)

    def test_recovery_keeps_the_issued_source_number_without_expanding_an_oversized_correction(self):
        from aros_research.progress.tools import RESEARCH_READ, research_read

        service, sid = self.service, self.sid
        after = service.store.event_cursor(sid)
        change = "Do not subtract the reference."
        correction = "Baseline. " * 5000 + change + " Reading." * 5000
        service.message(sid, correction)
        items = sources.collect(service, sid, after, include_native=False)["items"]
        tools = [RESEARCH_READ]
        capacity = 10_000
        request, messages, _ = context.prepare({"id": sid, "original_goal": "Measure drift."},
            {"goal": "Measure drift.", "revision": 1}, None, items, tools=tools, trace_capacity=capacity,
            read_record=lambda item: sources.record_text(service, sid, item))
        update = next(m for m in messages if m["message_id"] == "progress-update")
        sent, = json.loads(update["content"][0]["text"])["fresh"]
        self.assertTrue(sent["excerpt"])
        self.assertNotIn(change, sent["text"])
        service.message(sid, "A later observation.")
        snapshot = {"spec": {"domain": {"session_id": sid}, "tools": tools,
                             "model": {"context_window": capacity + 2048, "max_output_tokens": 2048}},
                    "messages": messages}
        retained = context.retained_update(service, snapshot)
        row, = json.loads(retained["content"][0]["text"])["fresh"]
        self.assertEqual(row["id"], sent["id"])
        self.assertTrue(row["excerpt"])
        self.assertLessEqual(len(row["text"]), len(sent["text"]))
        # Earlier Tracer versions used a single ellipsis at a different cut.
        wire = json.loads(update["content"][0]["text"])
        wire["fresh"][0]["text"] = correction[:53] + "…" + correction[-53:]
        old = context.text_message("progress-update", "user", encode(wire))
        restored = context.retained_update(service, {**snapshot, "messages": [old]})
        legacy, = json.loads(restored["content"][0]["text"])["fresh"]
        self.assertEqual((legacy["id"], legacy["text"]), (sent["id"], wire["fresh"][0]["text"]))
        self.assertEqual(legacy["source_characters"], len(correction))
        self.assertLess(context.text_size(encode([retained if m is update else m for m in messages])) +
                        context.text_size(encode(tools)), capacity)
        # The selected fallback has a smaller input window. Include the final read
        # and the archive directory in the same request as the correction.
        from aros_research.context.measurement import measure
        spec = snapshot["spec"]
        spec["fallback_models"] = [{"context_window": 9000, "max_output_tokens": 2000}]
        spec["finalization"] = {"context_reserve_tokens": 1200}
        selected = {**snapshot, "model_index": 1, "messages": [retained if m is update else m for m in messages]}
        selected["messages"].append(context.text_message("directory", "user", "Previous material. " * 50))

        def count():
            return measure({"messages": selected["messages"], "tools": tools})

        fitted = context.fit_retained({"progress-update": retained}, selected, 7000, count)
        self.assertEqual(fitted, count())
        self.assertLess(fitted["tokens"], 7000 - 1200)
        kept, = json.loads(retained["content"][0]["text"])["fresh"]
        self.assertEqual(kept["id"], sent["id"])
        self.assertEqual(kept["source_characters"], len(correction))
        read = research_read(service, {"session_id": sid, "request": encode(request)})
        reply = read(selected, {"name": "research_read", "tool_call_id": "recover",
            "arguments": {"action": "source", "source_id": kept["id"], "query": change, "limit": 90}})
        self.assertIn(change, json.loads(reply["content"][0]["text"])["text"])

    def pages(self, *, correcting=False):
        service, sid = self.service, self.sid
        target = {"source_id": "observation", "ordinal": 0, "step_id": None, "languages": ["en", "de"]}
        request = {"step_explanations": [target]}
        rewrite = {"targets": [{"step_id": None, "language": "de"}], "source_run_id": "prior"}
        with service.store.transaction(sid):
            run = runs.create(service, sid, role="progress", owner_id="overview", messages=[],
                              budget={"max_total_tokens": 7001}, checkpoint={"summary_rewrite": rewrite} if correcting else {})
            params = {"session": sid, "run": run, "request": json.dumps(request),
                      "state": "running" if correcting else "published",
                      "en": "running" if correcting else "available", "text": "" if correcting else "Residual",
                      "de": "running" if correcting else "failed"}
            service.db.execute("""INSERT INTO research_step_explanation_sources
                (version,session_id,source_run_id,committed_at,payload,created_at)
                VALUES('original',:session,:run,'t','{}','t')""", params)
            service.db.execute("""INSERT INTO research_progress_jobs
                (id,session_id,base_revision,run_id,from_event,through_event,request,state,created_at)
                VALUES('overview',:session,0,:run,0,1,:request,:state,'t')""", params)
            service.db.execute("""INSERT INTO research_step_explanation_jobs
                (id,session_id,language,source_version,config_revision,progress_job_id,state,text,created_at)
                VALUES('a',:session,'en','original',1,'overview',:en,:text,'t'),
                      ('b',:session,'de','original',1,'overview',:de,'','t')""", params)
        return run, request, target

    def test_page_and_retry_selection_leave_the_frozen_source_for_explicit_reads(self):
        service, sid = self.service, self.sid
        self.pages()
        read = service.store.one

        def summary(*args, **kwargs):
            row = read(*args, **kwargs)
            self.assertFalse({"original_goal", "payload", "checkpoint"}.intersection(row or {}))
            return row

        with patch.object(service.store, "one", summary):
            self.assertEqual(step_explanations.read(service, sid, "initial", language="en")["items"][0]["text"],
                             "Residual")
            self.assertEqual(spectrum._missing(service, sid, [None], explicit=True),
                             {"overview": {(None, "de"): "original"}})
        self.assertEqual(step_explanations.read_source(service, sid, "initial", "original"), {})

    def test_page_retry_and_last_good_text_use_request_order_after_clock_rollback(self):
        service, sid = self.service, self.sid
        first, _, target = self.pages()
        batch = {"explanations_only": True, "step_explanations": [{**target, "source_version": "original"}]}
        with service.store.transaction(sid):
            for page in ("a", "b"):
                service.store.event(sid, "step_explanation_requested", {"job_id": page, "run_id": first})

        def publish(owner, stamp, texts, *, rewrite=False):
            with service.store.transaction(sid), patch.object(step_explanations, "now", return_value=stamp):
                run = runs.create(service, sid, role="progress", owner_id=owner, messages=[])
                job = {"id": owner, "session_id": sid, "run_id": run, "state": "published",
                       "request": encode(batch), "created_at": stamp}
                service.db.execute("""INSERT INTO research_progress_jobs
                    (id,session_id,base_revision,run_id,from_event,through_event,request,state,created_at)
                    VALUES(:id,:session_id,0,:run_id,0,1,:request,:state,:created_at)""", job)
                step_explanations.attach_progress(service, job)
                if rewrite:
                    job["run_id"] = runs.create(service, sid, role="progress", owner_id=owner, messages=[],
                        checkpoint={"summary_rewrite": {"source_run_id": run}})
                    service.db.execute("UPDATE research_progress_jobs SET run_id=:run_id WHERE id=:id", job)
                return job, step_explanations.finish_progress(service, job, texts)

        prior, _ = publish("prior", "b", {(None, "de"): "Neu"})
        latest, failed = publish("latest", "a", {(None, "de"): "Aktuell"})
        self.assertEqual(failed, ["observation"])
        self.assertEqual(spectrum.retry_targets(service, prior, batch), [])
        targets = spectrum.retry_targets(service, latest, batch)
        self.assertEqual(targets, [{**target, "source_version": "original", "languages": ["en"]}])
        items = step_explanations.read(service, sid, "initial")["items"]
        self.assertEqual([(item["language"], item["status"], item["text"]) for item in items],
                         [("de", "available", "Aktuell"), ("en", "failed", ""), ("en", "available", "Residual")])
        self.assertEqual(items[1]["run_id"], latest["run_id"])
        self.assertEqual(len(step_explanations.read(service, sid, "initial", source_version="original")["items"]), 6)
        _, failed = publish("corrected", "0", {(None, "en"): "Revised", (None, "de"): "Korrigiert"}, rewrite=True)
        self.assertEqual(failed, [])
        self.assertEqual(spectrum.retry_targets(service, latest, batch), [])
        self.assertEqual([p["text"] for p in spectrum_sources.previous_texts(service, sid, None)],
                         ["Korrigiert", "Revised"])

    def test_refresh_only_resumes_the_language_still_under_correction(self):
        service, sid = self.service, self.sid
        run, _, _ = self.pages(correcting=True)
        snapshot = {"status": "waiting", "waiting_reason": "provider_unavailable", "revision": 12}
        with service.store.transaction(sid):
            service.db.execute("""UPDATE research_observer_runs SET status='waiting',snapshot=:snapshot
                WHERE run_id=:run""", {"run": run, "snapshot": json.dumps(snapshot)})

        def pending():
            row = service.store.one("SELECT checkpoint FROM research_observer_runs WHERE run_id=:run", {"run": run})
            return json.loads(row["checkpoint"]).get("progress_model_update")

        self.assertEqual(spectrum.refresh(service, sid, "initial", language="en", command_id="done")["id"], "a")
        self.assertIsNone(pending())
        retry = spectrum.refresh(service, sid, "initial", language="de", command_id="resume")
        self.assertEqual((retry["id"], retry["run_id"]), ("b", run))
        plan = pending()
        self.assertIsNotNone(plan)
        self.assertEqual((plan["expected_revision"], plan["refresh_command_id"]), (12, "resume"))
        self.assertEqual(plan["model"]["max_output_tokens"], 7001)
        for key in ("resume", "another"):
            self.assertEqual(spectrum.refresh(service, sid, "initial", language="de", command_id=key)["id"], "b")
            self.assertEqual(pending(), plan)
        with self.assertRaises(ValueError):
            spectrum.refresh(service, sid, "initial", language="en", command_id="resume")

    def test_repair_only_pending_languages_and_keep_original_selection(self):
        service, sid = self.service, self.sid
        run, request, target = self.pages()
        missing = spectrum._missing(service, sid, [None], explicit=True)
        pages = spectrum.retry_targets(service, {"session_id": sid, "id": "overview"}, request, missing=missing)
        self.assertEqual(pages, [{**target, "source_version": "original", "languages": ["de"]}])
        ref = {"kind": "run", "run_id": run}
        selected, = copilot._pointed(service, sid, [ref], ".")
        self.assertEqual(selected["record"]["step_explanations"],
                         [{"ordinal": 0, "language": "en", "text": "Residual"}])
        with self.assertRaises(copilot.MissingReference):
            copilot._pointed(service, "other-session", [ref], ".")
        self.assertTrue(context.automatic({"explanations_only": True, "follow_session_control": True}))
        self.assertFalse(context.automatic({"explanations_only": True}))

    def test_initial_naming_ignores_clock_rollback_and_deferred_queue_skips_telemetry_wakeups(self):
        service, sid = self.service, self.sid
        service.start_loop(sid, include_snapshot=False)
        with patch.object(progress, "now", return_value="2027-01-02T12:00:00+00:00"):
            first = progress.admit(service, sid)
            first_job = service.store.require("research_progress_jobs", first)
            self.assertTrue(json.loads(first_job["request"]).get("name_session"))
            with patch.object(runs, "advance", return_value={"status": "failed", "error": {"message": "first failed"}}):
                self.assertEqual(progress.advance(service, first)["state"], "failed")
        with service.store.transaction(sid):
            skew_run = runs.create(service, sid, role="progress", owner_id="skew-page", messages=[])
            service.db.execute("""INSERT INTO research_progress_jobs
                (id,session_id,base_revision,run_id,from_event,through_event,request,state,created_at)
                VALUES('skew-page',:sid,0,:run,1,1,:req,'failed','2020-01-01T00:00:00+00:00')""",
                {"sid": sid, "run": skew_run, "req": encode({"explanations_only": True})})
            service.store.event(sid, "progress_requested", {"job_id": "skew-page", "run_id": skew_run})
        self.assertTrue(progress._name_session(service, sid, []))

        with service.store.transaction(sid):
            cursor = service.store.event_cursor(sid)
            service.db.execute("""UPDATE research_progress_state
                SET active_job_id=NULL,scanned_event=:cursor,pending_sources=:sources,pending_since=NULL
                WHERE session_id=:sid""",
                {"sid": sid, "cursor": cursor, "sources": encode([{"id": "deferred-1", "attempted": True, "event_seq": cursor}])})
            for noisy in ("trace_exported", "run_observed", "run_prepared", "run_statistics_updated", "progress_updated"):
                service.store.event(sid, noisy, {})
        self.assertNotIn(("progress_admit", sid), progress.pending(service))
        with service.store.transaction(sid):
            service.store.event(sid, "models_updated", {"actor": "Progress", "revision": 2})
        self.assertIn(("progress_admit", sid), progress.pending(service))

        with service.store.transaction(sid):
            service.db.execute("""DELETE FROM research_events
                WHERE session_id=:sid AND kind='progress_requested'""", {"sid": sid})
        self.assertFalse(progress._name_session(service, sid, []))
