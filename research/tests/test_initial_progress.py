"""Deferring work on a saved goal must not lose the first naming opportunity."""
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase

from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.progress import service as progress


class InitialProgressTests(TestCase):
    def test_long_goal_keeps_the_last_instruction_and_reads_the_frozen_revision(self):
        from aros_research.progress import context
        from aros_research.progress.tools import research_read

        root = self.enterContext(TemporaryDirectory())
        db = connect(Path(root) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        samples = "0.482,11,19,28\n" * 1400
        end = "仅使用校准通道。"
        original = "Measure gain.\n" + samples + "original 🔬" + samples + end
        revised = original.replace("original", "adjusted")
        sid = service.create_session(original, scope={"user_id": "u", "workspace_id": "team"},
            model={"model": "fixture"}, workspace_root=root, sync_instruction_files=False)["id"]
        _, messages, _ = context.prepare({"id": sid, "original_goal": original},
            {"goal": original, "revision": 1}, None, [])
        self.assertEqual(json.loads(messages[2]["content"][0]["text"])["goal"]["current"],
                         {"same_as": "original_goal"})
        self.assertEqual(sum(message["content"][0]["text"].count(end) for message in messages), 1)

        service.revise_goal(sid, revised, reason="Recalibration", expected_revision=1)
        job_id = progress.admit(service, sid)
        goals = json.loads(service.store.require("research_progress_jobs", job_id)["request"])["goal"]
        service.revise_goal(sid, "Use a different sample.", reason="Repeat", expected_revision=2)
        read = research_read(service, job_id)
        self.assertEqual(goals["original"]["text"], goals["current"]["text"])
        for key, full, needle in [("original", original, "original 🔬"), ("current", revised, "adjusted 🔬")]:
            excerpt = goals[key]
            self.assertTrue(excerpt["text"].startswith("Measure gain."))
            self.assertTrue(excerpt["text"].endswith(end))
            self.assertNotIn(needle, excerpt["text"])
            self.assertLessEqual(context.text_size(excerpt["text"]), 3000)
            call = {"name": "research_read", "tool_call_id": key,
                    "arguments": {**excerpt["read"], "query": needle, "limit": 64}}
            with self.assertRaisesRegex(ValueError, "another research session"):
                read({"spec": {"domain": {"session_id": "different"}}}, call)
            reply = read({"spec": {"domain": {"session_id": sid}}}, call)
            page = json.loads(reply["content"][0]["text"])
            self.assertEqual(page["match_offset"], full.index(needle))
            self.assertEqual(page["text"], full[page["offset"]:page["next_offset"]])
            self.assertEqual(len(page["text"]), 64)
            for offset in (0, full.index("🔬"), len(full) - 2, len(full) + 10):
                call["arguments"] = {**excerpt["read"], "offset": offset, "limit": 4}
                reply = read({"spec": {"domain": {"session_id": sid}}}, call)
                page = json.loads(reply["content"][0]["text"])
                self.assertEqual(page["total_characters"], len(full))
                self.assertEqual(page["text"], full[offset:offset + 4])
                self.assertEqual(page["next_offset"], offset + 4 if offset + 4 < len(full) else None)

    def test_background_work_waits_for_activity_and_retains_the_original_goal(self):
        root = self.enterContext(TemporaryDirectory())
        db = connect(Path(root) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)

        def create(goal):
            return service.create_session(goal, scope={"user_id": "u", "workspace_id": "team"},
                model={"model": "fixture"}, workspace_root=root, sync_instruction_files=False)["id"]

        draft, study, discussion, updated = map(create, ["Draft", "Calculate", "Compare", "Examine"])
        self.assertEqual(progress.pending(service), [])
        revisions = ["Include both channels.", "Exclude the uncalibrated channel."]
        for version, goal in enumerate(revisions, 1):
            service.revise_goal(updated, goal, reason="Refine the draft.", expected_revision=version)
            self.assertEqual(progress.pending(service), [])
        service.start_loop(study, include_snapshot=False)
        service.spirit(discussion, "Discuss the assumptions.")
        service.message(updated, "Keep the original observations.")
        candidates = {i for kind, i in progress.pending(service) if kind == "progress_admit"}
        self.assertEqual(candidates, {study, discussion, updated})
        for sid in candidates:
            job = service.store.require("research_progress_jobs", progress.admit(service, sid))
            request = json.loads(job["request"])
            self.assertTrue(request["name_session"])
            if sid == updated:
                self.assertEqual(request["goal"], {"original": {"text": "Examine"},
                    "current": {"text": revisions[-1]}, "revision": 3})
                changes = [(item["ref"]["revision"], json.loads(item["text"])["goal"])
                           for item in request["fresh"] if item["kind"] == "goal_revision"]
                self.assertEqual(changes, list(enumerate(revisions, 2)))

        explicit = progress.admit(service, draft)
        self.assertIsNotNone(explicit)
        self.assertIn(("progress_job", explicit), progress.pending(service))

    def test_explicit_repeat_is_distinct_from_the_saved_goal(self):
        from aros_research.progress.context import prepare
        text = "Only use the calibrated channel."
        items = [
            {"kind": "human_message", "id": "start", "event_seq": 2, "text": text,
             "ref": {"message_id": "m1", "field": "original_goal"}},
            {"kind": "human_message", "id": "later", "event_seq": 5, "text": text,
             "ref": {"message_id": "m2"}},
        ]
        request, messages, _ = prepare({"id": "example", "original_goal": text},
                                       {"goal": text, "revision": 1}, None, items)
        update = json.loads(messages[3]["content"][0]["text"])
        start, later = update["fresh"]
        self.assertEqual(start["text_ref"], "original_goal")
        self.assertEqual(later["text"], text)
        self.assertEqual([s["text"] for s in request["fresh"]], [text, text])

    def test_old_overview_is_readable_when_a_new_correction_needs_the_space(self):
        from aros_research.progress import context
        from aros_research.progress.tools import research_read
        from aros_research.core.store import encode
        goal = "Characterize the reference."
        note = "Measure the output again. " * 200 + "Pressure is absolute."
        earlier = {"summary": "Earlier estimate at gauge pressure. " * 450, "phases": [], "sources": []}
        session = {"id": "example", "original_goal": goal}
        target = {"goal": goal, "revision": 1}
        items = [{"kind": "human_message", "text": note, "id": "condition", "event_seq": 5}]
        _, baseline, _ = context.prepare(session, target, None, items)
        request, messages, _ = context.prepare(session, target, earlier, items,
            trace_capacity=context.text_size(encode(baseline)) + 150)
        self.assertIn("Pressure is absolute.", messages[3]["content"][0]["text"])
        self.assertEqual(request["previous"], earlier)
        read = research_read(None, {"request": encode(request)})
        reply = read({"spec": {}}, {"name": "research_read", "tool_call_id": "read-1",
            "arguments": {"action": "previous", "query": "gauge pressure", "limit": 96}})
        page = json.loads(reply["content"][0]["text"])
        self.assertIn("gauge pressure", page["text"])
        self.assertEqual(page["text"], encode({"phases": [], "summary": earlier["summary"]})[
            page["offset"]:page["next_offset"]])

    def test_corrected_finding_reaches_the_next_update_without_replacing_other_threads(self):
        from aros_research.progress import context, references

        goal = "Measure gain in both channels."
        session, target = {"id": "example", "original_goal": goal}, {"goal": goal, "revision": 1}
        old, corrected = "Both channels have gain 3.", "Gain is 2 in A and 3 in B."
        channel = {"id": "a", "title": "Channel A", "text": "Gain 3", "source_ids": ["e1"], "links": []}
        other = {**channel, "id": "b", "title": "Channel B"}
        previous = {"summary": old, "focus": "", "phases": [], "next": [], "sources": [{"id": "e1", "event_seq": 1}],
                    "memory": {"overview": old, "focus": ["a"], "threads": [channel, other]}}
        fresh = {"id": "e2", "event_seq": 2, "kind": "authored_text", "text": "Recalibration corrects A to 2."}
        request, messages, _ = context.prepare(session, target, previous, [fresh])
        prompt = messages[0]["content"][0]["text"]
        self.assertIn("memory.overview", prompt)
        self.assertIn("memory.threads", prompt)
        update = json.loads(messages[3]["content"][0]["text"])
        self.assertEqual(update["memory"]["overview"], old)
        change = {**channel, "text": "Gain 2", "source_ids": [update["fresh"][0]["id"]]}
        reply = {"summary": corrected, "focus": "", "phases": [], "next": [],
                 "memory": {"overview": corrected, "threads": [change]}}
        saved = references.parse(json.dumps(reply), request)
        self.assertEqual(saved["memory"]["threads"], [{**channel, "text": "Gain 2", "source_ids": ["e2"]}, other])
        later = {**fresh, "id": "e3", "event_seq": 3, "text": "Continue."}
        _, following, _ = context.prepare(session, target, saved, [later])
        next_view = json.loads(following[3]["content"][0]["text"])
        self.assertEqual(next_view["previous"]["summary"], corrected)
        self.assertEqual(next_view["memory"]["overview"], corrected)
        self.assertEqual(next_view["memory"]["threads"][0]["text"], "Gain 2")
        self.assertEqual(previous["memory"]["overview"], old)

    def test_queued_correction_restores_the_actual_answer_and_source(self):
        from aros_research.progress import context, sources

        root = self.enterContext(TemporaryDirectory())
        db = connect(Path(root) / "answers.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        session = service.create_session("Estimate the drift.", scope={"user_id": "u", "workspace_id": "w"},
            model={"model": "fixture"}, workspace_root=root, sync_instruction_files=False)
        sid = session["id"]
        question = service.request_decision(sid, "Choose a clock.", [], actor="SessionSpirit",
            questions=[{"id": "clock", "question": "Which clock?", "options": [
                {"label": "Reference", "value": "primary"}, {"label": "Reference", "value": "backup"}]}])
        service.resolve_decision(question["id"], "Calibrate first.", answers=[
            {"question_id": "clock", "selected_options": ["backup"]}])
        details = "Observation. " * 360 + "Use the negative slope." + " Reading." * 500
        service.message(sid, details)
        items = [row for row in sources.collect(service, sid, include_native=False)["items"]
                 if row["kind"] == "human_message" and not row["ref"].get("field")]
        self.assertTrue(items[-1]["excerpt"])
        refs = [dict(row["ref"], id=row["id"], event_seq=row["event_seq"]) for row in items]
        service.message(sid, "A later, unrelated update.")
        answer, correction = sources.read_frozen(service, sid, refs)
        selected = json.loads(answer["text"])["in_reply_to"]["questions"][0]["selected_options"]
        self.assertEqual(selected, [{"label": "Reference", "value": "backup"}])
        self.assertEqual(correction["text"], details)
        with self.assertRaises(KeyError):
            sources.read_frozen(service, sid, [{**refs[0], "message_id": refs[1]["message_id"]}])
        snapshot = {"spec": {"domain": {"session_id": sid}}, "messages": [
            {"message_id": "progress-update", "content": [{"text": json.dumps({"session_id": sid, "fresh": items})}]}]}
        saved = context.retained_update(service, snapshot)
        self.assertEqual([row["text"] for row in json.loads(saved["content"][0]["text"])["fresh"]],
                         [answer["text"], details])

    def test_source_numbers_recover_the_version_attached_to_each_human_input(self):
        from aros_research.progress import context, sources
        from aros_research.progress.tools import research_read

        root = self.enterContext(TemporaryDirectory())
        db = connect(Path(root) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        goal = "Estimate the response only in the recorded range."
        scope = {"user_id": "u", "workspace_id": "lab"}
        sid = service.create_session(goal, scope=scope, workspace_root=root, model={"model": "fixture"},
                                     sync_instruction_files=False)["id"]
        after = service.store.event_cursor(sid)
        data = []
        for version, text in [("first", "Use this range."), ("second", "Use this range."), ("third", "")]:
            ref = {"origin": "lab", "object_id": "sensor", "version_id": version}
            attachment = {"scope": scope, "title": "Range", "ref": ref, "location": {"ref": ref, "offset": 17}}
            content = [{"type": "text", "text": text}]
            service.store.message(sid, "human", content, sources=[attachment])
            data.append((content, attachment))
        items = sources.collect(service, sid, after, include_native=False)["items"]
        request, messages, count = context.prepare({"id": sid, "original_goal": goal},
            {"goal": goal, "revision": 1}, None, items)
        self.assertEqual(count, len(data))
        snapshot = {"spec": {"domain": {"session_id": sid}}, "messages": messages}
        read = research_read(service, {"request": json.dumps(request), "session_id": sid})
        retained = context.retained_update(service, snapshot)
        restored = json.loads(retained["content"][0]["text"])["fresh"]
        self.assertEqual(len(restored), len(data))
        for entry, (content, attachment) in zip(restored, data):
            result = read(snapshot, {"name": "research_read", "tool_call_id": entry["id"],
                "arguments": {"action": "source", "source_id": entry["id"], "limit": 2048}})
            record = json.loads(json.loads(result["content"][0]["text"])["text"])
            self.assertEqual(record, {"actor": "human", "content": content, "sources": [attachment]})
            self.assertEqual(json.loads(entry["text"]), record)
