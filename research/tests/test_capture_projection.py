import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch

from aros_research import outputs, step_explanations, trace_files, trajectory_export
from aros_research.core.dispatch import admit_step
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.observers import lineage, tools
from aros_research.history import fork
from aros_research.views import conversation, step_view


class CaptureProjectionTests(unittest.TestCase):
    def prepare_step(self, *, tools=None):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        db = connect(Path(root.name) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        sid = service.create_session(goal="Compare observations.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root.name, model={"model": "fixture"}, tools=tools, sync_instruction_files=False)["id"]
        service.start_loop(sid, include_snapshot=False)
        run = admit_step(service, sid, execution_allowed=True)
        step = service.store.require("research_runs", run)["step_id"]
        checkpoint = json.loads(service.store.require("research_steps", step)["checkpoint"])
        return service, sid, run, step, checkpoint

    def test_step_archives_the_revision_that_supplied_the_answer(self):
        from aros_research.core.dispatch import consume, observe

        service, sid, run, step, _ = self.prepare_step()
        spec = json.loads(service.store.require("research_runs", run)["spec"])

        def finished(revision, finding):
            record = {"Deep-Reasoning": finding, "Research-Relay": {
                "state": "Continue", "tx_task": "Estimate drift", "rx_task": "Check residuals"}}
            answer = [{"type": "text", "text": json.dumps(record)}]
            return {"spec": spec, "revision": revision, "status": "completed", "result": {"content": answer},
                    "messages": [{"role": "assistant", "message_id": "estimate", "content": answer}]}

        observe(service, finished(4, "Initial value"))
        corrected = finished(5, "Revised value")
        with patch("aros_research.history.capture_run", side_effect=lambda *_: observe(service, corrected)):
            consume(service, run)
        self.assertFalse(service.store.require("research_runs", run)["consumed"])
        consume(service, run)
        consume(service, run)
        committed = service.store.require("research_steps", step)
        self.assertEqual(json.loads(committed["meta_trace"])["Deep-Reasoning"], "Revised value")
        ref = json.loads(committed["checkpoint"])["completed_run_snapshot"]
        stored, = service.store.all("SELECT * FROM research_native_snapshots WHERE run_id=:run", {"run": run})
        self.assertEqual(ref, {"id": stored["id"], "run_id": run, "revision": 5})
        self.assertEqual((stored["session_id"], json.loads(stored["snapshot"])), (sid, corrected))

    def test_progress_cannot_archive_a_newer_snapshot_under_an_old_reference(self):
        from aros_research.core.dispatch import observe
        from aros_research.progress.evidence import preserve

        service, sid, run, _, _ = self.prepare_step()
        spec = json.loads(service.store.require("research_runs", run)["spec"])
        observe(service, {"spec": spec, "messages": [], "revision": 3, "status": "running"})
        source = {"ref": {"run_id": run, "revision": 2}}
        with self.assertRaisesRegex(ValueError, "recorded revision"), service.store.transaction(sid):
            preserve(service, sid, [source])
        self.assertNotIn("snapshot_id", source["ref"])
        self.assertIsNone(service.store.one("SELECT id FROM research_native_snapshots WHERE run_id=:run", {"run": run}))

    def test_native_capture_and_its_matching_run_revision_share_one_decode(self):
        from aros_research.context.native_source import snapshots
        from aros_research.core.dispatch import observe

        service, sid, run, _, _ = self.prepare_step()
        spec = json.loads(service.store.require("research_runs", run)["spec"])
        snapshot = dict(spec=spec, messages=[], status="running", revision=1, last_event_seq=1, turn_count=0)
        observe(service, snapshot)
        service.gateway = Mock()
        service.gateway.get.return_value = snapshot
        capture = service.capture_snapshot(run)
        row = service.store.require("research_runs", run)
        with patch.object(json, "loads", wraps=json.loads) as loads:
            saved = snapshots(service, row, sid)
        self.assertEqual(saved, [({"snapshot_id": capture["id"]}, snapshot)])
        self.assertEqual(sum(call.args[0] == row["snapshot"] for call in loads.call_args_list), 1)
        observe(service, dict(snapshot, revision=2, status="completed", last_event_seq=2))
        current = service.store.require("research_runs", run)
        self.assertEqual([snap["revision"] for _, snap in snapshots(service, current, sid)], [1, 2])

    def test_reads_one_capture_at_a_time_and_prefers_the_original_organized_cut(self):
        from aros_research.context.native_source import iter_snapshots

        service, sid, run, _, _ = self.prepare_step()
        for rev in (1, 2, 3):
            service.db.execute("""INSERT INTO research_native_snapshots
                (id,session_id,run_id,revision,snapshot,created_at) VALUES(:id,:sid,:run,:rev,:data,'now')""",
                dict(id=f"capture_{rev}", sid=sid, run=run, rev=rev, data=json.dumps({"revision": rev})))
        latest = dict(id=run, revision=4, snapshot=json.dumps({"revision": 4}))
        organized = ({"continuation_job_id": "second"}, {"revision": 2, "original": True})
        with patch("aros_research.context.native_source._continuation_snapshots", return_value=[organized]), \
                patch.object(json, "loads", wraps=json.loads) as decode:
            sources = iter_snapshots(service, latest, sid)
            self.assertEqual(next(sources), ({"snapshot_id": "capture_1"}, {"revision": 1}))
            self.assertEqual(decode.call_count, 1)
            self.assertEqual(next(sources), organized)
            self.assertEqual(decode.call_count, 1)
            self.assertEqual(list(sources), [({"snapshot_id": "capture_3"}, {"revision": 3}), ({}, {"revision": 4})])
            self.assertEqual(decode.call_count, 3)
        self.assertEqual(list(iter_snapshots(service, latest, sid, through="before")), [])

    def test_step_uses_only_the_same_native_input_and_keeps_later_corrections(self):
        from aros_research.context.step_events import read_steps
        from aros_research.core.dispatch import observe

        service, sid, run, _, _ = self.prepare_step()
        stored = service.store.require("research_runs", run)["spec"]
        spec = json.loads(stored)
        session = service.context_state(sid)
        session["steps"] = [dict(session["steps"][0], status="committed")]

        def read():
            with patch.object(json, "loads", wraps=json.loads) as decode:
                (head, events), = read_steps(service, session, visible_conversation_ids=set())
            self.assertEqual(head["runs"][0]["working_directory"], spec["working_directory"])
            return [event["content"][0]["text"] for event in events], any(
                call.args[0] == stored for call in decode.call_args_list)

        first = dict(message_id="first", role="user", content=[dict(type="text", text="Dry only.")])
        later = dict(message_id="later", role="user", content=[dict(type="text", text="Below 7 K too.")])
        snapshot = dict(spec=spec, status="running", revision=1, messages=spec["messages"] + [first])
        observe(service, snapshot)
        self.assertEqual(read(), (["Dry only."], False))

        def set_control(control):
            with service.store.transaction(sid):
                service.db.execute("UPDATE research_runs SET control_data=:control WHERE id=:id",
                                   {"id": run, "control": control})

        control = service.store.require("research_runs", run)["control_data"]
        incomplete = json.loads(control)
        del incomplete["spec"]["scope"]
        set_control(json.dumps(incomplete))
        self.assertEqual(read(), (["Dry only."], True))
        set_control(control)
        with service.store.transaction(sid):
            service.store.preserve_native_snapshot(sid, run, 1)
        self.assertEqual(read(), (["Dry only."], False))
        observe(service, dict(snapshot, revision=2, context_version=1, messages=[later]))
        self.assertEqual(read(), (["Dry only.", "Below 7 K too."], True))

    @staticmethod
    def _save_cut(service, sid, key, snapshot, *, when, legacy=False):
        from aros_research.continuation import ContinuationService
        from aros_research.database import transaction

        target = service.db.target
        path = target.storage.target(target.local_path.with_name("continuation.sqlite"), "continuation")
        ContinuationService(path, None, None)
        run = snapshot["spec"]["run_id"]
        revision = snapshot["revision"]
        with transaction(path, write=True, owner=("continuation", run)) as db, service.store.transaction(sid):
            db.execute("""INSERT INTO continuation_jobs(job_id,run_id,request,status,record)
                VALUES(:job,:run,'{}','applied',:record)""",
                dict(run=run, job=key, record=json.dumps({"snapshot": snapshot})))
            service.db.execute("""INSERT INTO research_context_requests
                (id,session_id,run_id,submission,control_epoch,state,job,created_at,updated_at)
                VALUES(:job,:session,:run,'{}',0,'complete',:cursor,:date,:date)""",
                dict(run=run, job=key, session=sid, date=when,
                     cursor=None if legacy else json.dumps({"source_cursor": {"revision": revision}})))

    def test_organized_branch_opens_sources_in_order_and_returns_each_observation_once(self):
        from aros_research.context import native_source
        from aros_research.spirit import branch_context

        service, sid, run, _, _ = self.prepare_step()
        spec = json.loads(service.store.require("research_runs", run)["spec"])
        prefix = [dict(role="user", message_id="question", content=[])]
        call = dict(role="assistant", message_id="open", content=[],
                    tool_calls=[dict(tool_call_id="probe", name="read", arguments={"path": "λ.csv", "message_id": "measured"})])
        value = dict(role="tool", message_id="measured", tool_call_id="probe",
                     content=[dict(type="text", text="12.4 V\0"), dict(type="image", source={"uri": "data:x"})])

        def save(key, revision, messages, *, before=True, legacy=False):
            snapshot = dict(spec=spec, revision=revision, messages=prefix + messages, status="waiting")
            self._save_cut(service, sid, key, snapshot, when="a" if before else "z", legacy=legacy)

        save("original", 2, [call, value])
        save("retry", 2, [call, dict(value, content=[])])
        save("earlier", 1, [call])
        save("later", 3, [call, value, dict(role="user", message_id="correction", content=[])], before=False)
        current = dict(id=run, session_id=sid, spec=spec, status="completed", revision=4,
                       snapshot=dict(revision=4, context_version=3, messages=[
                           dict(role="assistant", message_id="answer", content=[dict(type="text", text="Done")])]))
        with patch.object(native_source, "_saved_snapshot", wraps=native_source._saved_snapshot) as opened:
            sources = native_source.iter_snapshots(service, current, sid, through="m")
            self.assertEqual(next(sources)[0], {"continuation_job_id": "earlier"})
            self.assertEqual([c.args[-1] for c in opened.call_args_list], ["earlier"])
            self.assertEqual([ref for ref, _ in sources], [{"continuation_job_id": "original"}])
            self.assertEqual([c.args[-1] for c in opened.call_args_list], ["earlier", "original"])
        retry = dict(kind="native_observation", run_id=run, revision=2,
                     continuation_job_id="retry", message_id="measured")
        self.assertEqual(json.loads(native_source.read_source(service, retry, caller=spec)["text"])["content"], [])
        # Nested tool arguments can contain the same key. Only the message itself is a source.
        ref = dict(retry, continuation_job_id="original", content_index=0)
        with patch.object(json, "loads", wraps=json.loads) as loads:
            page = native_source.read_source(service, ref, caller=spec)
        self.assertEqual(json.loads(page["text"])["content"], value["content"][:1])
        self.assertFalse(any(json.dumps(call) in c.args[0] for c in loads.call_args_list))
        # A retained request without its summary still has its original source.
        save("legacy", 0, [dict(role="user", message_id="original-input", content=[])], legacy=True)
        branch = dict(id="branch", snapshot_id="base", owns_pause=True)
        with patch.object(branch_context, "project", wraps=branch_context.project) as project:
            result, refs = branch_context.observations(service, current, branch, prefix)
        expected = ["original-input", "open", "measured", "correction", "answer"]
        self.assertEqual([m["message_id"] for m in result["messages"]], expected)
        self.assertEqual([m["message_id"] for c in project.call_args_list for m in c.args[0]["messages"]], expected)
        self.assertEqual(refs["open"]["continuation_job_id"], "earlier")
        self.assertEqual(refs["measured"]["continuation_job_id"], "original")
        text, media = result["messages"][2]["content"]
        self.assertEqual(text, value["content"][0])
        self.assertEqual(native_source.read_source(service, media["native_ref"], caller=spec, original=True)["content"],
                         value["content"][1:])
        frozen = native_source.iter_snapshots(service, current, sid, through="m")
        self.assertEqual([snap["revision"] for _, snap in frozen], [0, 1, 2])
        # Consume each inherited cut before opening the next one. A newer
        # parent revision outside the fork must not replace the frozen header.
        from aros_research.context import step_events

        step = service.store.require("research_runs", run)["step_id"]
        service.db.execute("UPDATE research_runs SET revision=4 WHERE id=:run", {"run": run})
        child = dict(id="child", steps=[], conversation=[])
        inherited = dict(id=step, ordinal=1, role="Agent1", phase="Explore")
        original_open = native_source._saved_snapshot

        def open_cut(db, run_id, job_id, **kwargs):
            if job_id == "original":
                self.assertTrue(projected.called)
            return original_open(db, run_id, job_id, **kwargs)

        with patch.object(step_events, "inherited_steps", return_value=[(sid, inherited, "m")]), \
                patch.object(step_events, "project", wraps=step_events.project) as projected, \
                patch.object(native_source, "_saved_snapshot", new=open_cut):
            (header, events), = step_events.read_steps(service, child, visible_conversation_ids=set())
        self.assertEqual([c.args[0]["revision"] for c in projected.call_args_list], [0, 1, 2])
        self.assertEqual([(r["revision"], r["status"]) for r in header["runs"]], [(2, "waiting")])
        self.assertEqual([e["source"]["message_id"] for e in events], ["question", "original-input", "open", "measured"])
        save("ambiguous", 5, [value, value])
        with self.assertRaises(KeyError):
            native_source.read_source(service, dict(retry, continuation_job_id="ambiguous", revision=5), caller=spec)

    def test_memory_opens_only_needed_jobs_and_stops_at_a_changed_intermediate_cut(self):
        from aros_research.context.step_events import _run_events
        from aros_research.spirit.native_coverage import NativeCoverage

        service, sid, run, _, _ = self.prepare_step()
        spec = json.loads(service.store.require("research_runs", run)["spec"])
        sample = dict(role="tool", tool_call_id="read", message_id="sample",
                      content=[dict(type="text", text="12.4 V")])
        with service.store.transaction(sid):
            for i in (1, 2, 3):
                job = f"memory_{i}"
                native = dict(run_id=f"source_{i}", snapshot_id=f"capture_{i}", revision=1)
                ref = dict(session_id=sid, job_id=job, **native)
                cut = dict(previous_revision=i - 1, native_refs=[ref])
                request = dict(source_cut={} if i == 2 else cut, records=[dict(kind="run_consumed",
                    record=dict(native_source=native, new_native_messages=[sample]))])
                params = dict(session=sid, job=job, revision=i, previous=i - 1,
                              request=json.dumps(request), cut=json.dumps(cut))
                service.db.execute("""INSERT INTO research_spirit_memory_jobs
                    (id,session_id,base_revision,after_event,through_event,request,state,published_revision,created_at)
                    VALUES(:job,:session,:previous,:previous,:revision,:request,'published',:revision,'now')""", params)
                service.db.execute("""INSERT INTO research_spirit_memory
                    (session_id,revision,content,artifacts,created_at,through_event,source_cut,job_id)
                    VALUES(:session,:revision,'{}','[]','now',:revision,:cut,:job)""", params)
        memory = dict(session_id=sid, revision=3, run_id=None, through_event=3, source_cut=cut, content={})
        newest = dict(id="source_3", spec=spec, kind="core")
        different_owner = dict(spec, scope={**spec["scope"], "workspace_id": "another"})
        captures = iter([({"snapshot_id": "capture_3"}, dict(revision=1, spec=different_owner, messages=[sample]))])
        full, = _run_events(newest, captures, {}, set(), coverage=NativeCoverage(service, sid, memory))
        self.assertEqual(full["content"], sample["content"])
        self.assertNotIn("represented_by", full)
        with patch.object(service.store, "one", wraps=service.store.one) as query:
            coverage = NativeCoverage(service, sid, memory)
            self.assertIsNone(coverage.match(dict(id="unpublished", spec=spec), sample))
            query.assert_not_called()
            captures = iter([({"snapshot_id": "earlier"}, dict(revision=0, spec=spec, messages=[sample])),
                             ({"snapshot_id": "capture_3"}, dict(revision=1, spec=spec, messages=[sample]))])
            event, = _run_events(newest, captures, {}, set(), coverage=coverage)
            self.assertEqual(event["source"]["read_ref"]["snapshot_id"], "earlier")
            self.assertEqual(event["represented_by"]["job_id"], "memory_3")
            self.assertEqual(event["selection"], "reference_only")
            self.assertIsNone(coverage.match(newest, dict(sample, is_error=True)))
            self.assertEqual(query.call_count, 1)
            self.assertIsNone(coverage.match(dict(id="source_1", spec=spec), sample))
            self.assertEqual(set(coverage.refs), {"source_3"})
            self.assertEqual([call.args[1]["job"] for call in query.call_args_list], ["memory_3", "memory_2"])

    def test_quoted_branch_distinguishes_omitted_arguments_from_an_empty_call(self):
        from aros_research.context.native_source import read_source, reference
        from aros_research.core.dispatch import observe
        from aros_research.source_tools import READ_SOURCE_TOOL
        from aros_research.spirit import branch_context
        from aros_research.spirit.observations import model_messages

        service, sid, run, _, _ = self.prepare_step()
        saved = {"message_id": "record", "role": "assistant", "content": [], "tool_calls": [
            {"tool_call_id": "save", "name": "write", "arguments": {"content": "Δ" * 20000}}]}
        empty = {"message_id": "check", "role": "assistant", "content": [], "tool_calls": [
            {"tool_call_id": "status", "name": "status", "arguments": {}}]}
        spec = json.loads(service.store.require("research_runs", run)["spec"])
        result = dict(role="tool", tool_call_id="save", message_id="saved",
                      content=[{"type": "text", "text": "α" * 10000}, {"type": "text", "text": "β" * 10000}])
        messages = [saved, result, empty, dict(role="tool", tool_call_id="status", message_id="checked", content=[])]
        snapshot = dict(spec=spec, revision=3, status="completed", messages=messages)
        observe(service, snapshot)
        source = dict(id=run, session_id=sid, status="completed", spec={"tools": [READ_SOURCE_TOOL]}, snapshot=snapshot)
        branch = dict(id="reply", source_run_id="parent", snapshot_id="base", session_id=sid, owns_pause=False)
        with patch.object(branch_context, "encode", wraps=branch_context.encode) as encoded:
            view, _ = branch_context.observations(service, source, branch, [])
        encoded_ids = {call.args[0].get("message_id") for call in encoded.call_args_list}
        self.assertFalse({"record", "saved"} & encoded_ids)
        refs = [reference({**view, "message_id": m["message_id"]}) for m in messages]
        quoted, reply, check, _ = model_messages(view, read_refs=refs)
        self.assertNotIn("arguments", quoted["tool_calls"][0])
        self.assertEqual(check["tool_calls"][0]["arguments"], {})
        for message, original in ((quoted, saved), (reply, result)):
            ref = json.loads(message["content"][0]["text"].split(": ", 1)[1])["ref"]
            self.assertEqual(json.loads(read_source(service, ref, caller=spec)["text"]), original)

    def test_merged_observation_survives_parent_completion_but_is_not_added_twice(self):
        from aros_research.context.step_events import read_steps
        from aros_research.context.native_source import read_source
        from aros_research.core.dispatch import observe

        service, sid, run, step, _ = self.prepare_step()
        spec = json.loads(service.store.require("research_runs", run)["spec"])
        parent = dict(spec=spec, status="running", revision=1, messages=spec["messages"], last_event_seq=1, turn_count=0)
        observe(service, parent)
        service.gateway = Mock()
        service.gateway.get.return_value = parent
        branch = service.branch(sid, run, "Check the reference voltage.")
        sub = json.loads(service.store.require("research_runs", branch["run_id"])["spec"])
        measurement = {"message_id": "measured", "role": "tool", "tool_call_id": "sensor",
                       "content": [{"type": "text", "text": "Supply is 12.4 V"}]}
        result = {"content": [{"type": "text", "text": "Measured the supply."}]}
        observe(service, dict(parent, spec=sub, status="completed", result=result, messages=sub["messages"] + [
            {"message_id": "probe", "role": "assistant", "tool_calls": [
                {"name": "read", "tool_call_id": "sensor", "arguments": {"path": "measurement.txt"}}]},
            measurement, dict(result, role="assistant", message_id="answer")]))
        service.merge_branch(branch["id"])
        command = {"id": "branch-result:" + branch["id"]}
        wire = service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id", command)
        service.db.execute("UPDATE research_outbox SET state='retained' WHERE command_id=:id", command)
        service.db.execute("UPDATE research_steps SET status='committed' WHERE id=:step", {"step": step})

        def observations():
            state = service.context_state(sid)
            return [event for _, events in read_steps(service, state, visible_conversation_ids=set())
                    for event in events if "12.4 V" in str(event.get("content"))]

        observe(service, dict(parent, status="completed", revision=2))
        missing, = observations()
        self.assertEqual(missing["kind"], "tool_result")
        ref = missing["source"]["read_ref"]
        self.assertEqual(ref["run_id"], branch["run_id"])
        self.assertEqual(json.loads(read_source(service, ref, caller=spec)["text"])["content"], measurement["content"])
        observe(service, dict(parent, status="completed", revision=3, messages=parent["messages"] + [json.loads(wire["payload"])]))
        delivered, = observations()
        self.assertEqual(delivered["kind"], "input_observation")

    def test_fork_reads_returned_tools_and_only_explicitly_delivered_branch_links(self):
        from aros_research.context.native_source import read_source
        from aros_research.context.step_events import read_steps
        from aros_research.core.dispatch import consume, observe
        from aros_research.source_tools import READ_SOURCE_TOOL

        for delivery, corrected in (("direct", False), ("retained", False), ("direct", True),
                                    ("organized", True), ("retained", True)):
            received = delivery != "retained"
            with self.subTest(delivery=delivery, corrected=corrected):
                service, sid, run, step, _ = self.prepare_step(tools=[READ_SOURCE_TOOL])
                spec = json.loads(service.store.require("research_runs", run)["spec"])
                parent = dict(spec=spec, status="running", revision=1, messages=spec["messages"], turn_count=0, last_event_seq=1)
                observe(service, parent)
                service.gateway = Mock(spec=["get", "capabilities", "snapshot_workspace", "restore_workspace"])
                service.gateway.get.return_value = parent
                service.gateway.capabilities.return_value = {"workspace_snapshots": True}
                service.gateway.snapshot_workspace.side_effect = lambda root, _: dict(relative_path=root, snapshot_id="files")
                service.gateway.restore_workspace.return_value = {}
                question = service.message(sid, "Check the calibration.")
                task = service.response_to_message(sid, question["id"])
                branch = service.store.require("research_branches", task["branch_id"])
                sub = json.loads(service.store.require("research_runs", branch["run_id"])["spec"])
                sample = [{"message_id": "probe", "role": "assistant", "content": [], "tool_calls": [
                    {"name": "read", "tool_call_id": "sensor", "arguments": {"path": "sample.txt"}}]},
                    {"message_id": "measured", "role": "tool", "tool_call_id": "sensor",
                     "content": [{"type": "text", "text": "1,2,3\n" * 3000 + "Exclude 5 K."}],
                     "provider_extensions": {"is_error": True}}]
                source = dict(parent, spec=sub, messages=sub["messages"] + sample)
                if received:
                    observe(service, source)
                    if corrected:
                        created = service.store.require("research_runs", sub["run_id"])["created_at"]
                        self._save_cut(service, sid, "archive", source, when=created)
                    else:
                        with service.store.transaction(sid):
                            service.store.preserve_native_snapshot(sid, sub["run_id"], 1)
                    source.update(context_version=1, messages=[])
                if corrected:
                    invalid = {"content": [{"type": "text", "text": '{"Method":"Main-Response","message":"'
                                + "1,2,3\n" * 3000 + 'Exclude "wet air" at 8 K.'}]}
                    observe(service, dict(source, revision=2, status="completed", result=invalid,
                        messages=source["messages"] + [dict(invalid, role="assistant", message_id="invalid")]))
                    consume(service, sub["run_id"])
                    final_id = service.store.require("research_branches", branch["id"])["run_id"]
                    self.assertNotEqual(final_id, sub["run_id"])
                    final = json.loads(service.store.require("research_runs", final_id)["spec"])
                    source = dict(parent, spec=final, messages=final["messages"])
                reply = {"content": [{"type": "text", "text": "See the calibration record."}]}
                observe(service, dict(source, revision=2, status="completed", result=reply,
                                      messages=source["messages"] + [dict(reply, role="assistant", message_id="answer")]))
                service.merge_branch(branch["id"])
                receipt = service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id",
                                            {"id": "branch-result:" + branch["id"]})
                wire = json.loads(receipt["payload"])
                answer = {"content": [{"type": "text", "text": json.dumps({"Deep-Reasoning": "Check limits.",
                    "Research-Relay": {"state": "Continue", "tx_task": "Measure", "rx_task": "Verify"}})}]}
                delivered = parent["messages"] + ([wire] if received else [])
                if delivery == "organized":
                    from aros_research.context.file_locations import MARKER
                    wire["content"].append({"type": "text", "text": MARKER + "{}"})
                    with service.store.transaction(sid):
                        service.db.execute("UPDATE research_outbox SET payload=:payload WHERE command_id=:id",
                            {"payload": json.dumps(wire), "id": "branch-result:" + branch["id"]})
                    self._save_cut(service, sid, "parent", dict(parent, revision=2, messages=delivered), when=created)
                    delivered = []
                observe(service, dict(parent, status="completed", revision=3, result=answer, messages=delivered))
                consume(service, run)
                child = fork(service, sid, step, command_id="child")
                caller = {"domain": {"session_id": child["id"]}, "scope": spec["scope"]}
                state = service.context_state(child["id"])
                events = [event for _, group in read_steps(service, state, visible_conversation_ids=set()) for event in group]
                result, = [event for event in events if event["kind"] in ("tool_result", "input_observation")]
                if corrected:
                    returned = json.loads(wire["content"][0]["text"].split("\n", 1)[1])
                    earlier = next(m for m in returned["messages"] if m["message_id"] == "invalid")
                    previous = json.loads(earlier["content"][0]["text"].split(": ", 1)[1])["ref"]
                    self.assertEqual(previous["run_id"], sub["run_id"])
                    if received:
                        self.assertEqual(result["content"], wire["content"])
                        page = read_source(service, previous, caller=caller, query="wet air", limit=80)
                        self.assertIn("at 8 K", page["text"])
                    else:
                        with self.assertRaises(KeyError):
                            read_source(service, previous, caller=caller)
                    with self.assertRaises(KeyError):
                        read_source(service, dict(previous, run_id=final_id, message_id="answer"), caller=caller)
                if received:
                    self.assertEqual(result["kind"], "input_observation")
                    returned = json.loads(result["content"][0]["text"].split("\n", 1)[1])
                    sent = next(m for m in returned["messages"] if m["message_id"] == "measured")
                    ref = json.loads(sent["content"][0]["text"].split(": ", 1)[1])["ref"]
                    self.assertIn("continuation_job_id" if corrected else "snapshot_id", ref)
                else:
                    self.assertEqual(result["kind"], "tool_result")
                    ref = result["source"]["read_ref"]
                self.assertEqual(ref["run_id"], sub["run_id"])
                if corrected and not received:
                    parent_events = read_steps(service, service.context_state(sid), visible_conversation_ids=set())
                    observation, = [m for _, group in parent_events for m in group if m["kind"] == "tool_result"]
                    self.assertEqual(observation["source"]["read_ref"], ref)
                original = json.loads(read_source(service, ref, caller=caller)["text"])
                self.assertEqual(original["content"], sample[1]["content"])
                self.assertTrue(original["is_error"])
                with self.assertRaises(KeyError):
                    read_source(service, dict(ref, revision=2, message_id="answer"), caller=caller)
                with self.assertRaises(KeyError):
                    read_source(service, ref, caller={**caller, "scope": dict(spec["scope"], user_id="other")})
                if corrected:
                    with service.store.transaction(sid):
                        service.db.execute("UPDATE research_runs SET parent_run_id=NULL WHERE id=:run", {"run": final_id})
                    with self.assertRaises(KeyError):
                        read_source(service, ref, caller=caller)

    def test_one_observation_survives_replacement_without_decoding_the_retained_prefix(self):
        from aros_research.context.native_source import read_source
        from aros_research.core.dispatch import observe

        service, sid, run, _, _ = self.prepare_step()
        spec = json.loads(service.store.require("research_runs", run)["spec"])
        ident = 'scan."光谱"/red'
        call = dict(role="assistant", message_id="call", content=[], tool_calls=[
            dict(name="read", tool_call_id="file", arguments={"message_id": ident, "data": "λ" * 200000})])
        observation = dict(role="tool", message_id=ident, tool_call_id="file",
                           content=[dict(type="text", text="peak 612 nm")])
        snapshot = dict(spec=spec, messages=[call, observation], status="running", revision=1,
                        last_event_seq=1, turn_count=1)
        observe(service, snapshot)
        ref = dict(kind="native_observation", run_id=run, revision=1, message_id=ident)
        with patch.object(json, "loads", wraps=json.loads) as decode:
            live = read_source(service, ref, caller=spec)
            self.assertLess(max(len(args[0]) for args, _ in decode.call_args_list), 4096)
        self.assertEqual(json.loads(live["text"])["content"], observation["content"])
        with service.store.transaction(sid):
            saved = service.store.preserve_native_snapshot(sid, run, 1)
        changed = dict(observation, content=[dict(type="text", text="new value")])
        observe(service, dict(snapshot, messages=[changed], revision=2, context_version=1))
        pinned = dict(ref, snapshot_id=saved)
        with patch.object(json, "loads", wraps=json.loads) as decode:
            for request in (ref, pinned):
                page = read_source(service, request, caller=spec, query="612", limit=32)
                self.assertEqual(page["ref"], pinned)
                self.assertIn("peak 612 nm", page["text"])
            self.assertLess(max(len(args[0]) for args, _ in decode.call_args_list), 4096)
        observe(service, dict(snapshot, messages=[changed, observation], revision=3))
        with self.assertRaises(KeyError):
            read_source(service, dict(ref, revision=3), caller=spec)

    def test_source_search_and_media_refs_use_the_same_saved_observation(self):
        from aros_research.core.dispatch import observe
        from aros_research.api import ResearchApplication
        from aros_research.tools import ResearchTools

        service, _, run, _, _ = self.prepare_step()
        spec = json.loads(service.store.require("research_runs", run)["spec"])
        audio = {"type": "audio", "source": {"media_type": "audio/wav", "uri": "data:audio/wav;base64,YQ=="}}
        message = {"role": "user", "message_id": "sample", "content": [
            {"type": "text", "text": "α" * 9000 + " Δ signal"}, audio]}
        snapshot = {"spec": spec, "messages": [message], "status": "running", "revision": 1,
                    "last_event_seq": 1, "turn_count": 0}
        observe(service, snapshot)
        service.gateway = Mock()
        service.gateway.get.return_value = snapshot
        saved = service.capture_snapshot(run)
        ref = {"kind": "native_observation", "run_id": run, "snapshot_id": saved["id"],
               "revision": 1, "message_id": "sample"}
        root = service.db.target.local_path.parent
        service.gateway.capabilities.return_value = {"tools": []}
        catalog = ResearchApplication(root, service.gateway).default_tools()
        caller = {"spec": {**spec, "tools": catalog}}
        self.assertIn("read_source", [tool["name"] for tool in catalog])
        reader = ResearchTools(root, service.gateway, service).handlers()["read_source"]

        def read(**args):
            result = reader(caller, {"tool_call_id": "read", "name": "read_source", "arguments": args})
            self.assertFalse(result["is_error"])
            return json.loads(result["content"][0]["text"]), result["content"][1:]

        match, _ = read(ref=ref, query="Δ signal", limit=32)
        page, _ = read(ref=ref, limit=16384)
        self.assertEqual(match["match_offset"], page["text"].index("Δ signal"))
        self.assertIn("Δ signal", match["text"])
        self.assertNotIn("base64", page["text"])
        selected = json.loads(page["text"])["content"][1]["native_ref"]
        self.assertEqual(selected, {**ref, "content_index": 1})
        self.assertEqual(read(ref=selected, original=True)[1], [audio])

    def test_retry_after_a_lost_restore_receipt_keeps_one_portable_destination(self):
        service, sid, run, step, checkpoint = self.prepare_step()
        service.gateway = Mock()
        service.gateway.restore_workspace.side_effect = ConnectionError
        checkpoint["workspace_snapshot"] = {"relative_path": "study", "snapshot_id": "files"}
        checkpoint["workspace_capture"] = {"command_id": "step-files:" + run,
                                           "relative_path": "study", "working_directory": "workspace"}
        with service.store.transaction(sid):
            service.db.execute("UPDATE research_steps SET status='committed',checkpoint=:checkpoint WHERE id=:id",
                               {"id": step, "checkpoint": json.dumps(checkpoint)})
        for path in (r"Projects\Grid #2", "./Projects/Grid #2/", "workspace:///Projects/Grid%20%232"):
            with self.assertRaises(ConnectionError):
                fork(service, sid, step, target_directory=path, command_id="new-grid")
        self.assertEqual([call.args for call in service.gateway.restore_workspace.call_args_list],
                         [("files", "Projects/Grid #2", "fork-files:new-grid")] * 3)
        with self.assertRaises(ValueError):
            fork(service, sid, step, target_directory="D:/Other", command_id="wrong-drive")
        self.assertEqual(service.gateway.restore_workspace.call_count, 3)

    def test_stale_snapshot_cannot_be_restored_by_replaying_a_pending_fork(self):
        service, sid, run, step, checkpoint = self.prepare_step()
        service.gateway = Mock()
        service.gateway.restore_workspace.side_effect = ConnectionError
        checkpoint["workspace_snapshot"] = {"relative_path": "study", "snapshot_id": "files"}
        def commit_files(source):
            checkpoint["workspace_capture"] = {"command_id": "step-files:" + source,
                                                "relative_path": "study", "working_directory": "."}
            with service.store.transaction(sid):
                service.db.execute("UPDATE research_steps SET status='committed',checkpoint=:checkpoint WHERE id=:id",
                                   {"id": step, "checkpoint": json.dumps(checkpoint)})
        commit_files(run)
        with self.assertRaises(ConnectionError):
            fork(service, sid, step, command_id="pending")
        commit_files("earlier")
        for command in ("pending", "fresh"):
            with self.assertRaisesRegex(ValueError, "earlier Run"):
                fork(service, sid, step, command_id=command)
        service.gateway.restore_workspace.assert_called_once()

    def test_mismatched_files_are_not_offered_as_current_or_archived_results(self):
        service, sid, run, step, checkpoint = self.prepare_step()
        db = service.db
        archived = {"source_run_id": run, "artifacts": [{"path": "temperature.csv"}, {"path": "sensor.csv"}],
                    "file_errors": [{"artifact_index": 1, "code": "missing", "snapshot_id": "files",
                                     "path": "study/sensor.csv", "snapshot_path": "sensor.csv"}],
                    "files": [{"artifact_index": 0, "mode": "snapshot", "snapshot_id": "files",
                               "path": "temperature.csv", "snapshot_path": "temperature.csv"}]}
        with service.store.transaction(sid):
            message = service.store.message(sid, "Agent1", [{"type": "text", "text": "Measured temperature"}],
                                             kind="response", step_id=step, source_run_id=run)
            outputs.associate(service, message, archived)
            checkpoint.update(workspace_snapshot={"snapshot_id": "files", "relative_path": "study"}, outputs=archived)
            db.execute("""UPDATE research_steps SET status='committed',checkpoint=:checkpoint,
                meta_trace=:meta,artifacts='[]',trace_record=:record WHERE id=:id""",
                {"id": step, "checkpoint": json.dumps(checkpoint), "meta": json.dumps({"Deep-Reasoning": "Result"}),
                 "record": json.dumps({"relay": {}, "outputs": archived})})
            source = step_explanations._freeze(service, service.store.require("research_sessions", sid),
                                               service.store.require("research_steps", step))
            db.execute("""INSERT INTO research_step_explanation_jobs
                (id,session_id,step_id,language,source_version,config_revision,state,text,created_at)
                VALUES('saved',:session,:step,'auto',:version,0,'available','Curve',:created)""",
                {"session": sid, "step": step, "version": source["version"], "created": source["created_at"]})
        for command, expected in [("step-files:previous", []), ("step-files:" + run, archived["files"]),
                                  ("legacy", archived["files"])]:
            checkpoint["workspace_capture"] = {"command_id": command}
            with service.store.transaction(sid):
                db.execute("UPDATE research_steps SET checkpoint=:checkpoint WHERE id=:id",
                           {"id": step, "checkpoint": json.dumps(checkpoint)})
            published = conversation(service, sid, message_ids=[message])["items"][0]["outputs"]
            full = step_view(service, sid, step)
            record = step_view(service, sid, step, view="record")
            for result in (published, full["outputs"], record["outputs"], full["checkpoint"]["outputs"]):
                self.assertEqual(result["files"], expected)
                self.assertEqual(result["artifacts"], archived["artifacts"])
                self.assertEqual(result.get("file_errors"), archived["file_errors"] if expected else None)
            self.assertEqual(bool(full["checkpoint"]["workspace_snapshot"]), bool(expected))
            self.assertNotIn("capture_command", record)
            self.assertEqual(tools.step_record(service, sid, 1)["outputs"], expected)
            self.assertEqual(bool(lineage.lineage(service, sid)["steps"][0]["outputs"]), bool(expected))
            retained = step_explanations.read_source(service, sid, step, source["version"])
            saved = retained["step"]["checkpoint"]["workspace_snapshot"]
            page = trajectory_export.read(service, sid)["steps"][-1]
            self.assertEqual(saved.get("snapshot_id"), "files" if expected else None)
            self.assertEqual(page["workspace_snapshot_id"], saved.get("snapshot_id"))
            self.assertEqual((page["workspace_snapshot_root"], saved["relative_path"]), ("study", "study"))
            manifest = next(json.loads(text) for path, text in trace_files._files(service, step, sid)
                            if path.endswith("/source.json"))
            self.assertEqual(bool(manifest["workspace_snapshot"]), bool(expected))
