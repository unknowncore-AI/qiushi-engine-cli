import json
from pathlib import Path
import tempfile
import unittest

from aros_research import instruction_access, instruction_files
from aros_research.context.step_events import _run_events
from aros_research.core.service import ResearchService
from aros_research.database import connect


class SessionMethodTests(unittest.TestCase):
    def setUp(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        db = connect(Path(root.name) / "state.sqlite")
        self.addCleanup(db.close)
        self.service = ResearchService(db, None)
        self.sid = self.service.create_session("Estimate the noise", workspace_root=root.name,
            scope={"user_id": "u", "workspace_id": "w"}, model={"model": "local"},
            instructions="Baseline guidance", sync_instruction_files=False)["id"]
        self.run = self.service.spirit(self.sid, command_id="start")["id"]

    def invoke(self, key, action, **fields):
        result = self.service.handle_session(self.sid, dict(fields, action=action), actor="SessionSpirit",
                                             run_id=self.run, tool_call_id=key)
        return json.loads(result["result"]["content"][0]["text"])

    def track_run_columns(self):
        import sqlite3

        columns = set()

        def track(action, table, column, *_):
            if action == sqlite3.SQLITE_READ and table == "research_runs":
                columns.add(column)
            return sqlite3.SQLITE_OK

        driver = self.service.db.connection.connection.driver_connection
        driver.set_authorizer(track)
        self.addCleanup(driver.set_authorizer, None)
        return columns

    def test_start_checks_explicit_fields_before_acting_or_asking(self):
        human = self.service.message(self.sid, "Start the measurement.")["id"]
        for action in ("start_loop", "continue_research"):
            for field, value in (("source_message_id", ""), ("decision_id", "  "),
                                 ("decision_id", None), ("stage", None), ("mode", None)):
                with self.subTest(action=action, field=field, value=value):
                    args = {"source_message_id": human, field: value}
                    with self.assertRaisesRegex(ValueError, field):
                        self.invoke(f"{action}-{field}-{value}", action, **args)
        with self.assertRaisesRegex(ValueError, "positive integer"):
            self.invoke("bad-limit", "start_loop", source_message_id=human, loop_max_steps=True)
        session = self.service.snapshot(self.sid)
        self.assertEqual((session["loops"], session["decisions"]), ([], []))
        args = dict(source_message_id=human, loop_max_steps=None)
        first = self.invoke("accepted", "start_loop", **args)
        self.assertEqual(self.invoke("accepted", "start_loop", **args), first)
        self.assertEqual(len(self.service.snapshot(self.sid)["loops"]), 1)

    def test_inquiry_and_wait_keep_the_same_published_question_without_reading_run_history(self):
        from aros_research.views import conversation

        columns = self.track_run_columns()
        caller = {"actor": "SessionSpirit", "run_id": self.run}
        question = {"mode": "inquiry", "message": "Use the original calibration?"}
        receipt = self.service.handle_active(self.sid, question, **caller, tool_call_id="ask")
        number = json.loads(receipt["result"]["content"][0]["text"])["inquiry_id"]
        wait = {"mode": "decision", "inquiry_id": number}
        pending = self.service.handle_active(self.sid, wait, **caller, tool_call_id="wait")
        self.assertEqual(pending["status"], "waiting_for_human")
        self.assertEqual(pending["decision"]["question"], question["message"])
        self.assertEqual(self.service.handle_active(self.sid, question, **caller, tool_call_id="ask"), receipt)
        self.assertNotIn("snapshot", columns)
        last = conversation(self.service, self.sid, limit=1)
        self.assertEqual(str(last["items"][0]["active_number"]), number)
        earlier = conversation(self.service, self.sid, before=last["next_before"], limit=1)
        self.assertEqual(earlier["items"][0]["kind"], "original_goal")

    def test_session_read_checks_the_stored_caller_without_fetching_run_history(self):
        from unittest.mock import Mock

        self.service.gateway = Mock()
        self.service.gateway.budget_group.return_value = {"usage": {"known_total_tokens": 0}}
        columns = self.track_run_columns()
        with self.assertRaisesRegex(ValueError, "actual Run actor"):
            self.service.handle_session(self.sid, {"action": "read"}, actor="Agent1", run_id=self.run,
                                        tool_call_id="wrong", snapshot={"actor": "Agent1"})
        self.assertEqual(self.invoke("read", "read")["goal"], "Estimate the noise")
        self.assertNotIn("snapshot", columns)

    def test_session_read_shares_only_the_goal_on_its_own_page(self):
        from unittest.mock import Mock
        from aros_research.human_identity import human_request
        from aros_research.spirit.session_read import read

        correction = "Keep the sign. " + "Calibration varies with temperature. " * 120
        for revision, actor in enumerate(("first", "second"), 1):
            with human_request(actor):
                self.service.revise_goal(self.sid, correction, reason="Calibration",
                    expected_revision=revision, command_id=actor, include_snapshot=False)
        self.service.gateway = Mock()
        self.service.gateway.budget_group.return_value = {"usage": {"known_total_tokens": 0}}
        run = self.service.store.require("research_runs", self.run)
        plain = read(self.service, self.sid, {}, run)
        latest = self.invoke("latest", "read", limit=1)
        message, = latest["human_messages"]
        self.assertEqual(message["id"], plain["human_messages"][-1]["id"])
        self.assertEqual(message["human_user_id"], "second")
        self.assertEqual(json.dumps(latest).count(correction), 1)
        self.assertEqual(latest[message["goal_reference"]], correction)
        self.assertNotIn("content", message)
        original, earlier = self.invoke("older", "read", before=latest["next_before"])["human_messages"]
        self.assertEqual(original["goal_reference"], "original_goal")
        self.assertEqual(earlier, plain["human_messages"][1])
        self.assertEqual(earlier["human_user_id"], "first")
        self.assertEqual(plain["human_messages"][-1]["content"], earlier["content"])
        self.assertEqual(read(self.service, self.sid, {}, run)["human_messages"], plain["human_messages"])
        spec = json.loads(run["spec"])
        tool = next(item for item in spec["tools"] if item["name"] == "session")
        del tool["input_schema"]["properties"]["before"]
        old = read(self.service, self.sid, {}, dict(run, spec=json.dumps(spec)), for_model=True)
        self.assertEqual(old["human_messages"], plain["human_messages"])

    def test_read_preserves_goal_messages_with_attached_materials(self):
        from aros_research.spirit.session_read import read

        scope = {"user_id": "u", "workspace_id": "w"}
        selected = {"scope": scope, "ref": {"origin": "research", "object_id": "data", "version_id": "v2"}}
        run = {"spec": self.service.store.require("research_runs", self.run)["spec"]}
        root = self.service.store.require("research_sessions", self.sid)["workspace_root"]
        for attachments in (dict(briefing_references=["notes.md"]),
                            dict(sources=[selected], source_validator=lambda session, sources: sources)):
            sid = self.service.create_session("Compare noise", workspace_root=root, scope=scope,
                model={"model": "local"}, sync_instruction_files=False, **attachments)["id"]
            original = read(self.service, sid, {}, run)["human_messages"]
            self.assertIn("content", original[0])
            if "sources" in attachments:
                self.assertEqual(original[0]["sources"], attachments["sources"])
            self.assertEqual(read(self.service, sid, {}, run, for_model=True)["human_messages"], original)

    def test_read_pages_preserve_the_selected_versions_of_source_only_messages(self):
        from unittest.mock import Mock

        self.service.gateway = Mock()
        self.service.gateway.budget_group.return_value = {"usage": {"known_total_tokens": 0}}
        sent = []
        for revision, offset in (("one", 3), ("two", 5)):
            ref = {"origin": "research", "object_id": "data", "version_id": revision}
            source = {"scope": {"user_id": "u", "workspace_id": "w"}, "ref": ref, "title": "Calibration",
                      "location": {"ref": ref, "pointer": "/notes", "offset": offset}}
            sent.append(self.service.message(self.sid, "", sources=[source], command_id=revision,
                                             source_validator=lambda session, sources: sources))
        page = self.invoke("latest", "read", limit=1)
        for expected in reversed(sent):
            row, = page["human_messages"]
            for key in ("id", "content", "sources"):
                self.assertEqual(row[key], expected[key])
            page = self.invoke(expected["id"], "read", limit=1, before=page["next_before"])
        self.assertNotIn("sources", page["human_messages"][0])

    def test_only_fresh_contexts_adopt_the_revision_for_their_role(self):
        self.assertTrue(instruction_files.path(self.service, self.sid, "core").endswith("/trace/AGENTS.md"))
        self.assertEqual(self.invoke("initial", "methods")["spirit"]["content"], "")
        change = dict(content="Compare two filters", expected_revision=0, reason="Different noise floors")
        with self.assertRaises(ValueError):
            self.invoke("invalid", "set_methods", target="spirit", **change)
        saved = self.invoke("update", "set_methods", **change)
        self.assertEqual(saved, self.invoke("update", "set_methods", **change))
        self.assertEqual(saved["revision"], 1)
        instruction_access.revise(self.service, self.sid, target="spirit", command_id="note",
            reason="For coordination", source={"kind": "human"}, content="Discuss the cutoff", expected_revision=0)
        state = self.service.context_state(self.sid)
        spirit, checkpoint = self.service.compile_context(state, actor="SessionSpirit")
        core, core_checkpoint = self.service.compile_context(state, actor="Agent2")
        self.assertEqual(checkpoint["session_instructions"]["core"]["source"]["run_id"], self.run)
        self.assertNotIn("Baseline guidance", json.dumps([core, spirit]))
        self.assertNotIn(change["content"], json.dumps(spirit[0]))
        self.assertIn("Discuss the cutoff", json.dumps(spirit))
        self.assertIn(change["content"], json.dumps(core[0]))
        self.assertNotIn("Discuss the cutoff", json.dumps(core))
        def actions(context):
            session = next(tool for tool in context["tools"] if tool["name"] == "session")
            return session["input_schema"]["properties"]["action"]["enum"]
        self.assertIn("set_methods", actions(checkpoint))
        self.assertNotIn("set_methods", actions(core_checkpoint))
        self.assertFalse(self.service.store.all("SELECT 1 FROM research_outbox WHERE operation='input'"))

    def test_replayed_note_cannot_become_a_new_spirit_write(self):
        fields = dict(target="spirit", content="Keep the raw data", expected_revision=0, reason="Old note")
        source = {"kind": "spirit", "run_id": self.run, "tool_call_id": "old"}
        saved = instruction_access.revise(self.service, self.sid, **fields, source=source,
                                           command_id=f"instruction-tool:{self.run}:old")
        def legacy(call):
            return instruction_access.tool(self.service, self.sid, dict(fields, action="revise_instructions"),
                                           actor="SessionSpirit", run_id=self.run, tool_call_id=call)
        self.assertEqual(json.loads(legacy("old")["result"]["content"][0]["text"]), saved)
        with self.assertRaises(ValueError):
            legacy("new")

    def test_historical_methods_keep_the_source_and_errors_without_replaying_notes(self):
        run = {"kind": "spirit", "id": self.run, "spec": {"messages": []}}
        calls = [{"name": "session", "tool_call_id": "read", "arguments": {"action": "methods"}},
                 {"name": "session", "tool_call_id": "write", "arguments": {"action": "set_methods",
                                                                          "content": "Outdated method"}}]
        batch = {"revision": 4, "messages": [
            {"message_id": "a", "role": "assistant", "tool_calls": calls},
            {"message_id": "b", "role": "tool", "tool_call_id": "read",
             "content": [{"type": "text", "text": "Separate note"}]},
            {"message_id": "c", "role": "tool", "tool_call_id": "write", "is_error": True,
             "content": [{"type": "text", "text": "Edit conflict"}]}]}
        request, lookup, failure = _run_events(run, [({}, batch)], [], set())
        self.assertEqual(lookup["selection"], "reference_only")
        self.assertEqual(lookup["source"]["read_ref"]["message_id"], "b")
        self.assertNotIn("Separate note", json.dumps(lookup))
        self.assertIn("Separate note", json.dumps(batch))
        self.assertIn("Edit conflict", json.dumps(failure))
        self.assertEqual(request["tool_calls"], calls)
        batch["messages"][2].update(is_error=False, content=[{"type": "text", "text": "Recorded"}])
        request, _, saved = _run_events(run, [({}, batch)], [], set())
        self.assertNotIn("Outdated method", json.dumps([request, saved]))
        self.assertIn("Outdated method", json.dumps(batch))
