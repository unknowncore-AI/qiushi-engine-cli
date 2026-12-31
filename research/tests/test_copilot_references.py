import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import Mock, patch

from aros_research import trace_files
from aros_research.context.native_source import read_source
from aros_research.continuation import ContinuationService
from aros_research.core.models import configure
from aros_research.core.service import ResearchService
from aros_research.database import connect, transaction
from aros_research.human_identity import human_request
from aros_research.observers import copilot, runs
from aros_research.observers.models import recover_selection
from aros_research.observers.tools import messages


class CopilotUpdateTests(TestCase):
    def test_only_recent_visible_records_are_copied_and_excerpts_keep_their_source(self):
        prefix = [copilot.text_message(str(index), "user", f"reading {index}") for index in range(20)]
        prefix.append(copilot.text_message("long", "assistant", "trace " * 800))
        runtime = copilot.text_message("notice", "user", "runtime notice")
        runtime["provider_extensions"] = {"aros": {"observation": "run_finalization"}}
        prefix.extend([runtime, copilot.text_message("system", "system", "private")])
        with patch.object(copilot, "project", wraps=copilot.project) as project:
            update = copilot._main_update(None, {"run_id": "r"}, {"revision": 3}, prefix, "side")
        source = project.call_args.args[0]["messages"]
        self.assertEqual([m["message_id"] for m in source], ["15", "16", "17", "18", "19", "long"])
        body = json.loads(update["content"][0]["text"].split("\n", 1)[1])
        self.assertEqual(body["omitted_messages"], 16)
        self.assertEqual(body["records"][0]["content"], prefix[15]["content"])
        self.assertTrue(body["records"][-1]["excerpt"])
        self.assertEqual(body["records"][-1]["read"]["ref"]["message_id"], "long")


