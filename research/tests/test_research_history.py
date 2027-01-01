from contextlib import closing
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase

import sqlalchemy as sa

from aros_research.database import connect, migrate


class ResearchHistoryTests(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))

    def test_merge_preserves_pending_runs_and_recognizes_both_import_histories(self):
        for head in ("research_0042_poll", "research_0043", "research_0044", "research_0045"):
            path = self.root / (head + ".sqlite")
            with self.subTest(head=head), closing(connect(path)) as db, db.session():
                migrate(db, head)
                self.assertEqual(db.execute("SELECT version_num FROM alembic_version").fetchone()[0], head)
                db.execute("""INSERT INTO research_sessions
                    (id,original_goal,goal_revision,scope,workspace_root,model,tools,mode,instructions,paused,created_at)
                    VALUES('s','Measure drift',1,'{}',:root,'{}','[]','discovery','',1,'then')""",
                    {"root": str(self.root)})
                db.execute("""INSERT INTO research_runs
                    (id,session_id,actor,kind,spec,status,consumed,usage,created_at)
                    VALUES('r','s','SessionSpirit','spirit','{}','completed',0,:usage,'then')""",
                    {"usage": '{"total_tokens":17}'})
                run = dict(db.execute("SELECT * FROM research_runs").fetchone())
                migrate(db, "research_0046")
                # A retry of a frozen transfer still asks for its original revision.
                migrate(db, head)
                self.assertEqual([row[0] for row in db.execute("SELECT version_num FROM alembic_version")],
                                 ["research_0046"])
                self.assertEqual(db.execute("SELECT paused FROM research_sessions").fetchone()[0], 1)
                self.assertEqual([dict(row) for row in db.execute("SELECT * FROM research_runs")], [run])
                inspector = sa.inspect(db.connection)
                indexes = {i["name"]: i["column_names"] for i in inspector.get_indexes("research_runs")}
                expected = ["step_id", "parent_run_id"]
                if db.dialect == "sqlite":
                    expected.append("created_at")
                self.assertEqual(indexes["research_step_reviews"], expected)
                self.assertEqual(indexes["research_runs_session_consumed"], ["session_id", "consumed"])
                context = inspector.get_indexes("research_context_requests")
                self.assertIn(["run_id", "seq"], [i["column_names"] for i in context])
                from aros_research.storage.heads import HEADS
                migrate(db, HEADS["research"])
                self.assertEqual([dict(row) for row in db.execute("SELECT * FROM research_runs")], [run])
                self.assertIn("research_run_family", [row[1] for row in db.execute("PRAGMA index_list(research_runs)")])
                family = [row[2] for row in db.execute("PRAGMA index_info(research_run_family)")]
                self.assertEqual(family[:3], ["session_id", "step_id", "parent_run_id"])
                from aros_research.core.allowance import known_tokens_sql
                total = known_tokens_sql(db.dialect, ":session")
                self.assertEqual(db.execute(total, {"session": "s"}).fetchone()[0], 17)
                plan = db.execute("EXPLAIN QUERY PLAN " + total, {"session": "s"})
                self.assertTrue(any("research_token_totals" in row[3] for row in plan))

    def test_sqlite_panel_reads_ownership_from_the_session_order_index_after_upgrade(self):
        from aros_research.storage.heads import HEADS

        with closing(connect(self.root / "old.sqlite")) as db, db.session():
            migrate(db, "research_publications")
            db.execute("""INSERT INTO research_sessions
                (id,original_goal,goal_revision,scope,workspace_root,model,tools,mode,instructions,paused,created_at)
                VALUES('s','Measure drift',1,'{}',:root,'{}','[]','discovery','',1,'then')""",
                {"root": str(self.root)})
            body = "测量" * 65536
            db.execute("""INSERT INTO research_messages(id,session_id,actor,kind,content,created_at)
                VALUES('m','s','Agent1','response',:body,'then')""", {"body": body})
            migrate(db, HEADS["research"])
            self.assertEqual(db.execute("SELECT content FROM research_messages WHERE id='m'").fetchone()[0], body)
            plan = db.execute("""EXPLAIN QUERY PLAN SELECT id,seq,actor,kind,step_id,source_run_id
                FROM research_messages WHERE session_id='s' ORDER BY seq DESC LIMIT 81""")
            self.assertTrue(any("COVERING INDEX research_messages_session_seq" in row[3] for row in plan))

    def test_unrelated_index_is_not_replaced_on_a_failed_merge(self):
        with closing(connect(self.root / "research.sqlite")) as db, db.session():
            migrate(db, "research_0042_poll")
            db.execute("DROP INDEX research_step_reviews")
            db.execute("""CREATE INDEX research_step_reviews ON research_runs
                (step_id, parent_run_id, created_at, id) WHERE kind='other' AND step_id IS NOT NULL""")
            with self.assertRaisesRegex(RuntimeError, "research_step_reviews"):
                migrate(db, "research_0046")
            self.assertEqual([row[0] for row in db.execute("SELECT version_num FROM alembic_version")],
                             ["research_0042_poll"])
            inspector = sa.inspect(db.connection)
            context = inspector.get_indexes("research_context_requests")
            self.assertNotIn("research_context_run_seq", [i["name"] for i in context])
            review = next(i for i in inspector.get_indexes("research_runs") if i["name"] == "research_step_reviews")
            self.assertIn("'other'", str(review["dialect_options"][f"{db.dialect}_where"]))
            db.execute("DROP INDEX research_step_reviews")
            db.execute("""CREATE INDEX research_step_reviews ON research_runs
                (step_id, parent_run_id, created_at, id) WHERE kind='spirit' AND step_id IS NOT NULL""")
            migrate(db, "research_0046")


