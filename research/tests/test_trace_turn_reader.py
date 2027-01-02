import json
from io import BytesIO
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import Mock, patch
from urllib.parse import urlencode

from aros_research import session_projects, shared, support_results, trace_files, trace_native, trace_tools
from aros_research.api import ApiError, ResearchApplication
from aros_research.client import HarnessError, HttpHarnessClient
from aros_research.core.dispatch import admit_step, register_related_run
from aros_research.tools import ResearchTools
from aros_research.workspace_layout import model_location, tool_location


class SourcePageTests(TestCase):
    def test_legacy_initial_pages_keep_original_json_bytes(self):
        client = HttpHarnessClient()
        source = '[ "🔬λ原始", "\\u03bb" ]'.encode()
        with patch.object(client, "_json", side_effect=HarnessError(404, {"code": "http_error"})), \
                patch.object(client, "_open", side_effect=lambda path: BytesIO(source)) as request:
            output = bytearray()
            while True:
                page = client.read_input_page("a/b", offset=len(output), limit=1)
                self.assertEqual((page["offset"], page["offset_unit"], len(page["text"])), (len(output), "bytes", 1))
                output.extend(page["text"].encode())
                if page["next_offset"] is None:
                    break
                self.assertEqual(page["next_offset"], len(output))
            self.assertEqual(output, source)
            request.assert_called_with("/v1/runs/a%2Fb/initial-messages")
            for offset in (4, len(source), len(source) + 1):
                with self.assertRaises(ValueError):
                    client.read_input_page("a/b", offset=offset)

    def test_interrupted_legacy_input_cannot_look_like_the_last_page(self):
        from http.client import HTTPResponse

        source = '[{"role":"user","text":"λ🔬 Spectra"}]'.encode()

        def response(path):
            header = f"HTTP/1.1 200 OK\r\nContent-Length: {len(source)}\r\n\r\n".encode()
            stream = HTTPResponse(SimpleNamespace(makefile=lambda *args: BytesIO(header + source[:-5])))
            stream.begin()
            return stream

        client = HttpHarnessClient()
        with patch.object(client, "_json", side_effect=HarnessError(404, {"code": "http_error"})), \
                patch.object(client, "_open", side_effect=response):
            self.assertIsNotNone(client.read_input_page("a", limit=1)["next_offset"])
            for offset in (0, len(source) - 1):
                with self.assertRaises(HarnessError) as raised:
                    client.read_input_page("a", offset=offset)
                self.assertEqual(raised.exception.error["code"], "input_interrupted")

    def test_legacy_initial_messages_never_replace_event_or_denied_input(self):
        client = HttpHarnessClient()
        for event, status, code in ((7, 404, "http_error"), (None, 404, "not_found"), (None, 403, "http_error")):
            error = HarnessError(status, {"code": code})
            with patch.object(client, "_json", side_effect=error), patch.object(client, "_open") as request:
                with self.assertRaises(HarnessError) as raised:
                    client.read_input_page("a", event=event)
                self.assertIs(raised.exception, error)
                request.assert_not_called()

    def test_agent_pages_match_complete_json_across_escape_and_search_boundaries(self):
        from aros_research.context.native_source import json_page, text_page
        from aros_research.core.store import encode

        record = {"z": [None, True, 0.1], "samples": [{"x": i, "y": -i} for i in range(267)],
                  "body": "λ" * 8180 + 'test"\\\n' + "α" * 19000 + "end"}
        original = encode(record)
        for start in (1, 8180, 16382, len(original) - 25):
            for offset in (0, start, start + 1, len(original) + 1):
                for query in (None, original[start:start + 45], "absent"):
                    self.assertEqual(json_page(record, offset, 89, query),
                                     text_page(original, offset, 89, query))
        with self.assertRaises(ValueError):
            json_page(record, 0, 8, "")


class ParallelTurnExportTests(TestCase):
    def test_queued_input_keeps_one_reference_when_applied_after_reopen(self):
        message = {"role": "user", "message_id": "correction", "content": [{"type": "text", "text": "Check λ"}]}
        events = [{"run_id": "r", "seq": i, "kind": kind, "data": {"message": message}}
                  for i, kind in enumerate(("input_received", "message_added"), 1)]
        before, index = trace_native.render(None, events[:1], run_id="r", actor="Agent3", layout="compact")
        path = "Inputs/00000001-user.md"
        self.assertIn("queued", before["README.md"])
        self.assertIn("/input-page?event=1", before[path])
        after, index = trace_native.render(json.loads(json.dumps(index)), events[1:], run_id="r", actor="Agent3")
        self.assertEqual(set(after), {path, "README.md"})
        self.assertNotIn("queued", after["README.md"])
        self.assertEqual(after[path], "Check λ")
        self.assertEqual(index["inputs"], [{"path": path, "role": "user", "event": 1, "applied_event": 2}])
        self.assertEqual((before | after, index), trace_native.render(None, events, run_id="r", actor="Agent3", layout="compact"))

    def test_one_late_result_only_rewrites_the_requesting_turn_after_reopen(self):
        events = []

        def emit(kind, **data):
            events.append({"run_id": "r", "seq": len(events) + 1, "kind": kind, "data": data})

        def render(previous, batch):
            return trace_native.render(previous, batch, run_id="r", actor="Agent3", layout="compact")

        for i in range(1, 33):
            emit("turn_started", turn_id=f"t{i}", attempt_id=f"a{i}", turn_count=i)
            emit("message_added", turn_id=f"t{i}", attempt_id=f"a{i}", message={"role": "assistant",
                "content": [{"type": "text", "text": f"Sample {i}"}],
                "tool_calls": [{"name": "read", "tool_call_id": f"c{i}"}]})
        files, saved = render(None, events)
        self.assertEqual(len(files), 32)
        emit("tool_started", tool_call={"tool_call_id": "c2", "name": "read"})
        started, state = render(json.loads(json.dumps(saved)), events[-1:])
        self.assertEqual(set(started), {"Turn_2.md"})
        self.assertIn("read · running", started["Turn_2.md"])
        emit("tool_completed", result={"tool_call_id": "c2", "content": []})
        done, state = render(state, events[-1:])
        self.assertEqual(set(done), {"Turn_2.md"})
        self.assertIn("Sample 2", done["Turn_2.md"])
        self.assertIn("read · completed", done["Turn_2.md"])
        self.assertNotIn("t2", state["pages"])
        self.assertEqual(state["current_turn"], "t32")
        self.assertEqual(saved["tools"]["c2"]["status"], "requested")
        files.update(done)
        start = len(events)
        for i in reversed(range(1, 33)):
            if i != 2:
                emit("tool_completed", result={"tool_call_id": f"c{i}", "content": []})
        emit("completed")
        tail, state = render(state, events[start:])
        files.update(tail)
        self.assertEqual(state["pages"], {})
        self.assertEqual((files, state), render(None, events))


