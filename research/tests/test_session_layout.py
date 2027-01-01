"""Session folders and trace destinations survive command replay."""
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, call, patch

from aros_research import trace_files
from aros_research.api import ResearchApplication
from aros_research.client import HarnessError, HttpHarnessClient
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.workspace_layout import initial_directories, model_location


class SessionLayoutTests(unittest.TestCase):
    def test_portable_directory_aliases_reopen_the_same_session_and_deliverables(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        gateway = Mock(spec=["ensure_directory"])
        with ResearchApplication(root, gateway).service() as service:
            def create(**options):
                return service.create_session("Measure", scope={"user_id": "u", "workspace_id": "w"},
                    model={"model": "test"}, workspace_root=root, sync_instruction_files=False, **options)

            options = dict(command_id="open", session_id="optics")
            session = create(working_directory="./Sessions/optics//workspace/", **options)
            self.assertEqual(session["working_directory"], "Sessions/optics/workspace")
            self.assertEqual(session["session_directory"], "Sessions/optics")
            self.assertEqual(session["file_locations"]["deliverables"], "workspace:///Sessions/optics/deliverables")
            self.assertEqual(model_location("workspace:///", session["working_directory"]), "../../..")
            self.assertEqual(model_location(session["file_locations"]["deliverables"], "workspace:///"),
                             "Sessions/optics/deliverables")
            for alias in (r"Sessions\optics\workspace", "workspace:///Sessions/optics/workspace"):
                self.assertEqual(create(working_directory=alias, **options)["id"], "optics")
            custom = create(session_directory=r"Projects\测量 #1", working_directory="Projects/测量 #1/runs")
            self.assertEqual(custom["session_directory"], "Projects/测量 #1")
            self.assertEqual(custom["working_directory"], "Projects/测量 #1/runs")
            for path in ("D:/data", r"D:data", r"\\lab\share", r"X\..\data", "workspace:///A/%2E%2E/data"):
                with self.subTest(path=path), self.assertRaises(ValueError):
                    create(working_directory=path)

    def test_launches_yield_to_new_sessions_while_host_prepares_directories(self):
        from concurrent.futures import ThreadPoolExecutor
        from threading import Barrier
        from aros_research.api import ApiError
        from aros_research.storage.connection import SQLITE_POOL_SIZE

        root = self.enterContext(tempfile.TemporaryDirectory())
        waiting = Barrier(SQLITE_POOL_SIZE + 1, timeout=10)
        host = Mock(spec=["ensure_directories", "capabilities"])
        host.ensure_directories.side_effect = lambda paths: waiting.wait()
        app = ResearchApplication(root, host)
        with self.assertRaises(ApiError):
            app.dispatch("POST", "/v1/research/sessions?view=bogus", {})
        with self.assertRaises(KeyError):
            app.dispatch("POST", "/v1/research/sessions", {})
        host.capabilities.assert_not_called()

        def create(i):
            return app.dispatch("POST", "/v1/research/sessions?view=receipt", {
                "command_id": f"measure-{i}", "goal": f"Inspect {i}", "scope": {"user_id": "u", "workspace_id": "w"},
                "workspace_root": root, "tools": [], "model": {"model": "fixture"}, "sync_instruction_files": False})

        with ThreadPoolExecutor(max_workers=waiting.parties) as clients:
            receipts = list(clients.map(create, range(waiting.parties)))
        self.assertEqual(len({item["id"] for item in receipts}), waiting.parties)
        self.assertEqual(host.ensure_directories.call_count, waiting.parties)

    def test_create_joins_inflight_directory_work_only_for_identical_inputs(self):
        for query in ("?view=receipt", ""):
            with self.subTest(query=query):
                self._check_inflight_create(query)

    def _check_inflight_create(self, query):
        from concurrent.futures import ThreadPoolExecutor
        from threading import Event
        from aros_research.api import ApiError
        from aros_research.core.store import CommandConflict
        from aros_research.human_identity import human_request

        root = self.enterContext(tempfile.TemporaryDirectory())
        host = Mock(spec=["ensure_directories"])
        entered, release, waiting = Event(), Event(), Event()
        app = ResearchApplication(root, host)
        path = "/v1/research/sessions" + query
        body = {"command_id": "open", "goal": "Measure", "tools": [], "model": {"model": "fixture"},
                "workspace_root": root, "scope": {"user_id": "u", "workspace_id": "w"},
                "sync_instruction_files": False}

        def create(user="u", **changes):
            with human_request(user):
                return app.dispatch("POST", path, {**body, **changes})

        def prepare(paths):
            entered.set()
            self.assertTrue(release.wait(10))

        def join(operations):
            waiting.set()
            return ResearchApplication._await_launch(operations)

        host.ensure_directories.side_effect = prepare
        with ThreadPoolExecutor(2) as pool:
            first = pool.submit(create)
            try:
                self.assertTrue(entered.wait(5))
                with patch("aros_research.api.RECEIPT_WAIT", 0), self.assertRaises(ApiError) as pending:
                    create()
                self.assertEqual((pending.exception.status, pending.exception.code), (503, "launch_pending"))
                with self.assertRaises(CommandConflict):
                    create(user="other")
                with patch.object(app, "_await_launch", join):
                    second = pool.submit(create)
                    self.assertTrue(waiting.wait(5))
                    self.assertFalse(second.done())
            finally:
                release.set()
            self.assertEqual(first.result(5), second.result(5))
            self.assertEqual("original_goal" in second.result(), not query)
        host.ensure_directories.assert_called_once()
        self.assertFalse(app._creating)
        with self.assertRaises(CommandConflict):
            create(goal="Different")
        host.ensure_directories.side_effect = OSError("Workspace offline")
        with self.assertRaisesRegex(OSError, "Workspace offline"):
            create()
        self.assertFalse(app._creating)
        host.ensure_directories.side_effect = None
        self.assertEqual(create(), first.result())

    def test_failed_file_setup_reports_only_the_committed_session_and_public_command(self):
        from aros_research.core.store import CommandConflict

        root = self.enterContext(tempfile.TemporaryDirectory())
        host = Mock(spec=["ensure_directories", "read_text"])
        body = {"command_id": "open", "goal": "Measure", "tools": [], "model": {"model": "fixture"},
                "workspace_root": root, "scope": {"user_id": "u", "workspace_id": "w"}}
        app = ResearchApplication(root, host)
        host.ensure_directories.side_effect = HarnessError(400, {
            "code": "invalid_request", "message": "Directory occupied", "retryable": False})
        path = "/v1/research/sessions?view=receipt"
        with self.assertRaisesRegex(HarnessError, "Directory occupied") as failed:
            app.dispatch("POST", path, body)
        saved = failed.exception
        self.assertEqual((saved.status, saved.error["code"], saved.error["retryable"]),
                         (400, "invalid_request", False))
        sid = saved.error["details"]["session_id"]
        self.assertIn(sid, str(saved))
        self.assertEqual(saved.error["details"]["command_id"], "open")
        with self.assertRaises(CommandConflict):
            app.dispatch("POST", path, {**body, "goal": "Different"})
        host.ensure_directories.assert_called_once()

        host.ensure_directories.side_effect = None
        host.read_text.side_effect = HarnessError(403, {"code": "permission_denied", "message": "Read denied",
                                                       "details": {"path": "AGENTS.md"}})
        with self.assertRaisesRegex(HarnessError, "Read denied") as failed:
            app.dispatch("POST", "/v1/research/sessions", body)
        self.assertEqual(failed.exception.status, 403)
        self.assertEqual(failed.exception.error["details"],
                         {"session_id": sid, "command_id": "open", "path": "AGENTS.md"})
        host.read_text.side_effect = HarnessError(404, {"code": "not_found"})
        self.assertEqual(app.dispatch("POST", path, body), {"id": sid, "command_id": "open"})
        with app.service() as service:
            self.assertEqual(service.store.all("SELECT id FROM research_sessions"), [{"id": sid}])

    def test_scheduled_file_error_belongs_to_the_outer_request(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        host = Mock(spec=["ensure_directories"])
        app = ResearchApplication(root, host)
        app.default_tools = lambda: []
        host.ensure_directories.side_effect = HarnessError(400, {"code": "invalid_request"})
        with self.assertRaises(HarnessError) as failed:
            app.dispatch("POST", "/v1/research/scheduled-tasks/execute", {
                "text": "Inspect", "command_id": "scheduled", "template": {"model": {"model": "fixture"}},
                "scope": {"user_id": "u", "workspace_id": "w"}, "workspace_root": root})
        with app.service() as service:
            session = service.store.one("SELECT id FROM research_sessions")
        self.assertEqual(failed.exception.error["details"],
                         {"session_id": session["id"], "command_id": "scheduled"})

    def test_single_directory_failure_without_a_command_keeps_the_session_id(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        host = Mock(spec=["ensure_directory"])
        app = ResearchApplication(root, host)
        host.ensure_directory.side_effect = HarnessError(500, {"code": "execution_error"})
        with self.assertRaises(HarnessError) as failed:
            app.dispatch("POST", "/v1/research/sessions", {
                "goal": "Inspect", "session_id": "lab", "model": {"model": "fixture"}, "tools": [],
                "scope": {"user_id": "u", "workspace_id": "w"}, "workspace_root": root})
        self.assertEqual(failed.exception.error["details"], {"session_id": "lab"})

    def test_waiting_creator_finishes_failed_setup_without_rejoining_fresh_launches(self):
        from concurrent.futures import ThreadPoolExecutor
        import sqlite3
        from threading import Event

        root = self.enterContext(tempfile.TemporaryDirectory())
        app = ResearchApplication(root, None)
        path = "/v1/research/sessions?view=receipt"
        body = {"command_id": "new", "goal": "Inspect", "tools": [], "model": {"model": "fixture"},
                "workspace_root": root, "scope": {"user_id": "u", "workspace_id": "w"}}
        entered, release, waiting = Event(), Event(), Event()
        seen = []

        def prepare(service, sid, **kwargs):
            seen.append(sid)
            if len(seen) == 1:
                entered.set()
                self.assertTrue(release.wait(10))
                raise sqlite3.OperationalError("database is locked")

        def join(operations):
            waiting.set()
            return ResearchApplication._await_launch(operations)

        with patch("aros_research.instruction_files.sync_at_creation", prepare), \
                patch.object(app._launches, "turn", wraps=app._launches.turn) as ticket, \
                patch.object(app, "_await_launch", join), ThreadPoolExecutor(2) as pool:
            first = pool.submit(app.dispatch, "POST", path, body)
            try:
                self.assertTrue(entered.wait(5))
                second = pool.submit(app.dispatch, "POST", path, body)
                self.assertTrue(waiting.wait(5))
            finally:
                release.set()
            with self.assertRaisesRegex(sqlite3.OperationalError, "database is locked"):
                first.result(5)
            receipt = second.result(5)
            self.assertEqual(seen, [receipt["id"], receipt["id"]])
            self.assertEqual(app.dispatch("POST", path, body), receipt)
            ticket.assert_called_once()
        with app.service() as service:
            self.assertEqual(len(service.store.all("SELECT id FROM research_sessions")), 1)
        self.assertFalse(app._creating)

    def test_waiting_sqlite_clients_receive_the_next_opening_in_order(self):
        from concurrent.futures import ThreadPoolExecutor
        from queue import Queue
        from threading import Event
        from aros_research.storage.sqlite_pool import SQLiteQueue

        arrivals = Queue()
        entered = []
        queue = SQLiteQueue(1)

        class Waiting(Event):
            def wait(self):
                arrivals.put(self)
                if not super().wait(10):
                    raise AssertionError("SQLite opening was lost")

        def use(number):
            with queue.turn():
                entered.append(number)
                if number == 1:
                    raise ValueError("aborted")

        with patch("aros_research.storage.sqlite_pool.Event", Waiting), ThreadPoolExecutor(max_workers=2) as clients:
            with queue.turn():
                first = clients.submit(use, 1)
                arrivals.get(timeout=5)
                second = clients.submit(use, 2)
                arrivals.get(timeout=5)
            with self.assertRaisesRegex(ValueError, "aborted"):
                first.result()
            second.result()
        self.assertEqual(entered, [1, 2])

    def test_an_earlier_start_waiting_to_open_sqlite_cannot_undo_cancellation(self):
        from concurrent.futures import ThreadPoolExecutor
        from threading import Event
        from aros_research import api
        from aros_research.core.execution_control import dispatch_controls

        root = self.enterContext(tempfile.TemporaryDirectory())
        host = Mock(spec=["control_domain", "domain_state"])
        host.control_domain.return_value = {"revision": 1}
        host.domain_state.side_effect = lambda scope, sid: {
            "scope": scope, "session_id": sid, "revision": 1, "state": "cancelled", "interruption": None}
        app = ResearchApplication(root, host)
        with app.service() as service:
            sid = service.create_session("Inspect", scope={"user_id": "u", "workspace_id": "w"},
                workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False,
                include_snapshot=False)["id"]

        entered, release = Event(), Event()
        connect = api.connect

        def slow_open(target):
            if not entered.is_set():
                entered.set()
                self.assertTrue(release.wait(10))
            return connect(target)

        url = f"/v1/research/sessions/{sid}/loops?view=receipt"
        with patch.object(api, "connect", slow_open), ThreadPoolExecutor(1) as pool:
            before = pool.submit(app.dispatch, "POST", url, {"command_id": "before"})
            try:
                self.assertTrue(entered.wait(5))
                with app.service() as service:
                    service.cancel(sid, command_id="stop", include_snapshot=False)
                    dispatch_controls(service, sid)
                    host.control_domain.assert_called_once()
            finally:
                release.set()
            with self.assertRaises(HarnessError) as conflict:
                before.result(5)
            self.assertEqual(conflict.exception.error["code"], "execution_control_conflict")
        self.assertFalse(app._loop_starts)
        with app.service() as service:
            self.assertTrue(service.store.require("research_sessions", sid)["cancelled"])
            self.assertFalse(service.store.all("SELECT id FROM research_loops"))
            self.assertIsNone(service.store.one("SELECT id FROM research_commands WHERE id='before'"))

        restart = app.dispatch("POST", url, {"command_id": "after"})
        self.assertEqual(app.dispatch("POST", url, {"command_id": "after"}), restart)
        with app.service() as service:
            self.assertEqual(service.store.require("research_sessions", sid)["current_loop"], restart["current_loop"])
            self.assertEqual(service.store.all("SELECT id FROM research_loops"), [{"id": restart["current_loop"]}])


    def test_cancel_during_job_lookup_does_not_restart_the_session(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        host = Mock(spec=["jobs"])
        app = ResearchApplication(root, host)
        with app.service() as service:
            sid = service.create_session("Inspect", scope={"user_id": "u", "workspace_id": "w"},
                workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False,
                include_snapshot=False)["id"]

        def cancel_while_reading(*args, **kwargs):
            with app.service() as service:
                service.cancel(sid, command_id="cancel", include_snapshot=False)
            return {"items": [], "has_more": False}

        host.jobs.side_effect = cancel_while_reading
        with self.assertRaises(HarnessError) as failure:
            app.dispatch("POST", f"/v1/research/sessions/{sid}/loops?view=receipt", {"command_id": "start"})
        self.assertEqual(failure.exception.status, 409)
        self.assertEqual(failure.exception.error["code"], "execution_control_conflict")
        with app.service() as service:
            self.assertTrue(service.store.require("research_sessions", sid)["cancelled"])
            self.assertFalse(service.store.one("SELECT id FROM research_loops"))
            self.assertFalse(service.store.one("SELECT id FROM research_commands WHERE id='start'"))

    def test_loop_receipt_starts_once_and_keeps_the_full_view_available(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        wake = []
        app = ResearchApplication(root, None, wake=wake.append)
        with app.service() as service:
            sid = service.create_session("Inspect", scope={"user_id": "u", "workspace_id": "w"},
                workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        url = f"/v1/research/sessions/{sid}/loops"
        command = {"command_id": "start-one"}
        with patch("aros_research.views.session_view", side_effect=AssertionError("unexpected full view")):
            receipt = app.dispatch("POST", url + "?view=receipt", command)
        self.assertEqual(wake, [sid])
        full = app.dispatch("POST", url, command)
        self.assertEqual(receipt, {"id": sid, "current_loop": full["current_loop"]})
        self.assertTrue(receipt["current_loop"])
        self.assertEqual(len(full["loops"]), 1)
        self.assertEqual(full["goal"], "Inspect")

    def test_first_loop_reads_the_session_once_in_its_write_transaction(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        scope = {"user_id": "researcher", "workspace_id": "lab"}
        with ResearchApplication(root, None).service() as service:
            sid = service.create_session("Measure", scope=scope, workspace_root=root, model={"model": "fixture"},
                                         sync_instruction_files=False, include_snapshot=False)["id"]
            load = service.store.require
            selected = []

            def read(table, key, **kwargs):
                if service.db.in_transaction and table == "research_sessions":
                    selected.append(key)
                return load(table, key, **kwargs)

            with patch.object(service.store, "require", side_effect=read):
                receipt = service.start_loop(sid, command_id="start", include_snapshot=False)
            self.assertEqual(selected, [sid])
            self.assertEqual(service.start_loop(sid, command_id="start", include_snapshot=False), receipt)
            self.assertEqual(service.store.all("SELECT id,ordinal FROM research_loops"),
                             [{"id": receipt["current_loop"], "ordinal": 1}])
            owner = service.store.one("SELECT session_id,owner_scope FROM research_budget_groups")
            self.assertEqual(owner["session_id"], sid)
            self.assertEqual(json.loads(owner["owner_scope"]), scope)

    def test_launch_waiters_return_their_handles_before_waiting_for_a_writer(self):
        from contextlib import closing, contextmanager
        from aros_research.storage.sqlite_pool import SQLiteConnections

        root = self.enterContext(tempfile.TemporaryDirectory())
        app = ResearchApplication(root, None)
        connections = self.enterContext(closing(SQLiteConnections(root)))
        self.enterContext(connections.use())
        with app.service() as service:
            pool = service.db.engine.pool
        waiting = []

        @contextmanager
        def queued():
            waiting.append(pool.checkedout())
            with app.service(sql_only=True) as reader:
                reader.db.execute("SELECT 1").fetchone()
                self.assertEqual(pool.checkedout(), 1)
            yield

        with patch.object(app._launches, "turn", queued):
            receipt = app.dispatch("POST", "/v1/research/sessions?view=receipt", {
                "command_id": "first", "scope": {"user_id": "u", "workspace_id": "w"},
                "workspace_root": root, "goal": "Measure", "tools": [],
                "model": {"model": "fixture"}, "sync_instruction_files": False})
            app.dispatch("POST", f"/v1/research/sessions/{receipt['id']}/loops?view=receipt",
                         {"command_id": "first:start"})
        self.assertEqual(waiting, [0, 0])
        self.assertEqual(pool.checkedout(), 0)

    def test_receipt_arriving_while_its_start_is_queued_waits_for_the_commit(self):
        from concurrent.futures import ThreadPoolExecutor
        from contextlib import contextmanager
        from threading import Event
        from aros_research.api import ApiError

        root = self.enterContext(tempfile.TemporaryDirectory())
        app = ResearchApplication(root, None)
        with app.service() as service:
            sid = service.create_session("Inspect", scope={"user_id": "u", "workspace_id": "w"},
                workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        path = f"/v1/research/sessions/{sid}"
        queued, release, reading = Event(), Event(), Event()

        @contextmanager
        def blocked():
            queued.set()
            self.assertTrue(release.wait(10))
            yield

        def observe(operations):
            if operations:
                reading.set()
            return ResearchApplication._await_launch(operations)

        with patch.object(app._launches, "turn", blocked), patch.object(app, "_await_launch", observe), \
                ThreadPoolExecutor(2) as pool:
            post = pool.submit(app.dispatch, "POST", path + "/loops?view=receipt", {"command_id": "queued:start"})
            try:
                self.assertTrue(queued.wait(5))
                receipt = path + "?view=loop_receipt&command_id=queued%3Astart"
                with patch("aros_research.api.RECEIPT_WAIT", 0), self.assertRaises(ApiError) as pending:
                    app.dispatch("GET", receipt)
                self.assertEqual((pending.exception.status, pending.exception.code), (503, "launch_pending"))
                reading.clear()
                get = pool.submit(app.dispatch, "GET", receipt)
                self.assertTrue(reading.wait(5))
                with self.assertRaises(ApiError):
                    app.dispatch("GET", path + "?view=loop_receipt&command_id=other")
                self.assertFalse(get.done())
            finally:
                release.set()
            self.assertEqual(get.result(5), {**post.result(5), "command_id": "queued:start"})
        self.assertFalse(app._loop_starts)
        with app.service() as service:
            self.assertEqual(len(service.store.all("SELECT id FROM research_loops")), 1)

    def test_launch_receipt_requires_the_same_default_start_and_current_loop(self):
        from dataclasses import replace
        from aros_research.api import ApiError
        from aros_research.shared import ProjectAccess

        root = self.enterContext(tempfile.TemporaryDirectory())
        wake = []
        app = ResearchApplication(root, None, wake=wake.append)
        scope = {"user_id": "u", "workspace_id": "w"}
        with app.service() as service:
            service.organization.save_project(scope=scope, project_id="lab", title="Lab")
            for ident in ("first", "second", "private"):
                service.create_session("Inspect", scope={**scope, "project_id": "lab" if ident == "first" else None},
                    session_id=ident, command_id="create-" + ident, workspace_root=root,
                    model={"model": "fixture"}, sync_instruction_files=False)
        path = "/v1/research/sessions/first"
        access = ProjectAccess("colleague", "u", "w", "lab", "editor")
        shared = "/v1/research/projects/lab/shared/sessions/"
        receipt = app.dispatch("POST", path + "/loops?view=receipt", {"command_id": "fit:start"})
        query = "?view=loop_receipt&command_id=fit%3Astart"
        expected = {**receipt, "command_id": "fit:start"}
        with patch("aros_research.views.session_view", side_effect=AssertionError("unexpected full view")):
            self.assertEqual(app.dispatch("GET", path + query), expected)
            self.assertEqual(app.dispatch("GET", shared + "first" + query, project_access=access), expected)
        self.assertEqual(wake, ["first"])
        with app.service() as service:
            service.start_loop("second", max_steps=2, command_id="custom")
            service.start_loop("private", command_id="private-start")
        for target in (path + query + "&command_id=another", path + "?view=loop_receipt",
                       path + "?view=loop_receipt&command_id=create-first", path + query + "other",
                       path.replace("first", "second") + query,
                       path.replace("first", "second") + "?view=loop_receipt&command_id=custom"):
            with self.subTest(target=target), self.assertRaises(ApiError):
                app.dispatch("GET", target)
        with self.assertRaises(ApiError):
            app.dispatch("GET", shared + "private?view=loop_receipt&command_id=private-start", project_access=access)
        with self.assertRaises(ApiError):
            app.dispatch("GET", shared + "first" + query, project_access=replace(access, role="viewer"))
        with app.service() as service, service.store.transaction("first"):
            service.db.execute("UPDATE research_loops SET status='completed' WHERE id=:id",
                               {"id": receipt["current_loop"]})
        with app.service() as service:
            service.start_loop("first", command_id="another")
        with self.assertRaises(ApiError):
            app.dispatch("GET", path + query)
        from aros_research.client import HarnessError
        wake.clear()
        for suffix in ("", "?view=receipt"):
            with self.assertRaises(HarnessError) as error:
                app.dispatch("POST", path + "/loops" + suffix, {"command_id": "fit:start"})
            self.assertEqual(error.exception.status, 409)
            self.assertEqual(error.exception.error["code"], "loop_superseded")
        self.assertEqual(wake, [])
        current = app.dispatch("POST", path + "/loops", {"command_id": "another"})
        self.assertEqual(len(current["loops"]), 2)
        self.assertNotEqual(current["current_loop"], receipt["current_loop"])

    def test_explicit_root_is_not_a_retry_of_default_session_storage(self):
        from aros_research.core.store import CommandConflict

        root = self.enterContext(tempfile.TemporaryDirectory())
        with ResearchApplication(root, None).service() as service:
            request = dict(goal="Compare", scope={"user_id": "u", "workspace_id": "w"}, workspace_root=root,
                           model={"model": "fixture"}, command_id="create", sync_instruction_files=False)
            service.create_session(**request)
            with self.assertRaises(CommandConflict):
                service.create_session(working_directory=".", **request)
            request["command_id"] = "explicit"
            session = service.create_session(working_directory=".", **request)
            with self.assertRaises(CommandConflict):
                service.create_session(**request)
            # Earlier receipts omitted a literal ".". Keep their exact directory on replay.
            with service.store.transaction(session["id"]):
                row = service.store.one("SELECT request FROM research_commands WHERE id='explicit'")
                saved = json.loads(row["request"])
                del saved["working_directory"]
                service.db.execute("UPDATE research_commands SET request=:body WHERE id='explicit'",
                                   {"body": json.dumps(saved)})
            self.assertEqual(service.create_session(working_directory=".", **request)["id"], session["id"])

    def test_retry_sends_the_saved_layout_after_commit(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        client = HttpHarnessClient()
        app = ResearchApplication(root, client)
        request = dict(goal="Compare", scope={"user_id": "u", "workspace_id": "w"}, workspace_root=root,
                       model={"model": "fixture"}, command_id="create", sync_instruction_files=False,
                       include_snapshot=False)
        with app.service() as service:
            def interrupted(route, payload):
                self.assertFalse(service.db.in_transaction)
                raise ConnectionError("Directory response lost")

            with patch.object(client, "_json", side_effect=interrupted) as first, self.assertRaises(ConnectionError):
                service.create_session(**request)
        with app.service() as service:
            row = service.store.one("SELECT result FROM research_commands WHERE id='create'")
            saved = json.loads(row["result"])
            expected = [{"path": path} for path in saved["directories"]]
            first.assert_called_once_with("/v1/files/directories", expected)
            with patch.object(client, "_json") as retry:
                self.assertEqual(service.create_session(**request)["id"], saved["id"])
            retry.assert_called_once_with("/v1/files/directories", expected)
            self.assertEqual(len(service.store.all("SELECT id FROM research_sessions")), 1)
            self.assertEqual(len(service.store.all("SELECT id FROM research_messages")), 1)

    def test_creation_queues_each_goal_once_and_imports_intervening_edits(self):
        from aros_research import guidance_trace
        from aros_research.core import instructions

        root = self.enterContext(tempfile.TemporaryDirectory())
        files = {"Sessions/lab/trace/Spirit.md": "Keep the original units."}
        gateway = SimpleNamespace(read_text=files.get)
        app = ResearchApplication(root, gateway)

        def edit_after_commit(paths):
            with app.service() as editor:
                editor.revise_goal("lab", "Use the revised measurements", reason="New data",
                                   expected_revision=1, command_id="revise", include_snapshot=False)
            files["Sessions/lab/trace/AGENTS.md"] = "Keep three digits."

        gateway.ensure_directories = edit_after_commit
        with app.service() as service, patch.object(guidance_trace, "enqueue_goal",
                                                     wraps=guidance_trace.enqueue_goal) as enqueue:
            service.create_session("Measure", scope={"user_id": "u", "workspace_id": "w"}, session_id="lab",
                workspace_root=root, model={"model": "test"}, command_id="create", include_snapshot=False)
            self.assertEqual([item.args[2] for item in enqueue.call_args_list], [1, 2])
            self.assertEqual(set(trace_files.pending(service)), {"trace-goal:lab:1", "trace-goal:lab:2"})
            for target, filename in (("core", "AGENTS.md"), ("spirit", "Spirit.md")):
                revision = instructions.read(service, "lab", target=target)
                self.assertEqual(revision["content"], files["Sessions/lab/trace/" + filename])
                self.assertEqual(revision["source"]["kind"], "file")

    def test_first_instruction_survives_a_second_read_failure_and_later_edit(self):
        from aros_research.core import instructions

        for initial in ("", "Keep axes."):
            with self.subTest(initial=initial), tempfile.TemporaryDirectory() as root:
                core = "Sessions/lab/trace/AGENTS.md"
                files = {}
                request = dict(goal="Measure", scope={"user_id": "u", "workspace_id": "w"}, session_id="lab",
                               workspace_root=root, model={"model": "test"}, instructions=initial,
                               command_id="create", include_snapshot=False)

                def write(path, content, **kwargs):
                    self.assertNotIn(path, files)
                    files[path] = content

                def read(path):
                    self.assertFalse(service.db.in_transaction)
                    if path == core:
                        return files.get(path)
                    if initial:
                        self.assertEqual(files[core], initial)
                        self.assertEqual(acknowledged(), {"core": 0})
                    raise ConnectionError("Spirit file unavailable")

                def acknowledged():
                    return {row["target"]: row["revision"] for row in service.store.all(
                        "SELECT target,revision FROM research_instruction_files")}

                gateway = SimpleNamespace(read_text=read, write_text=write)
                with ResearchApplication(root, gateway).service() as service:
                    with self.assertRaisesRegex(ConnectionError, "Spirit file unavailable"):
                        service.create_session(**request)
                    self.assertEqual(acknowledged(), {"core": 0})
                files[core] = "Keep both axes and units."
                gateway.read_text = files.get
                with ResearchApplication(root, gateway).service() as service:
                    self.assertEqual(service.create_session(**request), {"id": "lab", "command_id": "create"})
                    self.assertEqual(acknowledged(), {"core": 1, "spirit": 0})
                    self.assertEqual(instructions.read(service, "lab", target="core")["content"], files[core])

    def test_core_import_can_finish_while_the_spirit_file_is_being_read(self):
        from aros_research import instruction_files

        root = self.enterContext(tempfile.TemporaryDirectory())
        core = "Sessions/lab/trace/AGENTS.md"
        files = {}

        def read(path):
            if path.endswith("/Spirit.md"):
                files[core] = "Report the uncertainty."
                with app.service() as editor:
                    result = instruction_files.sync(editor, "lab", target="core")
                    self.assertEqual(result[0]["status"], "imported")
            return files.get(path)

        app = ResearchApplication(root, SimpleNamespace(read_text=read))
        with app.service() as service:
            service.create_session("Measure", scope={"user_id": "u", "workspace_id": "w"}, session_id="lab",
                workspace_root=root, model={"model": "test"}, command_id="create", include_snapshot=False)
            self.assertEqual({row["target"]: row["revision"] for row in service.store.all(
                "SELECT target,revision FROM research_instruction_files")}, {"core": 1, "spirit": 0})

    def test_replaying_a_legacy_receipt_still_queues_the_missing_goal(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        app = ResearchApplication(root, SimpleNamespace(read_text=lambda path: None))
        request = dict(goal="Measure", scope={"user_id": "u", "workspace_id": "w"}, session_id="lab",
                       workspace_root=root, model={"model": "test"}, command_id="create", include_snapshot=False)
        with app.service() as service:
            receipt = service.create_session(**request, sync_instruction_files=False)
            with service.store.transaction("lab"):
                service.db.execute("DELETE FROM research_outbox WHERE command_id='trace-goal:lab:1'")
                service.db.execute("UPDATE research_commands SET result=:result WHERE id='create'",
                                   {"result": json.dumps({"id": "lab"})})
        with app.service() as service:
            self.assertEqual(service.create_session(**request), receipt)
            self.assertEqual(trace_files.pending(service), ["trace-goal:lab:1"])
            self.assertEqual(len(service.store.all("SELECT * FROM research_instruction_files")), 2)

    def test_only_an_absent_batch_route_falls_back_to_single_directory_requests(self):
        client = HttpHarnessClient()
        paths = ["work", "work/notes"]
        for status in (404, 405):
            missing = HarnessError(status, {"code": "http_error"})
            with patch.object(client, "_json", side_effect=[missing, {}, {}]) as submit:
                client.ensure_directories(paths)
                self.assertEqual(submit.call_args_list, [
                    call("/v1/files/directories", [{"path": path} for path in paths]),
                    call("/v1/files/directory", {"path": "work"}),
                    call("/v1/files/directory", {"path": "work/notes"}),
                ])
        for status, code in ((404, "not_found"), (403, "permission_denied"), (503, "http_error")):
            with patch.object(client, "_json", side_effect=HarnessError(status, {"code": code})) as submit:
                with self.assertRaises(HarnessError) as error:
                    client.ensure_directories(paths)
                self.assertEqual(error.exception.status, status)
                submit.assert_called_once()

    def test_work_folders_only_in_a_standard_workspace(self):
        root = "Sessions/S0101A01"
        paths = initial_directories(root + "/workspace", root)
        self.assertEqual({str(Path(p).relative_to(root)) for p in paths}, {
            "workspace", "workspace/briefing", "workspace/resources", "workspace/notes",
            "workspace/scripts", "workspace/data", "workspace/figures", "workspace/plans",
            "workspace/drafts", "deliverables", "trace", "memory", "scaling",
        })
        self.assertEqual(initial_directories("custom", None), ["custom", "custom/resources"])

    def test_open_prepares_existing_session_without_replaying_creation(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        gateway = Mock(spec=["ensure_directory"])
        app = ResearchApplication(root, gateway)
        with app.service() as service:
            for sid, options in (("older", {}), ("custom", {"working_directory": "existing"})):
                service.create_session("Measure", scope={"user_id": "u", "workspace_id": "w"},
                    session_id=sid, model={"model": "test"}, workspace_root=root,
                    sync_instruction_files=False, **options)
        gateway.ensure_directory.side_effect = lambda path: (Path(root) / path).mkdir(parents=True, exist_ok=True)
        cwd = Path(root) / "Sessions/older/workspace"
        (cwd / "resources").mkdir(parents=True)
        (cwd / "data").write_text("measurements")
        with self.assertLogs("aros_research.api", level="WARNING"):
            app.dispatch("GET", "/v1/research/sessions/older/access")
        self.assertEqual((cwd / "data").read_text(), "measurements")
        self.assertTrue((cwd / "drafts").is_dir())
        (cwd / "data").rename(cwd / "original.csv")
        app.dispatch("GET", "/v1/research/sessions/older")
        self.assertEqual({p.name for p in cwd.iterdir() if p.is_dir()},
                         {"briefing", "resources", "notes", "scripts", "data", "figures", "plans", "drafts"})
        gateway.reset_mock()
        app.dispatch("GET", "/v1/research/sessions/older/access")
        gateway.ensure_directory.assert_not_called()
        app.dispatch("GET", "/v1/research/sessions/custom")
        self.assertEqual([p.name for p in (Path(root) / "existing").iterdir()], ["resources"])

    def test_step_independent_activity_keeps_its_original_export_path(self):
        with tempfile.TemporaryDirectory() as root:
            db = connect(Path(root) / "research.sqlite")
            try:
                service = ResearchService(db, None)
                session = service.create_session("Study", scope={"user_id": "u", "workspace_id": "w"},
                    workspace_root=root, model={"model": "test"}, sync_instruction_files=False)
                spec = {"run_id": "progress", "domain": {"session_id": session["id"]}}

                def admit(cursor):
                    key = trace_files.enqueue_native(service, {"spec": spec}, through_event=cursor,
                                                     actor="Memory/Progress")
                    row = service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id", {"id": key})
                    return json.loads(row["payload"])

                first = admit(2)
                directory = trace_files._native_directory(service, first, 1)
                self.assertEqual(directory, session["session_directory"] + "/trace/Activity/Progress_1")
                self.assertEqual(directory, trace_files._native_directory(service, admit(4), 1))
                for actor, label in (
                    ("SessionSpirit", "Spirit"),
                    ("Memory/Navigator", "Navigator"),
                    ("Memory/Tracer", "Tracer"),
                    ("Copilot", "Copilot"),
                    ("Agent1", "Agent1"),
                ):
                    run = {**first, "actor": actor, "run_ordinal": 15}
                    self.assertEqual(trace_files._native_directory(service, run, 9),
                                     session["session_directory"] + f"/trace/Activity/{label}_15")
                first.pop("layout")  # Previously admitted, still awaiting the first acknowledgement.
                directory = session["session_directory"] + "/trace/Activity/Memory-Progress-01"
                self.assertEqual(trace_files._native_directory(service, first, 1), directory)
                without_ordinal = {k: v for k, v in first.items() if k != "run_ordinal"}
                self.assertEqual(
                    trace_files._native_directory(service, without_ordinal, 7),
                    session["session_directory"] + "/trace/Activity/Memory-Progress/Run-000007",
                )
                without_ordinal["initial"] = True
                self.assertEqual(
                    trace_files._native_directory(service, without_ordinal, 7),
                    session["session_directory"] + "/trace/Step_0/Memory-Progress/Run-000007",
                )
                inherited = {**without_ordinal, "source_session_id": "S0000SRC", "initial": False}
                self.assertEqual(
                    trace_files._native_directory(service, inherited, 7),
                    session["session_directory"] + "/trace/Inherited/S0000SRC/Activity/Memory-Progress/Run-000007",
                )
                first["initial"] = True
                self.assertIn("/Step_0/", trace_files._native_directory(service, first, 1))
                sid = session["id"]
                self.assertTrue(trace_files._stage_directory(service, sid, sid, 100).endswith("/Step_100"))
                # Existing sessions retain their layout, even with a pending first write.
                db.execute("""UPDATE research_events SET data=:data
                    WHERE session_id=:sid AND kind='session_created'""",
                    {"data": json.dumps({"session_id": sid}), "sid": sid})
                self.assertIn("/Step-000000/", trace_files._native_directory(service, first, 1))
                first["initial"] = False
                self.assertIn("/Session/", trace_files._native_directory(service, first, 1))
                self.assertTrue(trace_files._stage_directory(service, sid, sid, 100).endswith("/Step-000100"))

                # A previous exporter could write the first page before saving its projection.
                trace = session["session_directory"] + "/trace"
                pinned = {**first, "activity_directory": trace + "/Activity"}

                def resume(**overrides):
                    return trace_files._native_directory(service, {**pinned, **overrides}, 1)

                legacy = trace + "/Session/Memory-Progress-01"
                self.assertEqual(resume(), directory)
                self.assertEqual(resume(projection={"directory": legacy}), legacy)
                self.assertEqual(resume(activity_directory="Sessions/other/trace/Activity"), legacy)
                self.assertIn("/Step-000000/", resume(initial=True))
                self.assertIn("/Inherited/S0000SRC/Session/", resume(source_session_id="S0000SRC"))
            finally:
                db.close()

    def test_compact_export_replay_reads_only_the_event_tail(self):
        root = self.enterContext(tempfile.TemporaryDirectory())
        db = connect(Path(root) / "research.sqlite")
        self.addCleanup(db.close)
        written, reads, events = {}, [], []
        large = "Long input" * 20000

        def event(kind, **data):
            events.append({"run_id": "spirit", "seq": len(events) + 1, "kind": kind, "data": data})

        def tail(run, after):
            reads.append((run, after))
            return events[after:]

        gateway = SimpleNamespace(events=tail, write_text=written.__setitem__, read_text=written.__getitem__)
        service = ResearchService(db, gateway)
        session = service.create_session("Study", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root, model={"model": "test"}, sync_instruction_files=False)
        path = session["session_directory"] + "/trace/Activity/Spirit_1/"

        def export(**options):
            command = trace_files.enqueue_native(service, run_id="spirit", actor="SessionSpirit",
                through_event=len(events), target_session_id=session["id"], **options)
            self.assertEqual(trace_files.advance(service, command)["state"], "done")
            payload = service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id", {"id": command})
            self.assertNotIn(large, payload["payload"])
            return json.loads(payload["payload"])["projection"]

        event("created", spec={"messages": [{"role": "user", "content": [{"type": "text", "text": large}]}]})
        event("turn_started", turn_count=0, turn_id="a", attempt_id="first")
        event("model_delta", text_delta="Partial")
        export()
        self.assertIn("Partial", written[path + "Turn_0.md"])
        event("model_attempt_failed")
        event("turn_started", turn_count=0, turn_id="a", attempt_id="again")
        event("message_added", message={"role": "assistant", "content": [],
              "tool_calls": [{"name": "read", "tool_call_id": "source", "arguments": {"text": large}}]})
        event("tool_completed", result={"tool_call_id": "source", "content": [{"type": "text", "text": large}]})
        event("context_changed", context_version=1, message_count=42)
        event("message_added", message={"role": "user", "content": [{"type": "text", "text": "Compare"}]})
        event("turn_started", turn_count=10, turn_id="b", attempt_id="last")
        event("message_added", message={"role": "assistant", "content": [{"type": "text", "text": "Done"}]})
        event("completed")
        projection = export()
        self.assertEqual(reads, [("spirit", 0), ("spirit", 3)])
        self.assertEqual(set(written), {path + x for x in (
            "Turn_0.md", "Turn_10.md", "README.md", "Inputs/Context-000000.md", "Inputs/00000009-user.md")})
        self.assertEqual(projection["inputs"], [{"path": "Inputs/00000009-user.md", "role": "user", "event": 9}])
        self.assertNotIn(large, "".join(written.values()))
        self.assertIn("Open Run", written[path + "Inputs/Context-000000.md"])
        self.assertIn("Compare", written[path + "Inputs/00000009-user.md"])
        self.assertIn("Partial", written[path + "Turn_0.md"])
        self.assertIn("read · completed", written[path + "Turn_0.md"])
        self.assertIn("Done", written[path + "Turn_10.md"])
        self.assertEqual(projection["pages"], {})
        self.assertEqual(projection["tools"]["source"]["output_event"], 7)
        self.assertEqual(projection["context_event"], 8)
        self.assertEqual(projection["actor"], "SessionSpirit")
        self.assertEqual(export(), projection)
        self.assertEqual(len(reads), 2)
        previous = written.copy()
        export(rebuild_id="rebuild")
        self.assertEqual(reads[-1], ("spirit", 0))
        self.assertEqual(written, previous)

    def test_projection_preserves_researcher_edits_updates_unedited_revisions_and_restores_deleted_files(self):
        from aros_research.client import HarnessError

        root = self.enterContext(tempfile.TemporaryDirectory())
        db = connect(Path(root) / "research.sqlite")
        self.addCleanup(db.close)
        files, writes = {}, []

        def read_text(path):
            if path not in files:
                raise HarnessError(404, {"message": "Not found"})
            return files[path]

        def write_text(path, text, *, expected_sha256=None):
            files[path] = text
            writes.append(path)
            return {"path": path}

        gateway = SimpleNamespace(read_text=read_text, write_text=write_text)
        service = ResearchService(db, gateway)
        session = service.create_session(
            "Initial spectral bound",
            scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root,
            model={"model": "test"},
            sync_instruction_files=False,
        )
        sid = session["id"]
        goals_root = session["session_directory"] + "/trace/goals"

        def drain():
            for command in trace_files.pending(service):
                self.assertEqual(trace_files.advance(service, command)["state"], "done")

        drain()
        self.assertEqual(files[goals_root + "/current.md"], "Initial spectral bound")
        self.assertEqual(writes, [goals_root + "/current.md"])

        # Pre-digest exports still name the source that was last delivered.
        def remove_digests(revision):
            params = {"id": f"trace-goal:{sid}:{revision}"}
            row = service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id", params)
            payload = json.loads(row["payload"])
            del payload["projection"]["files"]
            with service.store.transaction(sid):
                db.execute("UPDATE research_outbox SET payload=:payload WHERE command_id=:id",
                           {**params, "payload": json.dumps(payload)})

        remove_digests(1)
        # Unmodified system projection advances to the new goal revision without duplicating bodies in SQL.
        writes.clear()
        service.revise_goal(sid, "Refined periodic boundary bound", reason="PBC", expected_revision=1, command_id="g2")
        drain()
        self.assertEqual(files[goals_root + "/original.md"], "Initial spectral bound")
        self.assertEqual(files[goals_root + "/current.md"], "Refined periodic boundary bound")

        remove_digests(2)
        files[goals_root + "/current.md"] = "Initial spectral bound"
        writes.clear()
        service.revise_goal(sid, "Alternate estimate", reason="Reassess", expected_revision=2, command_id="alternate")
        drain()
        self.assertEqual(files[goals_root + "/current.md"], "Initial spectral bound")
        self.assertEqual(writes, [])

        # A later goal may happen to repeat the edited text. No acknowledged
        # write has taken ownership of the path in the meantime.
        for revision, goal in [(4, "Initial spectral bound"), (5, "Another bound")]:
            service.revise_goal(sid, goal, reason="Compare", expected_revision=revision - 1, command_id=f"g{revision}")
            drain()
            self.assertEqual(files[goals_root + "/current.md"], "Initial spectral bound")
            self.assertEqual(writes, [])

        # Researcher edits current.md in the workspace; subsequent projection preserves the edit and skips unchanged original.md.
        authored_note = "Refined periodic boundary bound\n\nResearcher note: hold L >= 40 fixed.\n"
        files[goals_root + "/current.md"] = authored_note
        writes.clear()
        service.revise_goal(sid, "L=80 estimate", reason="Scale", expected_revision=5, command_id="g6")
        drain()
        self.assertEqual(files[goals_root + "/current.md"], authored_note)
        self.assertEqual(writes, [])
        for row in service.store.all("SELECT payload FROM research_outbox WHERE session_id=:s", {"s": sid}):
            self.assertNotIn("L=80 estimate", row["payload"])
            self.assertNotIn("Researcher note", row["payload"])

        # Removing the edited workspace file allows the next projection to restore from SQL authority.
        del files[goals_root + "/current.md"]
        service.revise_goal(sid, "Restored from authority", reason="Restore", expected_revision=6, command_id="g7")
        drain()
        self.assertEqual(files[goals_root + "/current.md"], "Restored from authority")
        self.assertEqual(writes, [goals_root + "/current.md"])


if __name__ == "__main__":
    unittest.main()