class SessionRunPageTests(TestCase):
    def setUp(self):
        from aros_research.api import ResearchApplication
        from aros_research.core.dispatch import admit_step

        root = Path(self.enterContext(TemporaryDirectory()))
        self.app = ResearchApplication(root, None)
        self.service = self.enterContext(self.app.service())
        self.sid = self.service.create_session("Measure drift", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=str(root), model={"model": "fixture"}, tools=[], sync_instruction_files=False)["id"]
        self.service.start_loop(self.sid, include_snapshot=False)
        self.main = admit_step(self.service, self.sid, execution_allowed=True)
        self.step = self.service.store.require("research_runs", self.main)["step_id"]

    def test_unbound_questions_block_only_their_session_and_leave_other_branches_ready(self):
        import json
        from aros_research.core.dispatch import consume, observe, pending_runs

        service = self.service
        other = service.create_session("Check the clock", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=str(self.app.data_dir), model={"model": "fixture"}, tools=[],
            sync_instruction_files=False)["id"]
        service.start_loop(other, include_snapshot=False)
        question = service.request_decision(other, "Change units?", ["Yes", "No"], actor="SessionSpirit")
        branch = service.branch(self.sid, self.main, "Repeat the measurement.")
        run = branch["run_id"]
        spec = json.loads(service.store.require("research_runs", run)["spec"])
        reply = {"content": [{"type": "text", "text": "A second reading agrees."}]}
        observe(service, dict(spec=spec, status="completed", revision=1, turn_count=1, last_event_seq=1,
            result=reply, messages=spec["messages"] + [dict(reply, role="assistant", message_id="report")]))
        consume(service, run)

        def check():
            self.assertEqual([r["id"] for r in pending_runs(service)], [run])
            self.assertEqual(pending_runs(service), pending_runs(service, self.sid))
            self.assertFalse(pending_runs(service, other))

        self.assertEqual([s["id"] for s in service.list_sessions(status="waiting_for_human")], [other])
        check()
        bound = service.request_decision(self.sid, "Repeat again?", [], actor="Agent1", run_id=run)
        self.assertFalse(pending_runs(service))
        service.withdraw_decision(bound["id"], reason="The answer is available.", command_id="withdraw")
        check()
        self.assertEqual(service._status(other), "waiting_for_human")
        service.resolve_decision(question["id"], "No")
        self.assertFalse(service.list_sessions(status="waiting_for_human"))
        check()

    def test_short_references_survive_paging_other_sessions_and_reply_only_reads(self):
        from aros_research.core import active_numbers, decisions
        from aros_research.views import conversation

        svc, sid = self.service, self.sid
        root = svc.store.require("research_sessions", sid)["workspace_root"]
        other = svc.create_session("Change the detector", workspace_root=root, model={"model": "fixture"},
            scope={"user_id": "u", "workspace_id": "w"}, tools=[], sync_instruction_files=False)["id"]
        with svc.store.transaction(other):
            foreign = svc.store.message(other, "Agent1", [{"type": "text", "text": "Other study"}])
        with svc.store.transaction(sid):
            first = svc.store.message(sid, "SessionSpirit", [{"type": "text", "text": "Started"}])
            svc.store.message(sid, "Agent4", [{"type": "text", "text": "Intermediate"}], kind="response")
            human = svc.store.message(sid, "human", [{"type": "text", "text": "Use both runs"}])
        question = svc.request_decision(sid, "What spacing?", ["1°", "2°"], actor="Agent1")
        svc.resolve_decision(question["id"], "1°")
        reply, = conversation(svc, sid, limit=1)["items"]
        self.assertEqual((reply["kind"], reply["active_number"]), ("decision_reply", 2))
        with svc.store.transaction(sid):
            last = svc.store.message(sid, "Agent3", [{"type": "text", "text": "Done"}])
        self.assertEqual(active_numbers.message_id(svc, sid, "1"), first)
        self.assertEqual(active_numbers.message_id(svc, other, 1), foreign)
        self.assertEqual(decisions.resolve_reference(svc, sid, "2"), question["id"])
        self.assertEqual(active_numbers.message_id(svc, sid, 3), last)
        self.assertEqual(active_numbers.message_id(svc, sid, first), first)
        for ref in (0, "01", "4", "१", "9" * 256):
            self.assertIsNone(active_numbers.message_id(svc, sid, ref))
        self.assertEqual(active_numbers.numbers(svc, sid, [last, human, last, foreign]), {last: 3})
        page = conversation(svc, sid, message_ids=[last, first])["items"]
        self.assertEqual([row["active_number"] for row in page], [1, 3])
        compiled = svc.context_state(sid)["conversation"]
        self.assertEqual([m["active_number"] for m in compiled if "active_number" in m], [1, 2, 2, 3])
        self.assertEqual([m.get("active_number") for m in compiled],
                         [m.get("active_number") for m in conversation(svc, sid)["items"]])

    def test_progress_watchers_release_sqlite_before_waiting_on_host(self):
        from concurrent.futures import ThreadPoolExecutor
        from threading import Barrier
        from aros_research.storage.connection import SQLITE_POOL_SIZE
        from aros_research.storage.sqlite_pool import SQLiteConnections

        readers = SQLITE_POOL_SIZE + 1
        waiting = Barrier(readers, timeout=10)
        connections = self.enterContext(closing(SQLiteConnections(self.app.data_dir)))
        with connections.use(), self.app.service() as service:
            pool = service.db.engine.pool

        class Host:
            def domain_state(self, scope, session_id):
                waiting.wait()
                return dict(scope=scope, session_id=session_id, state="active",
                            revision=1, interruption=None, readers=pool.checkedout())

        self.app.gateway = Host()

        def poll(_):
            with connections.use():
                return self.app.dispatch("GET", f"/v1/research/sessions/{self.sid}?view=progress")

        with ThreadPoolExecutor(max_workers=readers) as clients:
            results = list(clients.map(poll, range(readers)))
        for result in results:
            self.assertEqual(result["execution_control"]["session_id"], self.sid)
            self.assertEqual(result["execution_control"]["readers"], 0)

    def _queued_polls(self, *queries):
        from concurrent.futures import ThreadPoolExecutor
        from contextlib import ExitStack
        from aros_research.storage.connection import SQLITE_POOL_SIZE

        readers = self.app._progress_readers
        clients = self.enterContext(ThreadPoolExecutor(max_workers=len(queries)))
        with ExitStack() as occupied:
            for _ in range(SQLITE_POOL_SIZE):
                occupied.enter_context(readers.slots.turn())
            calls = [clients.submit(readers.read, self.app, sid, after) for sid, after in queries]
            self._await_queued_polls(len(queries))
            return calls

    def _await_queued_polls(self, count):
        from time import monotonic, sleep

        readers = self.app._progress_readers
        deadline = monotonic() + 5
        while monotonic() < deadline:
            with readers.lock:
                if readers.waiting and len(readers.waiting[0]) == count:
                    return
            sleep(0.001)
        self.fail("Readers did not queue before the snapshot")

    def test_overlapping_polls_share_connection_setup_until_the_read_snapshot(self):
        from concurrent.futures import ThreadPoolExecutor
        from contextlib import contextmanager
        from threading import Event
        from unittest.mock import patch

        opened, release = Event(), Event()
        original = self.app.service
        readers = self.app._progress_readers
        cursor = self.service.store.event_cursor(self.sid)

        @contextmanager
        def opening(**options):
            with original(**options) as service:
                self.assertFalse(service.db.in_transaction)
                opened.set()
                self.assertTrue(release.wait(10))
                yield service

        with patch.object(self.app, "service", opening), ThreadPoolExecutor(max_workers=2) as pool:
            first = pool.submit(readers.read, self.app, self.sid, cursor)
            try:
                self.assertTrue(opened.wait(5))
                with self.service.store.transaction(self.sid):
                    self.service.store.event(self.sid, "progress_updated", {"value": 11})
                latest = self.service.store.event_cursor(self.sid)
                second = pool.submit(readers.read, self.app, self.sid, latest)
                self._await_queued_polls(2)
            finally:
                release.set()
            self.assertEqual([row["seq"] for row in first.result()["event_page"]], [latest])
            self.assertEqual(second.result()["event_page"], [])

    def test_overlapping_polls_keep_cursors_and_route_control_by_session(self):
        from unittest.mock import Mock

        service = self.service
        other = service.create_session("Check setup", scope={"user_id": "v", "workspace_id": "other"},
            workspace_root=str(self.app.data_dir), model={"model": "fixture"}, tools=[],
            sync_instruction_files=False)["id"]
        cursor = service.store.event_cursor(self.sid)
        with service.store.transaction(self.sid):
            service.store.event(self.sid, "progress_updated", {"value": 7})
        latest = service.store.event_cursor(self.sid)
        self.assertGreater(latest, cursor + 1)
        gateway = self.app.gateway = Mock()
        gateway.domain_states.return_value = [
            dict(scope={"user_id": "v", "workspace_id": "other"}, session_id=other, state="paused",
                 revision=9, interruption=None)]
        gateway.domain_state.return_value = dict(scope={"user_id": "u", "workspace_id": "w"},
            session_id=self.sid, state="running", revision=3, interruption=None)
        first, current, second = self._queued_polls((self.sid, cursor), (self.sid, latest), (other, None))
        page = first.result(timeout=5)
        self.assertEqual([event["seq"] for event in page["event_page"]], [latest])
        self.assertEqual(current.result(timeout=5)["event_page"], [])
        self.assertEqual(page["execution_control"]["revision"], 3)
        other_page = second.result(timeout=5)
        self.assertNotIn("event_page", other_page)
        self.assertEqual(other_page["execution_control"]["revision"], 9)
        gateway.domain_states.assert_called_once()
        self.assertCountEqual([row["session_id"] for row in gateway.domain_states.call_args.args[0]], [self.sid, other])

    def test_one_unknown_session_or_bad_cursor_does_not_fail_other_polls(self):
        for bad, error in ((("absent", 0), KeyError), ((self.sid, -1), ValueError),
                           ((self.sid, 1 << 70), ValueError)):
            with self.subTest(bad=bad):
                missing, valid = self._queued_polls(bad, (self.sid, 0))
                with self.assertRaises(error):
                    missing.result(timeout=5)
                self.assertEqual(valid.result(timeout=5)["event_page"][0]["seq"], 1)

    def test_poll_started_during_host_lookup_sees_intervening_commit(self):
        from concurrent.futures import ThreadPoolExecutor
        from threading import Event

        entered, release = Event(), Event()

        class Host:
            def domain_state(self, scope, session_id):
                if not entered.is_set():
                    entered.set()
                    release.wait(10)
                return dict(scope=scope, session_id=session_id, state="running", revision=1, interruption=None)

        self.app.gateway = Host()
        cursor = self.service.store.event_cursor(self.sid)
        path = f"/v1/research/sessions/{self.sid}?view=progress&events_after={cursor}"
        with ThreadPoolExecutor(max_workers=2) as clients:
            before = clients.submit(self.app.dispatch, "GET", path)
            try:
                self.assertTrue(entered.wait(5))
                with self.service.store.transaction(self.sid):
                    self.service.store.event(self.sid, "progress_updated", {"value": 15})
                after = clients.submit(self.app.dispatch, "GET", path).result(timeout=5)
                self.assertEqual([row["seq"] for row in after["event_page"]], [cursor + 1])
            finally:
                release.set()
            self.assertEqual(before.result()["event_page"], [])

    def test_empty_progress_page_keeps_state_and_distinguishes_unknown_session(self):
        from aros_research.views import progress

        cursor = self.service.store.event_cursor(self.sid)
        page = progress(self.service, self.sid, events_after=cursor)
        self.assertEqual(page["event_page"], [])
        self.assertEqual(page["status"], self.service._status(self.sid))
        step = self.service.store.require("research_steps", self.step)
        self.assertEqual(page["current_loop"], step["loop_id"])
        self.assertEqual(page["main_run"]["id"], self.main)
        with self.assertRaises(KeyError) as missing:
            progress(self.service, "absent", events_after=cursor)
        self.assertEqual(missing.exception.args, ("absent",))
        with self.assertRaises(KeyError):
            self.service.events("absent", after=cursor)
        with self.assertRaises(ValueError):
            progress(self.service, self.sid, events_after=-1)

    def test_event_cursors_use_the_same_range_in_both_views(self):
        url = f"/v1/research/sessions/{self.sid}"
        last = 2**63 - 1
        self.assertEqual(self.app.dispatch("GET", f"{url}/events?after={last}"), [])
        page = self.app.dispatch("GET", f"{url}?view=progress&events_after={last}")
        self.assertEqual(page["event_page"], [])
        for path in ("/events?after=", "?view=progress&events_after="):
            for after in (-1, 2**63):
                with self.subTest(path=path, after=after), self.assertRaises(ValueError):
                    self.app.dispatch("GET", f"{url}{path}{after}")

    def test_progress_can_follow_the_same_event_sequence_across_a_page_boundary(self):
        url = f"/v1/research/sessions/{self.sid}"
        with self.service.store.transaction(self.sid):
            start = self.service.store.event_cursor(self.sid)
            for i in range(207):
                self.service.store.event(self.sid, "progress_updated", {"value": i})
        plain = self.app.dispatch("GET", url + "?view=progress")
        self.assertNotIn("event_page", plain)
        for count in (200, 7, 0):
            page = self.app.dispatch("GET", url + f"?view=progress&events_after={start}")
            events = page.pop("event_page")
            self.assertEqual(page, plain)
            self.assertEqual(events, self.app.dispatch("GET", url + f"/events?after={start}"))
            self.assertEqual(len(events), count)
            if events:
                start = events[-1]["seq"]

    def test_watch_cursors_follow_this_session_even_when_only_activity_moves(self):
        url = f"/v1/research/sessions/{self.sid}/events?view=cursor"
        start = self.app.dispatch("GET", url)
        with self.service.store.transaction(self.sid):
            self.service.store.event(self.sid, "calculation", {"readings": "1.2 " * 10000})
        current = self.app.dispatch("GET", url)
        self.assertGreater(current["last_event_seq"], start["last_event_seq"])
        self.assertEqual(current["last_message_seq"], start["last_message_seq"])
        with self.service.store.transaction(self.sid):
            self.service.store.message(self.sid, "human", [{"type": "text", "text": "Also compare the residuals."}])
        final = self.app.dispatch("GET", url)
        self.assertGreater(final["last_message_seq"], current["last_message_seq"])
        self.assertEqual(final["last_event_seq"], self.service.store.event_cursor(self.sid))
        self.assertEqual(final["last_message_seq"], self.service.store.one(
            "SELECT MAX(seq) AS n FROM research_messages WHERE session_id=:sid", {"sid": self.sid})["n"])

    def test_reading_replies_without_counters_keeps_implicit_steps_and_avoids_host_work(self):
        from unittest.mock import patch

        with self.service.store.transaction(self.sid):
            for n in (1, 2):
                self.service.store.message(self.sid, "Agent1", [{"type": "text", "text": f"Reading {n}"}],
                    source_run_id=self.main, source_message_id=f"answer-{n}", step_id=self.step if n == 1 else None)
        work = {"as_of": "now", "started_at": "start", "messages": [
            {"message_id": f"answer-{n}", "occurred_at": str(n), "known_total_tokens": count}
            for n, count in [(1, 17), (2, 23)]]}
        url = f"/v1/research/sessions/{self.sid}"
        for suffix, key in (("/messages?limit=1", "items"), ("?view=workspace", "conversation")):
            with patch("aros_research.work_views.native_work", return_value={self.main: work}) as read:
                page = self.app.dispatch("GET", url + suffix)[key]
                read.assert_called_once()
                self.assertEqual(page[-1]["work"]["known_total_tokens"], 6)
                self.assertEqual(page[-1]["step_ordinal"], 1)
                lean = self.app.dispatch("GET", url + suffix + "&include_work=false")[key]
                read.assert_called_once()
                self.assertEqual(lean, [{k: v for k, v in message.items() if k != "work"} for message in page])

    def test_watch_follows_replies_and_decisions_without_rereading_the_conversation(self):
        from unittest.mock import patch
        from aros_research import views

        service, sid = self.service, self.sid
        url = f"/v1/research/sessions/{sid}?view=workspace"
        question = service.request_decision(sid, "Which grid?", ["1°", "2°"], actor="Agent1", step_id=self.step)
        for answered in (False, True):
            if answered:
                service.resolve_decision(question["id"], "1°")
            workspace = self.app.dispatch("GET", url)
            with patch.object(views, "conversation", side_effect=AssertionError("messages have their own cursor")):
                watch = self.app.dispatch("GET", url + "&projection=watch")
            for key in ("status", "goal_revision", "main_run", "decisions", "last_event_seq", "execution_control"):
                self.assertEqual(watch[key], workspace[key])
            self.assertEqual(watch["last_message_seq"], workspace["conversation"][-1]["seq"])
            self.assertEqual([row["id"] for row in watch["runs"]], [self.main])
            for key in ("steps", "conversation", "goal_versions", "run_history", "usage"):
                self.assertNotIn(key, watch)

    def test_panel_refresh_keeps_live_bindings_and_omits_already_paged_text(self):
        from unittest.mock import patch
        from aros_research import outputs, views

        service, sid = self.service, self.sid
        url = f"/v1/research/sessions/{sid}?view=workspace&include_work=false"
        with service.store.transaction(sid):
            for i in range(83):
                last = service.store.message(sid, "Agent1", [{"type": "text", "text": f"测量 {i} " + "x"*4096}],
                    source_run_id=self.main, kind="response")
        original = self.app.dispatch("GET", url)
        with service.store.transaction(sid):
            outputs.associate(service, last, {"source_run_id": self.main, "artifacts": [{"path": "plot.csv"}],
                "files": [{"mode": "current", "path": "plot.csv"}]})
        with patch.object(views, "conversation", side_effect=AssertionError("reloaded message bodies")):
            panel = self.app.dispatch("GET", url + "&projection=panel")
        self.assertEqual(panel["projection"], "panel")
        self.assertEqual(len(panel["conversation"]), 80)
        self.assertEqual(panel["conversation"][-1]["outputs"], {"files": [{"mode": "current", "path": "plot.csv"}]})
        for row, full in zip(panel["conversation"], original["conversation"]):
            self.assertNotIn("content", row)
            for field in ("seq", "id", "actor", "kind", "step_id", "source_run_id", "step_ordinal"):
                self.assertEqual(row[field], full[field])
        for key in ("runs", "run_history", "decisions", "usage", "budget", "goal", "main_run"):
            self.assertEqual(panel[key], original[key])
        for step, full in zip(panel["steps"], original["steps"], strict=True):
            self.assertEqual(step, {k: full[k] for k in step})
        self.assertEqual(self.app.dispatch("GET", url)["conversation"][-1]["content"],
                         original["conversation"][-1]["content"])

    def test_watch_retains_preparation_and_parallel_reply_streams(self):
        from aros_research.spirit.dialogue import spirit
        from aros_research import trace_files, work_views
        import json

        service = self.service
        root = service.store.require("research_sessions", self.sid)["workspace_root"]
        sid = service.create_session("Find the first minimum", workspace_root=root, model={"model": "fixture"},
            scope={"user_id": "u", "workspace_id": "w"}, tools=[], sync_instruction_files=False)["id"]
        spirit(service, sid)
        url = f"/v1/research/sessions/{sid}?view=workspace"
        watch = self.app.dispatch("GET", url + "&projection=watch")
        opening, = watch["runs"]
        self.assertTrue(opening["location"]["initial"])
        with service.store.transaction(sid):
            service.db.execute("""INSERT INTO research_runs
                (id,session_id,kind,actor,parent_run_id,spec,control_data,status,created_at)
                SELECT 'parallel',session_id,'branch','Agent2',id,spec,control_data,'running','2099-01-01T00:00:00Z'
                FROM research_runs WHERE id=:id""", {"id": opening["id"]})
        watch = self.app.dispatch("GET", url + "&projection=watch")
        self.assertEqual(watch["main_run"]["id"], "parallel")
        self.assertEqual([row["id"] for row in watch["runs"]], [opening["id"], "parallel"])
        self.assertTrue(watch["runs"][-1]["location"]["initial"])
        # Earlier Spirit records relied on the preparation event, without a purpose marker.
        with service.store.transaction(sid):
            service.db.execute("""UPDATE research_run_contexts SET checkpoint='{}',trace_checkpoint=NULL
                WHERE run_id=:run""", {"run": opening["id"]})
        self.assertEqual(work_views.run_steps(service, sid, ["parallel"])["parallel"]["step_ordinal"], 0)
        command = trace_files.enqueue_native(service, run_id="parallel", through_event=3)
        saved = service.store.one("SELECT seq,payload FROM research_outbox WHERE command_id=:id", {"id": command})
        path = trace_files._native_directory(service, json.loads(saved["payload"]), saved["seq"])
        self.assertIn("/trace/Step_0/Agent2_", path)

    def test_page_and_activity_read_only_visible_legacy_titles(self):
        from unittest.mock import patch
        from aros_research import trace_history, trace_views, views
        from aros_research.core.store import encode

        service, sid = self.service, self.sid
        with service.store.transaction(sid):
            # Same timestamp on both sides of a batch boundary. None of
            # these older Runs has a saved title or an explicit Step.
            for index in reversed(range(270)):
                task = f"scan-{index:03d}"
                domain = {"kind": "research_task", "id": task, "session_id": sid}
                content = [{"type": "text", "text": encode({"question": task + ' 测量'})}]
                service.db.execute("""INSERT INTO research_runs
                    (id,session_id,actor,kind,parent_run_id,spec,control_data,status,consumed,usage,created_at)
                    VALUES(:id,:sid,'Knowledge','auxiliary',:parent,:spec,:control,'completed',1,:usage,:created)""",
                    {"id": task, "sid": sid, "parent": self.main, "spec": encode({"domain": domain,
                     "messages": [{}, {"content": content}]}), "control": encode({"spec": {"domain": domain},
                     "snapshot": {}}), "usage": encode({"total_tokens": 7}), "created": "2026-01-01T00:00:00Z"})
        with patch.object(trace_views, "spec_projection", wraps=trace_views.spec_projection) as title:
            workspace = views.session_view(service, sid, view="workspace")
            self.assertEqual(workspace["run_history"]["sections"]["knowledge"]["total"], 270)
            self.assertEqual(workspace["usage"]["known_total_tokens"], 270 * 7)
            self.assertEqual([row["id"] for row in workspace["runs"]], [self.main])
            title.assert_not_called()
            visited = []
            resolve = trace_history.locations
            def located(rows):
                visited.extend(row["id"] for row in rows)
                return resolve(rows)
            with patch.object(trace_history, "locations", located):
                page = trace_history.page(service, sid, section="knowledge", around="scan-257", limit=4)
            self.assertCountEqual(visited, [self.main, "scan-254", "scan-255", "scan-256", "scan-257"])
            self.assertEqual(title.call_count, 4)
        self.assertEqual([row["title"] for row in page["items"]], [f"scan-{i} 测量" for i in range(254, 258)])
        self.assertEqual(page["start"], 254)
        self.assertEqual(page["statistics"], {"total": 270, "statuses": {"completed": 270}})
        parent, = page["ancestors"]
        self.assertEqual((parent["id"], parent["location"]), (self.main, {"step": self.step}))
        self.assertNotIn("usage", parent)
        self.assertNotIn("delegations", parent)
        self.assertTrue(all(row["location"] == parent["location"] for row in page["items"]))
        next_page = trace_history.page(service, sid, section="knowledge", after=page["last_id"], limit=4)
        self.assertEqual(next_page["first_id"], "scan-258")
        self.assertEqual(page, trace_history.page(service, sid, section="knowledge",
                                                  before=next_page["first_id"], limit=4))
        for field, cursor, start in (("before", "scan-000", 0), ("after", "scan-269", 270)):
            edge = trace_history.page(service, sid, section="knowledge", **{field: cursor})
            self.assertEqual((edge["items"], edge["start"], edge["has_before"], edge["has_after"]),
                             ([], start, start > 0, start == 0))
        with self.assertRaisesRegex(ValueError, "not in this history section"):
            trace_history.page(service, sid, section="scaling", around="scan-257")

    def test_a_parent_in_another_session_is_not_a_path_to_its_step(self):
        from aros_research import trace_history
        from aros_research.core.dispatch import admit_step

        service = self.service
        session = service.store.require("research_sessions", self.sid)
        other = service.create_session("A separate project", scope={"user_id": "other", "workspace_id": "lab"},
            workspace_root=session["workspace_root"], model={"model": "fixture"}, tools=[],
            sync_instruction_files=False)["id"]
        service.start_loop(other, include_snapshot=False)
        other_run = admit_step(service, other, execution_allowed=True)
        with service.store.transaction(self.sid):
            service.db.execute("""UPDATE research_runs SET parent_run_id=:foreign_run WHERE id=:id""",
                               {"foreign_run": other_run, "id": self.main})
        for selection in ({}, {"run_id": self.main}, {"step_id": self.step}):
            page = trace_history.page(service, self.sid, **selection)
            self.assertEqual([row["id"] for row in page["items"]], [self.main])
            self.assertEqual(page["ancestors"], [])
        self.assertEqual(trace_history.page(service, self.sid, run_id=other_run)["items"], [])
        with self.assertRaisesRegex(ValueError, "not in this history section"):
            trace_history.page(service, self.sid, after=other_run)

    def test_review_and_nested_task_keep_the_parent_step_and_core_totals(self):
        from aros_research import trace_history, views
        from aros_research.core.store import encode

        service, sid = self.service, self.sid
        with service.store.transaction(sid):
            for run, actor, kind, parent in [("review", "SessionSpirit", "spirit", None),
                    ("memory", "Memory/Navigator", "auxiliary", "review"),
                    ("reader", "TTCS/Reader", "auxiliary", "memory")]:
                spec = {"domain": {"kind": "research_task", "id": "long-memory:" + run, "session_id": sid}}
                service.db.execute("""INSERT INTO research_runs
                    (id,session_id,actor,kind,parent_run_id,spec,control_data,status,created_at)
                    VALUES(:id,:sid,:actor,:kind,:parent,:spec,:control,'running',:created)""",
                    {"id": run, "sid": sid, "actor": actor, "kind": kind, "parent": parent, "spec": encode(spec),
                     "control": encode({"spec": spec, "snapshot": {"turn_count": 70}}), "created": "2026-01-01T00:00:00Z"})
            service.store.save_run_context("review", {"after_step_id": self.step, "purpose": "review"})
            service.db.execute("UPDATE research_runs SET trace_snapshot=:snapshot,control_data=:control WHERE id=:id",
                {"id": self.main, "snapshot": encode({"turn_count": 5}),
                 "control": encode({"model_queue": {"completed_ms": 83}})})
        workspace = views.session_view(service, sid, view="workspace")
        step, = workspace["steps"]
        self.assertEqual((step["turn_count"], step["model_queue_ms"]), (5, 83))
        self.assertEqual(workspace["run_history"]["sections"]["memory"]["total"], 1)
        related = trace_history.step_runs(service, sid, self.step)
        self.assertEqual({row["id"] for row in related}, {self.main, "review", "memory", "reader"})
        reader = trace_history.page(service, sid, section="scaling", step_id=self.step)
        self.assertEqual(reader["items"][0]["id"], "reader")
        self.assertEqual(reader["ancestors"][0]["owner_ref"]["job_id"], "memory")
        self.assertEqual(trace_history.page(service, sid, run_id="reader"), reader)
        self.assertEqual(trace_history.page(service, sid, section="scaling"), reader)
        from aros_research import trace_files, work_views
        import json

        self.assertEqual(work_views.run_steps(service, sid, ["reader"])["reader"]["step_ordinal"], 1)
        def export(through):
            command = trace_files.enqueue_native(service, run_id="reader", through_event=through)
            row = service.store.one("SELECT seq,payload FROM research_outbox WHERE command_id=:id", {"id": command})
            return trace_files._native_directory(service, json.loads(row["payload"]), row["seq"])
        path = export(1)
        self.assertIn("/trace/Step_1/TTCS-Reader_", path)
        with service.store.transaction(sid):
            service.db.execute("UPDATE research_runs SET parent_run_id=NULL WHERE id='reader'")
        self.assertEqual(export(2), path)