class TurnReaderTests(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.files, self.events, self.calls = {}, {}, {}
        self.gateway = SimpleNamespace(
            events=lambda run, after: self.events[run][after:],
            read_text=self.read_file, write_text=self.files.__setitem__,
            read_tool_call=Mock(side_effect=lambda run, call: self.calls[run, call]))
        self.app = ResearchApplication(self.root, self.gateway)
        self.service = self.enterContext(self.app.service())
        self.scope = {"user_id": "researcher", "workspace_id": "lab"}
        self.sid = self.session()
        self.service.start_loop(self.sid, include_snapshot=False)
        self.run = admit_step(self.service, self.sid, execution_allowed=True)
        self.spec = json.loads(self.service.store.require("research_runs", self.run)["spec"])
        self.reader = ResearchTools(self.root, self.gateway, self.service)

    def read_file(self, path):
        if path not in self.files:
            raise HarnessError(404, {"message": "File not found"})
        return self.files[path]

    def session(self, **locations):
        return self.service.create_session("Compare spectra", scope=self.scope, workspace_root=str(self.root),
            model={"model": "fixture"}, tools=[], sync_instruction_files=False, **locations)["id"]

    def export(self, run, calls, *, step_id=None):
        before = set(self.files)
        events = self.events[run] = []

        def emit(kind, **data):
            events.append({"seq": len(events) + 1, "run_id": run, "kind": kind, "data": data})

        emit("turn_started", turn_id="measurement", turn_count=1)
        for ident, name in calls:
            call = {"name": name, "arguments": {"file": ident}, "tool_call_id": ident}
            emit("tool_requested", **call)
            result = {"tool_call_id": ident, "content": [{"type": "text", "text": "波长 " * 1200 + ident}]}
            self.calls[run, ident] = {"call": call, "result": result, "run_id": run}
        for ident, _ in reversed(calls):
            emit("tool_completed", result=self.calls[run, ident]["result"])
        emit("completed")
        command = trace_files.enqueue_native(self.service, run_id=run, through_event=len(events), step_id=step_id)
        trace_files.advance(self.service, command)
        return next(key for key in self.files if key.endswith("Turn_1.md") and key not in before)

    def read(self, ref, caller=None, **options):
        response = self.reader.read_source({"spec": caller or self.spec}, {"tool_call_id": "lookup",
            "name": "read", "arguments": {"ref": ref, **options}})
        return json.loads(response["content"][0]["text"])

    def test_native_trace_replay_rechecks_the_owner_and_pending_deletion(self):
        service = self.service
        command = trace_files.enqueue_native(service, run_id=self.run, through_event=5)
        other = self.session()
        service.start_loop(other, include_snapshot=False)
        another = admit_step(service, other, execution_allowed=True)
        foreign_step = service.store.require("research_runs", another)["step_id"]
        with self.assertRaises(KeyError):
            trace_files.enqueue_native(service, run_id=self.run, step_id="missing", through_event=9)
        with self.assertRaisesRegex(ValueError, "Step belongs to another Session"):
            trace_files.enqueue_native(service, run_id=self.run, step_id=foreign_step, through_event=9)
        with self.assertRaisesRegex(ValueError, "trace belongs to another Session"):
            trace_files.enqueue_native(service, run_id=self.run, target_session_id=other, through_event=9)
        with service.store.transaction(self.sid):
            with patch.object(service.store, "one", wraps=service.store.one) as reads:
                self.assertEqual(trace_files.enqueue_native(service, run_id=self.run, through_event=4), command)
            self.assertLessEqual(reads.call_count, 2)
            service.db.execute("""INSERT INTO research_purges(command_id,kind,id,revision,scope,created_at)
                SELECT 'purge','session',id,1,scope,created_at FROM research_sessions WHERE id=:id""", {"id": self.sid})
            service.db.execute("INSERT INTO research_purge_sessions(session_id,command_id) VALUES(:id,'purge')",
                               {"id": self.sid})
            self.assertIsNone(trace_files.enqueue_native(service, run_id=self.run, through_event=10))
        saved = service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id", {"id": command})
        self.assertEqual(json.loads(saved["payload"])["through_event"], 5)

    def test_owner_can_open_a_registered_runs_first_input_before_file_export(self):
        self.gateway.get = Mock(side_effect=AssertionError("loaded the whole Run"))
        self.gateway.read_input_page = Mock(return_value={"text": "波🌐"})
        route = f"/v1/research/sessions/{self.sid}/trace-input?" + urlencode(
            {"run_id": self.run, "offset": 19, "limit": 2})
        self.assertEqual(self.app.dispatch("GET", route)["text"], "波🌐")
        self.gateway.read_input_page.assert_called_once_with(self.run, event=None, offset=19, limit=2)
        self.gateway.read_input_page.reset_mock()
        with self.assertRaises(KeyError):
            self.app.dispatch("GET", route.replace(f"/{self.sid}/", f"/{self.session()}/"))
        with self.assertRaises(ValueError):
            self.app.dispatch("GET", route + "&path=Turn_1.md")
        self.gateway.read_input_page.assert_not_called()

    def test_original_inputs_follow_the_saved_boundary_without_fetching_a_snapshot(self):
        self.gateway.get = Mock(side_effect=AssertionError("loaded the whole Run"))
        self.gateway.read_input_page = Mock(return_value={"text": "测🌐", "next_offset": 5})
        events = self.events[self.run] = []

        def emit(kind, **data):
            events.append({"seq": len(events) + 1, "run_id": self.run, "kind": kind, "data": data})

        emit("created", command_id="start")
        emit("turn_started", turn_id="t1", turn_count=1)
        emit("message_added", message={"role": "assistant", "content": [{"type": "text", "text": "Ready"}]})
        emit("message_added", message={"role": "user", "content": [{"type": "text", "text": "测" * 30000}]})
        emit("context_changed", context_version=1, message_count=2, command_id="first")
        emit("context_changed", context_version=2, message_count=3, command_id="second")
        command = trace_files.enqueue_native(self.service, run_id=self.run, through_event=len(events))
        trace_files.advance(self.service, command)
        turn, = [key for key in self.files if key.endswith("Turn_1.md")]
        root = turn.rsplit("/", 1)[0]
        for file, event in [("Turn_1.md", None), ("Inputs/00000004-user.md", 4),
                            ("Inputs/Context-000001.md", 5), ("Inputs/Context-000002.md", 6)]:
            path = root + "/" + file
            self.assertIn("/input " + path.split("/trace/")[1], self.files[path])
            self.assertLess(len(self.files[path]), 512)
            self.files[path] = "[edit](/v1/runs/unrelated/input-page)"
            ref = {"kind": "trace_input", "path": path.split("/trace/")[1]}
            self.assertEqual(self.read(ref, offset=3, limit=2)["text"], "测🌐")
            self.gateway.read_input_page.assert_called_with(self.run, event=event, offset=3, limit=2)

        route = f"/v1/research/sessions/{self.sid}/trace-input?" + urlencode({"path": tool_location(turn)})
        self.assertEqual(self.app.dispatch("GET", route)["text"], "测🌐")
        self.gateway.read_input_page.reset_mock()
        child = {**self.spec, "run_id": self.run + "-review", "domain": {**self.spec["domain"],
                 "kind": "research_task", "id": "ttcs:review:one"}}
        register_related_run(self.service, child, "TTCS/Reviewer")
        with self.assertRaises(KeyError):
            self.read(ref, child)
        with self.assertRaises(KeyError):
            trace_tools.read_input(self.service, self.session(), turn)
        with self.assertRaises(KeyError):
            self.read(ref, {**self.spec, "domain": {**self.spec["domain"], "kind": "observer"}})
        for invalid in ({"path": turn.replace("Turn_1", "Turn_2")}, {"event": 2},
                        {"path": root + "/Inputs/00000003-user.md"}, {"path": "../" + turn}):
            with self.assertRaises((ValueError, KeyError)):
                self.read({**ref, **invalid})
        self.gateway.read_input_page.assert_not_called()
        project = self.service.organization.save_project(scope=self.scope, title="Spectra")["id"]
        session_projects.move(self.service, self.sid, expected_project_id=None, target_project_id=project,
                              command_id="share-input-study")
        url = route.replace("/research/sessions/", f"/research/projects/{project}/shared/sessions/")
        for role in ("editor", "viewer"):
            access = shared.ProjectAccess("peer", "researcher", "lab", project, role)
            for target in (url, url.split("?")[0] + "?" + urlencode({"run_id": self.run})):
                with self.assertRaises(ApiError) as error:
                    self.app.dispatch("GET", target, project_access=access)
                self.assertEqual(error.exception.status, 403)
        self.gateway.read_input_page.assert_not_called()
        owner = shared.ProjectAccess("researcher", "researcher", "lab", project, "owner")
        self.assertEqual(self.app.dispatch("GET", url, project_access=owner)["text"], "测🌐")

    def test_first_input_keeps_stream_buffers_in_storage_and_accepts_older_indexes(self):
        path = self.export(self.run, [("read-blue", "read")])
        command = {"cmd": f"trace-native:{self.sid}:{self.run}"}
        state = json.loads(self.service.store.one(
            "SELECT payload FROM research_outbox WHERE command_id=:cmd", command)["payload"])
        index = state["projection"]
        index["created_event"] = 1
        first = index["initial_turn"] = 'a/b."科学"'
        turn = index["turns"].pop("measurement")
        index["turns"] = {"earlier-key": {**turn, "ordinal": 2, "directory": "Turn_2"}, first: turn}
        index["pages"] = {"active": {"output.md": "波" * 200000}}
        self.gateway.read_input_page = Mock(return_value={"text": "initial"})
        for legacy in (False, True):
            if legacy:
                index.pop("initial_turn")
            self.service.db.execute("UPDATE research_outbox SET payload=:payload WHERE command_id=:cmd",
                                    {**command, "payload": json.dumps(state, ensure_ascii=False)})
            with patch.object(json, "loads", wraps=json.loads) as decode:
                self.assertEqual(trace_tools.read_input(self.service, self.sid, path)["text"], "initial")
                self.assertLess(max(len(args[0]) for args, _ in decode.call_args_list), 4096)
            with self.assertRaises(KeyError):
                trace_tools.read_input(self.service, self.sid, path.replace("Turn_1", "Turn_2"))

    def test_late_input_reads_only_its_event_and_rejects_ambiguous_paths(self):
        path = self.export(self.run, [("measure", "read")])
        command = {"cmd": f"trace-native:{self.sid}:{self.run}"}
        saved = json.loads(self.service.store.one(
            "SELECT payload FROM research_outbox WHERE command_id=:cmd", command)["payload"])
        index = saved["projection"]
        index["inputs"] = [{"path": f"Inputs/{i:08d}-user.md", "event": i} for i in range(1, 1001)]
        index["contexts"] = {str(i): {"path": f"Inputs/Context-{i:06d}.md", "event": i + 1000} for i in range(501)}
        index["created_event"] = 1
        index.pop("initial_turn")
        index["turns"]["last"] = {"directory": "Turn_2", "ordinal": 2, "page_available": True,
                                  "tool_ids": ["unrelated"] * 1000}
        self.gateway.read_input_page = Mock(side_effect=lambda run, **args: args["event"])

        def save():
            self.service.db.execute("UPDATE research_outbox SET payload=:payload WHERE command_id=:cmd",
                                    {**command, "payload": json.dumps(saved)})

        save()
        root = path.rsplit("/", 1)[0]
        for page, event in (("Turn_1.md", None), ("Inputs/Context-000000.md", None),
                            ("Inputs/Context-000500.md", 1500), ("Inputs/00001000-user.md", 1000)):
            with self.subTest(page=page), patch.object(json, "loads", wraps=json.loads) as decode:
                self.assertEqual(trace_tools.read_input(self.service, self.sid, root + "/" + page), event)
                self.assertLess(max(len(args[0]) for args, _ in decode.call_args_list), 4096)
        index["inputs"].append({"path": "Inputs/Context-000500.md", "event": 1501})
        index["inputs"][0]["event"] = 0
        index["turns"]["measurement"]["page_available"] = False
        save()
        for page in ("Inputs/Context-000500.md", "Inputs/00000001-user.md", "Turn_1.md", "Turn_2.md"):
            with self.assertRaises(KeyError):
                trace_tools.read_input(self.service, self.sid, root + "/" + page)
        self.assertEqual(self.gateway.read_input_page.call_count, 4)

    def test_pending_capture_blocks_only_its_own_native_export_after_reopen(self):
        service = self.service
        events = self.events[self.run] = []
        for kind, data in (("created", {}), ("turn_started", {"turn_id": "scan", "turn_count": 1}),
                           ("model_delta", {"text_delta": "λ\x00β"}), ("model_delta", {"text_delta": " recovered"}),
                           ("completed", {})):
            events.append({"run_id": self.run, "seq": len(events) + 1, "kind": kind, "data": data})
        first = trace_files.enqueue_native(service, run_id=self.run, through_event=3)
        trace_files.advance(service, first)
        trace_files.enqueue_native(service, run_id=self.run, through_event=5)
        other = self.session()
        service.start_loop(other, include_snapshot=False)
        second = admit_step(service, other, execution_allowed=True)
        self.events[second] = [{**e, "run_id": second} for e in events]
        parallel = trace_files.enqueue_native(service, run_id=second, through_event=5)
        with self.app.service() as reopened:
            reopened.db.execute("UPDATE research_runs SET status='completed',consumed=0 WHERE id=:id", {"id": self.run})
            ready = trace_files.pending(reopened, ready_only=True)
            self.assertIn(parallel, ready)
            self.assertNotIn(first, ready)
            self.assertIsNone(trace_files.advance(reopened, first))
            self.assertEqual(trace_files.advance(reopened, parallel)["state"], "done")
            reopened.db.execute("UPDATE research_runs SET consumed=1 WHERE id=:id", {"id": self.run})
            self.assertIn(first, trace_files.pending(reopened, ready_only=True))
            self.assertEqual(trace_files.advance(reopened, first)["state"], "done")
        turns = [body for path, body in self.files.items() if path.endswith("/Turn_1.md")]
        self.assertEqual(len(turns), 2)
        for body in turns:
            self.assertIn("λ\x00β recovered", body)

    def test_tool_page_resolves_one_published_owner_without_copying_active_output(self):
        call = 'scan."颜色"/blue'
        path = self.export(self.run, [(call, "read")])
        command = {"cmd": f"trace-native:{self.sid}:{self.run}"}
        state = json.loads(self.service.store.one(
            "SELECT payload FROM research_outbox WHERE command_id=:cmd", command)["payload"])
        index = state["projection"]
        index["pages"] = {"active": {"output.md": "波" * 200000}}

        def save():
            self.service.db.execute("UPDATE research_outbox SET payload=:payload WHERE command_id=:cmd",
                                    {**command, "payload": json.dumps(state, ensure_ascii=False)})
        save()
        with patch.object(json, "loads", wraps=json.loads) as decode:
            self.assertEqual(trace_tools.read_turn(self.service, self.sid, path, 1), self.calls[self.run, call])
            self.assertLess(max(len(args[0]) for args, _ in decode.call_args_list), 4096)
        self.gateway.read_tool_call.reset_mock()
        index["turns"]["other"] = index["turns"]["measurement"]
        save()
        with self.assertRaises(KeyError):
            trace_tools.read_turn(self.service, self.sid, path, 1)
        del index["turns"]["other"]
        index["tools"][call]["turn"] = "other"
        save()
        with self.assertRaises(KeyError):
            trace_tools.read_turn(self.service, self.sid, path, 1)
        self.gateway.read_tool_call.assert_not_called()

    def test_parallel_results_follow_request_order_and_page_without_the_file_body(self):
        path = self.export(self.run, [("blue", "read"), ("red", "read")])
        self.assertIn("2. read · completed", self.files[path])
        self.assertNotIn("波长", self.files[path])
        self.files[path] = "Edited Markdown cannot change the saved call."
        ref = {"kind": "trace_tool", "path": path.split("/trace/")[1], "call": 2}
        offset, text = 0, ""
        while offset is not None:
            page = self.read(ref, offset=offset, limit=511)
            text += page["text"]
            offset = page["next_offset"]
        self.assertEqual(json.loads(text)["result"], self.calls[self.run, "red"]["result"])
        self.assertIn("波长", self.read(ref, query="波长", limit=20)["text"])
        for alias in (path, path.replace("/", "\\"), "trace/" + ref["path"], tool_location(path)):
            target = f"/v1/research/sessions/{self.sid}/tool-history/turn?" + urlencode({"path": alias, "call": 1})
            self.assertEqual(self.app.dispatch("GET", target), self.calls[self.run, "blue"])
        tail = ["sessions", self.sid, "tool-history", "turn"]
        self.assertTrue(shared._allowed("GET", tail))
        self.assertFalse(shared._allowed("POST", tail))

    def test_no_fallback_to_other_sessions_observers_or_unpublished_calls(self):
        path = self.export(self.run, [("blue", "read")])
        other = self.session()
        with self.assertRaises(KeyError):
            trace_tools.read_turn(self.service, other, path, 1)
        ref = {"kind": "trace_tool", "path": path, "call": 1}
        for changes in ({"path": "../" + path}, {"call": True}, {"call": 0}, {"call": 2},
                        {"path": path.replace("Turn_1", "Turn_2")}, {"path": path.replace(self.sid, other)}):
            with self.assertRaises((KeyError, ValueError)):
                self.read({**ref, **changes})
        for domain in ({"kind": "observer"}, {"session_id": other}):
            with self.assertRaises(KeyError):
                self.read(ref, {**self.spec, "domain": {**self.spec["domain"], **domain}})
        self.gateway.read_tool_call.assert_not_called()

    def test_terminal_pages_preserve_multibyte_tool_io(self):
        path = self.export(self.run, [("blue", "read")])
        record = self.calls[self.run, "blue"]
        record["call"]["arguments"]["input"] = "测量🔬\n" * 5600
        record["result"]["content"][0]["text"] = "波长 µm" * 7800
        base = f"/v1/research/sessions/{self.sid}/tool-history/turn?" + urlencode({"path": path, "call": 1})
        offset, pages = 0, []
        while offset is not None:
            page = self.app.dispatch("GET", base + f"&offset={offset}")
            self.assertNotIn("result", page)
            size = len(page["text"].encode())
            self.assertLessEqual(size, 32768)
            self.assertGreater(size, 0)
            pages.append(page["text"])
            if page["next_offset"] is not None:
                self.assertEqual(page["next_offset"], offset + size)
            offset = page["next_offset"]
        self.assertGreater(len(pages), 3)
        args, result = "".join(pages).removeprefix("Arguments\n").split("\n\nResult\n")
        self.assertEqual(json.loads(args), record["call"]["arguments"])
        self.assertEqual(json.loads(result), record["result"])
        for invalid in (-1, len("".join(pages).encode()), len(args.split("测")[0].encode()) + len("Arguments\n") + 1):
            with self.assertRaises(ValueError):
                trace_tools.display_page(record, invalid)

    def test_numbered_and_turn_pages_use_the_same_saved_call_after_session_authorization(self):
        path = self.export(self.run, [("blue", "read")])
        record = self.calls[self.run, "blue"]
        record["result"]["content"][0]["text"] = "λ🔬" * 23000
        first = trace_tools.display_page(record, 0)
        expected = trace_tools.display_page(record, first["next_offset"])
        # A new Host serves only the page. Older Hosts ignore display_offset.
        native = {k: v for k, v in expected.items() if k != "related_traces"}
        self.gateway.read_tool_page = Mock(side_effect=[native, record])
        url = f"/v1/research/sessions/{self.sid}/tool-history/"
        by_number = f"{self.run}/blue?offset={first['next_offset']}"
        by_turn = "turn?" + urlencode({"path": path, "call": 1, "offset": first["next_offset"]})
        other = self.session()
        with self.assertRaises(KeyError):
            trace_tools.read(self.service, other, self.run, "blue", offset=0)
        self.gateway.read_tool_page.assert_not_called()
        for target in (by_number, by_turn):
            self.assertEqual(self.app.dispatch("GET", url + target), expected)
            self.gateway.read_tool_page.assert_called_with(self.run, "blue", first["next_offset"])
        self.assertEqual(self.gateway.read_tool_page.call_count, 2)
        self.gateway.read_tool_call.assert_not_called()
        self.assertEqual(self.app.dispatch("GET", url + by_number.split("?")[0]), record)

    def test_agent_reads_character_windows_only_after_resolving_the_session(self):
        path = self.export(self.run, [("blue", "read")])
        ref = {"kind": "trace_tool", "path": path, "call": 1}
        expected = self.read(ref, offset=701, limit=89)
        self.gateway.read_tool_call.reset_mock()
        window = {key: expected[key] for key in ("offset", "text", "total_characters", "next_offset")}
        self.gateway.read_tool_source = Mock(side_effect=[
            {"name": "read", "source_page": window}, self.calls[self.run, "blue"]])
        with self.assertRaises(KeyError):
            trace_tools.read(self.service, self.session(), self.run, "blue", source=(701, 89))
        self.gateway.read_tool_source.assert_not_called()
        for _ in range(2):
            self.assertEqual(self.read(ref, offset=701, limit=89), expected)
            self.gateway.read_tool_source.assert_called_with(self.run, "blue", 701, 89)
        self.gateway.read_tool_call.assert_not_called()
        self.assertIn("blue", self.read(ref, query="blue")["text"])
        self.gateway.read_tool_call.assert_called_once_with(self.run, "blue")

    def test_summary_is_explicit_and_keeps_original_and_paged_reads_separate(self):
        self.export(self.run, [("blue", "read")])
        original = self.calls[self.run, "blue"]
        summary = {"record": {**original, "result": {"content": []}}, "partial": True}
        self.gateway.read_tool_summary = Mock(side_effect=[summary, original])
        url = f"/v1/research/sessions/{self.sid}/tool-history/{self.run}/blue"
        other = self.session()
        with self.assertRaises(KeyError):
            trace_tools.read(self.service, other, self.run, "blue", summary=True)
        self.gateway.read_tool_summary.assert_not_called()
        self.assertEqual(self.app.dispatch("GET", url + "?view=summary"), summary)
        self.assertEqual(self.app.dispatch("GET", url + "?view=summary"), original)
        self.gateway.read_tool_call.assert_not_called()
        self.assertEqual(self.app.dispatch("GET", url), original)
        self.assertEqual(self.app.dispatch("GET", url + "?view=summary&offset=0"),
                         trace_tools.display_page(original, 0))
        self.assertEqual(self.gateway.read_tool_summary.call_count, 2)

    def test_a_single_long_field_is_escaped_lazily_without_changing_page_offsets(self):
        class Observed(str):
            def __getitem__(self, key):
                if isinstance(key, slice):
                    slices.append((key.start, key.stop))
                return super().__getitem__(key)

        slices = []
        field = Observed(('λ"\\\n\t🔬\x00' * 18000) + 'end')
        arguments = {"input": [None, 0, {}, True, [], 1.5]}
        result = {"a": [{"sample": field}], "λ": "second", "is_error": True}
        record = {"call": {"name": "read", "arguments": arguments}, "result": result}
        page = trace_tools.display_page(record, 0)
        self.assertTrue(page["is_error"])
        self.assertTrue(slices)
        self.assertLess(slices[-1][1], len(field))
        pages = [page["text"]]
        while page["next_offset"] is not None:
            page = trace_tools.display_page(record, page["next_offset"])
            self.assertTrue(page["is_error"])
            pages.append(page["text"])
        expected = ("Arguments\n" + json.dumps(arguments, indent=2, ensure_ascii=False) +
                    "\n\nResult\n" + json.dumps(result, indent=2, ensure_ascii=False))
        self.assertEqual("".join(pages), expected)

    def test_full_final_page_has_no_spurious_continuation(self):
        record = {"call": {"name": "read", "arguments": {}}, "result": ""}
        overhead = len(trace_tools.display_page(record, 0)["text"].encode())
        record["result"] = "a" * (32768 - overhead)
        page = trace_tools.display_page(record, 0)
        self.assertEqual(len(page["text"].encode()), 32768)
        self.assertIsNone(page["next_offset"])
        record["result"] += "🔬"
        page = trace_tools.display_page(record, 0)
        self.assertEqual(trace_tools.display_page(record, page["next_offset"])["text"], '🔬"')

    def test_auxiliary_filed_under_a_step_without_owning_it(self):
        child = "auxiliary"
        domain = {**self.spec["domain"], "kind": "research_task", "id": "job", "step_id": None}
        register_related_run(self.service, {**self.spec, "domain": domain, "run_id": child}, "Knowledge")
        path = self.export(child, [("scan", "read")], step_id=self.spec["domain"]["step_id"])
        self.assertIn("/Step_1/", path)
        self.assertEqual(trace_tools.read_turn(self.service, self.sid, path, 1), self.calls[child, "scan"])

    def test_shared_viewer_copilot_remains_read_only_in_a_reopened_worker(self):
        from aros_research.observers import copilot

        project = self.service.organization.save_project(scope=self.scope, title="Calibration")["id"]
        session_projects.move(self.service, self.sid, expected_project_id=None, target_project_id=project,
                              command_id="share-for-review")
        self.service.db.execute("UPDATE research_runs SET status='running' WHERE id=:run", {"run": self.run})
        tools = [{"name": name, "description": name, "input_schema": {"type": "object"}}
                 for name in ("read", "write", "edit")]
        main = {**self.spec, "tools": tools, "allowed_tools": ["read", "write", "edit"], "external_tools": []}
        self.gateway.get = Mock(return_value={"spec": main, "messages": main["messages"],
                                             "revision": 1, "status": "running"})
        self.gateway.create = Mock(side_effect=lambda spec, command: {
            "spec": spec, "status": "completed", "revision": 1, "messages": spec["messages"],
            "result": {"content": [{"type": "text", "text": "Check the reference spectrum."}]}})
        self.gateway.ensure_directory = Mock()
        self.gateway.usage = Mock(return_value={})
        url = f"/v1/research/projects/{project}/shared/sessions/{self.sid}/copilot"

        def ask(actor, role, command):
            return self.app.dispatch("POST", url, {"text": "What needs checking?", "command_id": command},
                project_access=shared.ProjectAccess(actor, "researcher", "lab", project, role))["answer"]["id"]

        question = ask("reader", "viewer", "read-only")
        self.assertEqual(ask("reader", "viewer", "read-only"), question)
        with self.app.service() as worker:
            answer = copilot.advance(worker, question)
        self.assertEqual(answer["content"], "Check the reference spectrum.")
        spec = self.gateway.create.call_args.args[0]
        self.assertEqual(set(spec["allowed_tools"]), {"read", "research_read"})
        self.assertEqual({tool["name"] for tool in spec["tools"]}, {"read", "research_read"})
        self.assertEqual(spec["write_scope"]["roots"], [])
        self.gateway.ensure_directory.assert_not_called()

        edit = ask("collaborator", "editor", "edit")
        with self.app.service() as worker:
            self.assertEqual(copilot.advance(worker, edit)["state"], "complete")
        spec = self.gateway.create.call_args.args[0]
        self.assertEqual(set(spec["allowed_tools"]), {"read", "write", "edit", "research_read"})
        scratch, = spec["write_scope"]["roots"]
        self.assertTrue(scratch.startswith(f"Sessions/{self.sid}/memory/copilot/"))
        self.gateway.ensure_directory.assert_called_once_with(scratch)

        # A subsequent question by the same person may inherit an editor's
        # prefix, but its tools must follow the new request.
        prior = {"spec": spec, "messages": spec["messages"], "revision": 1, "status": "completed"}
        first = self.gateway.get.return_value
        self.gateway.get.side_effect = lambda run: first if run == self.run else prior
        follow = ask("collaborator", "viewer", "follow-up")
        with self.app.service() as worker:
            self.assertEqual(copilot.advance(worker, follow)["state"], "complete")
        follow_spec = self.gateway.create.call_args.args[0]
        self.assertEqual(set(follow_spec["allowed_tools"]), {"read", "research_read"})
        self.assertEqual(follow_spec["write_scope"]["roots"], [])
        self.assertIn("read-only", follow_spec["messages"][-1]["content"][0]["text"])
        self.gateway.ensure_directory.assert_called_once_with(scratch)

        prior = {**prior, "spec": follow_spec, "messages": follow_spec["messages"]}
        restored = ask("collaborator", "editor", "restored")
        with self.app.service() as worker:
            self.assertEqual(copilot.advance(worker, restored)["state"], "complete")
        restored_spec = self.gateway.create.call_args.args[0]
        self.assertEqual(restored_spec["write_scope"]["roots"], [scratch])
        self.assertEqual(set(restored_spec["allowed_tools"]), set(spec["allowed_tools"]))

    def test_moving_project_changes_viewer_access_without_rewriting_the_run(self):
        path = self.export(self.run, [("blue", "read")])
        original = self.calls[self.run, "blue"]
        first, second = [self.service.organization.save_project(scope=self.scope, title=title)["id"]
                         for title in ("Spectrometer", "Publication")]

        def lookup(project):
            access = shared.ProjectAccess("colleague", "researcher", "lab", project, "viewer")
            base = f"/v1/research/projects/{project}/shared/sessions/{self.sid}/tool-history/turn?"
            return self.app.dispatch("GET", base + urlencode({"path": path, "call": 1}), project_access=access)

        session_projects.move(self.service, self.sid, expected_project_id=None, target_project_id=first,
                              command_id="share-study")
        self.assertEqual(lookup(first), original)
        session_projects.move(self.service, self.sid, expected_project_id=first, target_project_id=second,
                              command_id="move-study")
        with self.assertRaises(ApiError) as denied:
            lookup(first)
        self.assertEqual(denied.exception.status, 404)
        self.gateway.read_tool_call.assert_called_once()
        self.assertEqual(lookup(second), original)
        page = self.read({"kind": "trace_tool", "path": path, "call": 1})
        self.assertEqual(json.loads(page["text"])["result"], original["result"])

    def test_parent_receipt_finds_only_its_published_background_child(self):
        path = self.export(self.run, [("lookup", "knowledge"), ("other", "knowledge")])
        child = "saved-child"
        register_related_run(self.service, {**self.spec, "run_id": child,
            "domain": {**self.spec["domain"], "kind": "research_task", "id": "research-job"}}, "Knowledge")
        support_results.register(self.service, "knowledge", "task", session_id=self.sid,
                                 origin_run_id=self.run, tool_call_id="lookup")
        support_results.publish(self.service, "knowledge", "task", {"run_id": child}, source_version="final")
        self.assertNotIn("related_traces", trace_tools.read_turn(self.service, self.sid, path, 1))
        child_path = self.export(child, [("paper", "read")])
        folder = path.rsplit("/", 1)[0]
        for cwd in (self.spec["working_directory"], ".", "Optics/测量/run",
                    folder.rsplit("/", 1)[0], folder, tool_location(folder)):
            caller = {**self.spec, "working_directory": cwd}
            parent = {"kind": "trace_tool", "path": model_location(path, cwd), "call": 1}
            linked, = self.read(parent, caller)["related_traces"]
            self.assertEqual(linked, model_location(child_path, cwd))
            result = self.read({**parent, "path": linked}, caller)
            self.assertEqual(json.loads(result["text"])["result"], self.calls[child, "paper"]["result"])
            self.assertEqual(result["requested_by"], parent)
            original = self.read(result["requested_by"], caller)
            self.assertEqual(json.loads(original["text"])["arguments"], {"file": "lookup"})
            short = child_path.split("/trace/")[1]
            self.assertEqual(self.read({**parent, "path": short}, caller)["text"], result["text"])
        self.assertNotIn("related_traces", trace_tools.read_turn(self.service, self.sid, path, 2))
        child_record = trace_tools.read_turn(self.service, self.sid, child_path, 1)
        ref = {"kind": "trace_tool", "path": path, "call": 1}
        self.gateway.read_tool_summary = lambda run, call: {"record": self.calls[run, call], "partial": False}
        parent_summary = trace_tools.read(self.service, self.sid, self.run, "lookup", summary=True)
        child_summary = trace_tools.read(self.service, self.sid, child, "paper", summary=True)
        self.assertEqual(parent_summary["related_traces"], [child_path])
        self.assertEqual(child_summary["requested_by"], ref)
        self.assertEqual(child_record, {**self.calls[child, "paper"], "requested_by": ref})
        self.assertEqual(trace_tools.display_page(child_record, 0)["requested_by"], ref)

    def test_saved_submission_links_published_scaling_runs_in_both_directions(self):
        parent = self.export(self.run, [("first", "read"), ("launch", "ttcs")])
        task = self.run + ":launch"
        support_results.register(self.service, "ttcs", task, session_id=self.sid,
                                 origin_run_id=self.run, tool_call_id="launch")
        paths = {}
        for run, branch in [("b", "team:1"), ("a", "team:2"), ("unreported", "extra")]:
            register_related_run(self.service, {**self.spec, "run_id": run,
                "domain": {**self.spec["domain"], "kind": "research_task", "id": f"ttcs:{task}:{branch}"}},
                "TTCS/Verifier")
            paths[run] = self.export(run, [("local", "read")])
        original = self.calls[self.run, "launch"]
        self.assertEqual(trace_tools.read_turn(self.service, self.sid, parent, 2), original)
        # A partial report cannot close an assignment.
        support_results.report_ttcs(self.service, task, "team:1", "b", "report", "First observation")
        self.assertEqual(trace_tools.read_turn(self.service, self.sid, parent, 2), original)
        receipt = {"task_id": task, "terminal": True, "status": "completed",
            "branches": [{"status": "completed"}, {"status": "completed"}],
            "runs": [{"trace_ref": {"kind": "ttcs_run", "run_id": "a", "task_id": task}},
                     {"run_id": "b"}, {"run_id": "b"},
                     {"trace_ref": {"kind": "ttcs_run", "run_id": "unreported", "task_id": task + ":other"}}]}
        support_results.publish(self.service, "ttcs", task, receipt, source_version="complete")
        saved = trace_tools.read_turn(self.service, self.sid, parent, 2)
        self.assertEqual(saved["scaling_result"], {"status": "completed", "completed": 2, "total": 2})
        self.assertEqual(saved["result"], original["result"])
        self.assertEqual(saved["related_traces"], [paths["a"], paths["b"]])
        self.assertNotIn("requested_by", trace_tools.read_turn(self.service, self.sid, paths["unreported"], 1))
        request = {"kind": "trace_tool", "path": parent, "call": 2}
        page = trace_tools.read_turn(self.service, self.sid, paths["a"], 1, offset=0)
        self.assertEqual(page["requested_by"], request)
        view = self.read(request)
        self.assertEqual(view["scaling_result"], saved["scaling_result"])
        self.assertEqual(json.loads(view["text"])["result"], original["result"])
        first = self.read(request, limit=100)
        self.assertEqual(first["related_traces"], view["related_traces"])
        rest = self.read(request, offset=first["next_offset"])
        self.assertNotIn("related_traces", rest)
        self.assertNotIn("scaling_result", rest)
        self.assertEqual(first["text"] + rest["text"], view["text"])
        search = self.read(request, offset=1, query="波长")
        self.assertEqual(search["related_traces"], view["related_traces"])
        for linked in view["related_traces"]:
            answer = self.read({**request, "path": linked, "call": 1})
            self.assertEqual(answer["requested_by"]["call"], 2)
            self.assertEqual(self.read(answer["requested_by"])["text"], view["text"])

    def test_parallel_readers_share_only_the_published_run_ids_and_counts(self):
        from concurrent.futures import ThreadPoolExecutor
        from threading import Barrier
        from unittest.mock import patch

        self.export(self.run, [("delegate", "ttcs")])
        task = self.run + ":delegate"
        support_results.register(self.service, "ttcs", task, session_id=self.sid,
                                 origin_run_id=self.run, tool_call_id="delegate")
        register_related_run(self.service, {**self.spec, "run_id": "branch",
            "domain": {**self.spec["domain"], "kind": "research_task", "id": f"ttcs:{task}:1:1"}},
            "TTCS/Generator")
        receipt = {"task_id": task, "terminal": True, "status": "completed",
                   "branches": [{"status": "completed", "run_id": "branch"}]}
        support_results.publish(self.service, "ttcs", task, receipt, source_version="first")

        start = Barrier(6, timeout=20)
        def open_submission(_):
            with self.app.service() as service:
                start.wait()
                return trace_tools.read(service, self.sid, self.run, "delegate")

        with patch.object(trace_tools, "_scaling_index", wraps=trace_tools._scaling_index) as load:
            with ThreadPoolExecutor(max_workers=6) as workers:
                results = list(workers.map(open_submission, range(6)))
            self.assertTrue(all(r["related_traces"] == [] for r in results))
            self.assertEqual(load.call_count, 1)
            # A late file acknowledgement should appear without a new result.
            path = self.export("branch", [("inspect", "read")])
            reopened = trace_tools.read(self.service, self.sid, self.run, "delegate")
            self.assertEqual(reopened["related_traces"], [path])
            reopened["scaling_result"]["completed"] = 99
            self.assertEqual(results[0]["scaling_result"]["completed"], 1)
            self.assertEqual(load.call_count, 1)
            with self.assertRaises(KeyError):
                trace_tools.read(self.service, self.session(), self.run, "delegate")
            updated = {**receipt, "status": "failed",
                       "branches": [*receipt["branches"], {"status": "failed"}]}
            support_results.publish(self.service, "ttcs", task, updated, source_version="continued")
            current = trace_tools.read(self.service, self.sid, self.run, "delegate")
            self.assertEqual(current["scaling_result"], {"status": "failed", "total": 2, "completed": 1})
            self.assertEqual(load.call_count, 2)

    def test_task_links_skip_active_output_and_unrelated_turns_in_both_directions(self):
        call = 'query."光谱"/red'
        parent = self.export(self.run, [("other", "read"), (call, "knowledge")])
        child = "lookup"
        register_related_run(self.service, {**self.spec, "run_id": child,
            "domain": {**self.spec["domain"], "kind": "research_task", "id": "knowledge:live"}}, "Knowledge")
        support_results.register(self.service, "knowledge", "live", session_id=self.sid,
                                 origin_run_id=self.run, tool_call_id=call)
        path = self.export(child, [("paper", "read")])
        for run in (self.run, child):
            cmd = {"cmd": f"trace-native:{self.sid}:{run}"}
            saved = json.loads(self.service.store.one(
                "SELECT payload FROM research_outbox WHERE command_id=:cmd", cmd)["payload"])
            index = saved["projection"]
            index["pages"] = {"active": {"output.md": "波" * 200000}}
            turn = index["turns"].pop("measurement")
            turn["tool_ids"].extend(f"sibling-{n}" for n in range(1000))
            key = 'turn."光谱"'
            index["turns"] = {"active": {"ordinal": 0, "page_available": False},
                              "later": {"ordinal": 10, "page_available": True, "directory": "Turn_10",
                                        "tool_ids": ["unrelated"] * 1000}, key: turn}
            for tool in index["tools"].values():
                tool["turn"] = key
            self.service.db.execute("UPDATE research_outbox SET payload=:payload WHERE command_id=:cmd",
                                    {**cmd, "payload": json.dumps(saved, ensure_ascii=False)})
        with patch.object(json, "loads", wraps=json.loads) as decode:
            self.assertEqual(trace_tools.read_turn(self.service, self.sid, parent, 2)["related_traces"], [path])
            self.assertEqual(trace_tools.read_turn(self.service, self.sid, path, 1)["requested_by"],
                             {"kind": "trace_tool", "path": parent, "call": 2})
            self.assertLess(max(len(args[0]) for args, _ in decode.call_args_list), 4096)

    def test_live_knowledge_child_links_to_the_exact_request_after_parent_export(self):
        child = "live-child"
        register_related_run(self.service, {**self.spec, "run_id": child,
            "domain": {**self.spec["domain"], "kind": "research_task", "id": "knowledge:live"}}, "Knowledge")
        support_results.register(self.service, "knowledge", "live", session_id=self.sid,
                                 origin_run_id=self.run, tool_call_id="second")
        child_path = self.export(child, [("paper", "read")])
        self.assertNotIn("requested_by", trace_tools.read_turn(self.service, self.sid, child_path, 1))
        path = self.export(self.run, [("first", "knowledge"), ("second", "knowledge")])
        self.files[path] = "1. knowledge · completed"
        record = trace_tools.read_turn(self.service, self.sid, child_path, 1)
        self.assertEqual(record["requested_by"], {"kind": "trace_tool", "path": path, "call": 2})
        self.assertEqual(trace_tools.read_turn(self.service, self.sid, path, 2)["related_traces"], [child_path])
        self.assertNotIn("related_traces", trace_tools.read_turn(self.service, self.sid, path, 1))

    def test_custom_root_named_trace_keeps_its_full_path(self):
        sid = self.session(session_directory="trace", working_directory="trace")
        self.service.start_loop(sid, include_snapshot=False)
        run = admit_step(self.service, sid, execution_allowed=True)
        path = self.export(run, [("green", "read")])
        self.assertTrue(path.startswith("trace/trace/"))
        for alias in (path, tool_location(path), model_location(path, "trace")):
            self.assertEqual(trace_tools.read_turn(self.service, sid, alias, 1, cwd="trace"),
                             self.calls[run, "green"])