class CopilotReferenceTests(TestCase):
    def setUp(self):
        root = Path(self.enterContext(TemporaryDirectory()))
        self.path = root / "state.sqlite"
        self.gateway = Mock()
        self.gateway.usage.return_value = {}
        self.service = self.open()
        self.sid = self.service.create_session("Compare readings.", workspace_root=str(root),
            model={"model": "local"}, scope={"user_id": "owner", "workspace_id": "lab"},
            sync_instruction_files=False)["id"]

    def open(self):
        db = connect(self.path)
        self.addCleanup(db.close)
        return ResearchService(db, self.gateway)

    def test_only_a_missing_copilot_model_command_needs_a_writer(self):
        service = self.service
        model = {"base_url": "http://localhost", "model": "updated"}
        configure(service, self.sid, model=model, apply_to_waiting=False, command_id="choice")
        with service.store.transaction(self.sid):
            current = runs.create(service, self.sid, role="copilot", owner_id="current", messages=[])
            legacy = runs.create(service, self.sid, role="copilot", owner_id="legacy",
                                 messages=[], model={"model": "local"})
        with patch.object(service.store, "transaction", wraps=service.store.transaction) as writer:
            recover_selection(service, current)
            writer.assert_not_called()
            recover_selection(service, legacy)
            recover_selection(service, legacy)
            writer.assert_called_once_with(self.sid)
        command, = service.store.all("SELECT command_id FROM research_outbox WHERE operation='model'")
        self.assertEqual(command["command_id"], "choice:" + legacy)
        configure(service, self.sid, model={**model, "model": "next"},
                  apply_to_waiting=False, command_id="future")
        with patch.object(service.store, "transaction", wraps=service.store.transaction) as writer:
            recover_selection(service, current)
            writer.assert_not_called()

    def test_copilot_confirms_only_a_requested_command_in_the_viewers_page(self):
        service = self.service
        with human_request("alice"):
            copilot.ask(service, self.sid, "Which sample?", command_id="asked")
            self.assertNotIn("confirmed_command_id", copilot.conversation(service, self.sid))
            page = copilot.conversation(service, self.sid, confirm="asked")
            self.assertEqual(page["confirmed_command_id"], "asked")
            self.assertNotIn("confirmed_command_id", copilot.conversation(service, self.sid, limit=1, confirm="asked"))
            with human_request("bob"):
                copilot.ask(service, self.sid, "Which sample?", command_id="other")
                self.assertNotIn("confirmed_command_id", copilot.conversation(service, self.sid, confirm="asked"))

    def test_sqlite_replays_a_question_with_a_literal_escape_and_an_embedded_null(self):
        text = "温度\\u0000和温度\0分别读取"
        saved = copilot.ask(self.service, self.sid, text, command_id="compare")
        self.assertEqual(saved["question"]["content"], text)
        self.assertEqual(copilot.ask(self.open(), self.sid, text, command_id="compare"), saved)

    def test_existing_capacity_wait_keeps_the_answer_and_explains_the_active_window(self):
        ask = copilot.ask(self.service, self.sid, "Compare the fits.", command_id="compare")
        answer_id = ask["answer"]["id"]
        state = {"status": "waiting", "waiting_reason": "context_limit",
                 "spec": {"model": {"context_window": 8192, "max_output_tokens": 2048}},
                 "context_recovery": {"status": "needs_capacity", "error": "No remaining source cut."}}
        with patch.object(copilot.runs, "advance", return_value=state):
            answer = copilot.advance(self.service, answer_id)
            self.assertEqual(answer["state"], "running")
            self.assertIn("6144", answer["error"]["message"])
            self.assertIn("No remaining source cut.", answer["error"]["message"])
            state.update(status="paused", waiting_reason="human_pause")
            paused = copilot.advance(self.open(), answer_id)
            self.assertEqual(paused["run_id"], answer["run_id"])
            self.assertNotIn("6144", paused["error"]["message"])

    def test_personal_copilot_stays_out_of_session_files_after_restart_and_rebuild(self):
        self.gateway.create.side_effect = lambda spec, command: {
            "spec": spec, "status": "completed", "revision": 1, "last_event_seq": 3,
            "messages": spec["messages"], "result": {"content": [{"type": "text", "text": "Private note"}]}}
        with human_request("operator"):
            asked = copilot.ask(self.service, self.sid, "Check the calibration.", command_id="personal")
        # A worker advances the answer outside the human's request.
        answer = copilot.advance(self.service, asked["answer"]["id"])
        self.assertEqual(answer["state"], "complete")
        service = self.open()
        run = answer["run_id"]
        command = f"trace-native:{self.sid}:{run}"
        self.assertIsNone(trace_files.advance(service, command))
        history = trace_files.enqueue_session_history(service, self.sid, "rebuild")
        self.assertEqual(trace_files.advance(service, history)["state"], "done")
        self.assertIsNone(trace_files.advance(service, command))

        # A previous installation may already have queued the file.
        with service.store.transaction(self.sid):
            service.store.enqueue(self.sid, None, "trace_export", {
                "native_run_id": run, "source_session_id": self.sid, "target_session_id": self.sid,
                "actor": "Copilot", "through_event": 3, "run_ordinal": 1}, command)
        self.assertEqual(trace_files.advance(service, command)["state"], "done")
        self.gateway.events.assert_not_called()
        self.gateway.write_text.assert_not_called()
        with human_request("visitor"):
            self.assertEqual(copilot.conversation(service, self.sid)["items"], [])
        with human_request("operator"):
            self.assertEqual(copilot.conversation(service, self.sid)["items"][-1]["content"], "Private note")

    def test_copilot_page_counts_all_my_answers_without_loading_progress_usage(self):
        service = self.service
        for i, user in enumerate(("alice", "bob", "alice", None)):
            with human_request(user):
                answer = copilot.ask(service, self.sid, "Check units", command_id=f"ask-{i}")["answer"]["id"]
            with service.store.transaction(self.sid):
                run = runs.create(service, self.sid, role="copilot", owner_id=answer, messages=[])
                service.db.execute("""UPDATE research_observer_copilot_messages SET state='complete',run_id=:run
                    WHERE id=:answer""", {"run": run, "answer": answer})
                service.db.execute("UPDATE research_observer_runs SET usage=:usage WHERE run_id=:run",
                    {"usage": json.dumps({"known_input_tokens": i + 1, "known_output_tokens": 7,
                                          "unknown_attempt_ids": [run] if i == 2 else []}), "run": run})
        with service.store.transaction(self.sid):
            progress = runs.create(service, self.sid, role="progress", owner_id="report", messages=[])
            service.db.execute("UPDATE research_observer_runs SET usage=:usage WHERE run_id=:run",
                               {"usage": '{"known_input_tokens":99}', "run": progress})
        self.assertEqual(runs.usage(service, self.sid)["progress"]["known_input_tokens"], 99)
        self.assertEqual(copilot.conversation(service, self.sid)["usage"]["known_input_tokens"], 4)
        loaded = []
        query = service.store.all

        def record(*args, **kwargs):
            rows = query(*args, **kwargs)
            loaded.extend(row["role"] for row in rows if "usage" in row)
            return rows

        with human_request("alice"), patch.object(service.store, "all", side_effect=record):
            page = copilot.conversation(service, self.sid, limit=1)
        self.assertEqual(len(page["items"]), 1)
        self.assertEqual(page["usage"], {"runs": 2, "known_input_tokens": 4, "known_output_tokens": 14,
                                         "unknown_attempts": 1})
        self.assertEqual(loaded, ["copilot", "copilot"])

    def test_selected_answer_uses_stored_question_owner_after_reopen(self):
        def reply(spec, command):
            return {"spec": spec, "status": "completed", "revision": 1, "messages": spec["messages"],
                    "result": {"content": [{"type": "text", "text": "The slope changed."}]}}

        self.gateway.create.side_effect = reply
        with human_request("operator"):
            asked = copilot.ask(self.service, self.sid, "What changed?", command_id="first")
        answer = copilot.advance(self.service, asked["answer"]["id"])
        self.assertEqual(answer["state"], "complete")
        self.assertNotIn("Your writable area:", json.dumps(self.gateway.create.call_args.args[0]))
        refs = [{"kind": "run", "run_id": answer["run_id"]}]
        with human_request("visitor"):
            other = copilot.ask(self.service, self.sid, "Explain.", refs=refs, command_id="other")
        with human_request("operator"):
            follow = copilot.ask(self.service, self.sid, "Explain.", refs=refs, command_id="follow")
        service = self.open()
        refused = copilot.advance(service, other["answer"]["id"])
        self.assertEqual((refused["state"], refused["run_id"]), ("failed", None))
        self.assertNotIn("slope", json.dumps(refused))
        self.assertEqual(self.gateway.create.call_count, 1)
        self.gateway.get.return_value = reply(self.gateway.create.call_args.args[0], "first")
        self.assertEqual(copilot.advance(service, follow["answer"]["id"])["state"], "complete")
        self.assertEqual(self.gateway.create.call_count, 2)
        wire = self.gateway.create.call_args.args[0]["messages"][-1]["content"][0]["text"]
        self.assertIn("What changed?", wire)
        self.assertIn("The slope changed.", wire)

    def test_earlier_archive_follows_only_the_same_conversation_after_reopen(self):
        def reply(spec, command):
            return {"spec": spec, "status": "completed", "revision": 1, "messages": spec["messages"],
                    "result": {"content": [{"type": "text", "text": "A local observation."}]}}

        def ask(user, command):
            with human_request(user):
                asked = copilot.ask(self.service, self.sid, command, command_id=command)
            copilot.advance(self.service, asked["answer"]["id"])
            return self.gateway.create.call_args.args[0]

        self.gateway.create.side_effect = reply
        first = ask("owner", "Original question")
        self.gateway.get.return_value = reply(first, None)
        source = self.path.with_name("continuation.sqlite")
        ContinuationService(source, self.gateway, None)
        ref = {"kind": "native_observation", "run_id": first["run_id"], "revision": 1,
               "continuation_job_id": "observer-context:original"}
        with transaction(source, write=True, owner=("continuation", first["run_id"])) as db:
            db.execute("""INSERT INTO continuation_jobs(job_id,run_id,request,status,record)
                VALUES (:job,:run,'{}','applied',:record)""",
                {"job": ref["continuation_job_id"], "run": first["run_id"],
                 "record": json.dumps({"snapshot": reply(first, None)})})
        self.service = self.open()
        follow = ask("owner", "Which condition?")
        other = ask("visitor", "Is the experiment finished?")
        directory = read_source(self.service, ref, caller=first)
        self.assertEqual(read_source(self.service, ref, caller=follow), directory)
        ref["message_id"] = first["messages"][-1]["message_id"]
        self.assertIn("Original question", read_source(self.service, ref, caller=follow)["text"])
        with self.assertRaises(KeyError):
            read_source(self.service, ref, caller=other)
        self.service.db.execute("UPDATE research_observer_runs SET checkpoint='{}' WHERE run_id=:run",
                                {"run": first["run_id"]})
        with self.assertRaises(KeyError):
            read_source(self.service, ref, caller=follow)
        self.assertIn("Original question", read_source(self.service, ref, caller=first)["text"])

    def test_a_question_that_cannot_fit_keeps_its_receipt_and_does_not_block_the_next_one(self):
        model = {"model": "small", "provider": "openai_compatible", "base_url": "http://127.0.0.1",
                 "context_window": 8192, "max_output_tokens": 2048}
        text = "Include both measurements. " * 3000
        configure(self.service, self.sid, actor="Copilot", model=model, command_id="select")
        self.gateway.create.side_effect = lambda spec, command, **options: {
            "spec": spec, "status": "completed", "revision": 1, "messages": spec["messages"],
            "result": {"content": [{"type": "text", "text": "The second sample."}]}}
        asked = copilot.ask(self.service, self.sid, text, command_id="long")
        answer = copilot.advance(self.service, asked["answer"]["id"])
        self.assertEqual((answer["state"], answer["run_id"]), ("failed", None))
        self.assertIn("6144", answer["error"]["message"])
        self.gateway.create.assert_not_called()
        service = self.open()
        replay = copilot.ask(service, self.sid, text, command_id="long")
        self.assertEqual(replay, {"question": asked["question"], "answer": answer})

        follow = copilot.ask(service, self.sid, "Which sample?", command_id="short")
        reply = self.gateway.create.side_effect
        self.gateway.create.side_effect = OSError("Lost receipt")
        with self.assertRaises(OSError):
            copilot.advance(service, follow["answer"]["id"])
        first = self.gateway.create.call_args
        self.assertEqual(first.kwargs, {"initial_context_refresh": True})
        self.assertTrue(first.args[0]["messages"][-1]["content"][0]["text"].endswith("Which sample?"))
        self.gateway.create.side_effect = reply
        completed = copilot.advance(self.open(), follow["answer"]["id"])
        self.assertEqual(completed["state"], "complete")
        self.assertEqual(self.gateway.create.call_args, first)

    def test_selected_record_and_old_main_reply_are_separate_from_the_current_question(self):
        selected = {"label": "Curve", "value": "cool", "description": "Below 270 K"}
        request = self.service.request_decision(self.sid, "Select series.", [], actor="Agent3",
            questions=[{"id": "series", "question": "Which curve?",
                        "options": [{"label": "Curve", "value": "warm"}, selected]}])
        note = "One reading. " * 3000 + "Exclude the endpoint."
        self.service.resolve_decision(request["id"], answers=[{"question_id": "series",
                                      "selected_options": ["cool"], "text": note}])
        reply, = messages(self.service, self.sid, limit=1)
        refs = [{"kind": "message", "seq": reply["seq"]}]
        pointed = copilot._pointed(self.service, self.sid, refs, ".")
        original = pointed[0]["record"]
        question = {"id": "next", "content": "Where did this calculation change?"}
        prefix = [copilot.text_message("context-goal", "user", "Only use corrected readings."),
                  copilot.text_message("earlier", "user", "Another measurement. " * 4000)]
        checkpoint = {"derived_message_ids": []}
        prefix.append(copilot._question(question, "", pointed))
        copilot._initial_capacity({"model": {"context_window": 8192, "max_output_tokens": 2048},
                                   "messages": prefix, "tools": []}, checkpoint, None, question, "", pointed)
        self.assertTrue(checkpoint["initial_context_refresh"])
        self.assertEqual(set(checkpoint["derived_message_ids"]), {"earlier", "next:selection:0"})
        self.assertEqual(json.loads(prefix[-2]["content"][0]["text"]), original)
        self.assertEqual(original["in_reply_to"]["questions"][0]["selected_options"], [selected])
        wire = prefix[-1]["content"][0]["text"]
        self.assertIn("next:selection:0", wire)
        self.assertTrue(wire.endswith(question["content"]))

    def test_message_reference_and_page_retain_the_same_selected_value(self):
        chosen = {"label": "Series", "value": "warm", "description": "Above 300 K"}
        request = self.service.request_decision(self.sid, "Select data.", [], actor="Agent1",
            questions=[{"id": "data", "question": "Which series?",
                        "options": [{"label": "Series", "value": "cold"}, chosen]}])
        self.service.resolve_decision(request["id"], answers=[{"question_id": "data",
                                      "selected_options": ["warm"], "text": "Use the second sensor."}])
        page, = messages(self.service, self.sid, limit=1)
        selected, = copilot._pointed(self.service, self.sid, [{"kind": "message", "seq": page["seq"]}], ".")
        for entry in (page, selected["record"]):
            self.assertEqual(entry["active_number"], 1)
            self.assertEqual(entry["in_reply_to"]["actor"], "Agent1")
            self.assertEqual(entry["in_reply_to"]["questions"][0]["selected_options"], [chosen])
            self.assertEqual(json.dumps(entry).count("Use the second sensor."), 1)

    def test_missing_message_is_a_terminal_answer_with_no_model_request(self):
        refs = [{"kind": "message", "seq": 999}]
        asked = copilot.ask(self.service, self.sid, "What happened?", refs=refs, command_id="missing")
        answer = copilot.advance(self.service, asked["answer"]["id"])
        self.assertEqual((answer["state"], answer["run_id"]), ("failed", None))
        self.assertIn("Message 999", answer["error"]["message"])
        replay = copilot.ask(self.service, self.sid, "What happened?", refs=refs, command_id="missing")
        self.assertEqual(replay["answer"], answer)
        self.gateway.create.assert_not_called()
