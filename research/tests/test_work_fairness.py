from collections import Counter
from contextlib import contextmanager
import sqlite3
import threading
import unittest
from unittest.mock import patch

from aros_research.work_discovery import ScopedWork
from aros_research.worker import ResearchWorker


class Application:
    @contextmanager
    def service(self, *, sql_only=False):
        yield self


class WorkFairnessTests(unittest.TestCase):
    def test_knowledge_discovery_preserves_scope_rotation_across_large_batches(self):
        import json
        from pathlib import Path
        from tempfile import TemporaryDirectory
        from aros_research.knowledge import KnowledgeService
        from aros_research.knowledge.work import KnowledgeDiscovery

        root = Path(self.enterContext(TemporaryDirectory()))
        service = KnowledgeService(None, state_path=root / "knowledge.sqlite", search_providers=[])
        self.addCleanup(service.close)
        owners = [f"reader-{i:03}" for i in range(512)]
        records = [{"id": owner + suffix, "scope": json.dumps({"user_id": owner, "workspace_id": "lab"})}
                   for owner in owners for suffix in ("-a", "-b")]
        service.db.executemany("""INSERT INTO knowledge_searches(key,operation_id,scope_json,request_json)
            VALUES(:id,:id,:scope,'{}')""", records[::-1])

        for capacity in (256, 512):
            with self.subTest(capacity=capacity):
                discovery = KnowledgeDiscovery(capacity)
                for suffix in ("-a", "-b", "-a"):
                    observed = [json.loads(data)["operation_id"] for _ in range(len(owners) // capacity)
                                for kind, data in discovery.pending(service) if kind == "knowledge_search"]
                    self.assertEqual(observed, [owner + suffix for owner in owners])

    def run_work(self, scopes, count, *, arrive=None):
        worker = ResearchWorker(Application(), workers=1, interval=0)
        pending = dict(scopes)
        observed = []
        done, release = threading.Event(), threading.Event()

        def discover():
            with worker.lock:
                return ScopedWork(list(pending), dict(pending))

        def advance(kind, ident):
            key = kind, ident
            observed.append(pending[key])
            if arrive:
                with worker.lock:
                    arrive(pending, key, len(observed))
            if len(observed) == count:
                done.set()
                if not release.wait(5):
                    raise TimeoutError("Scheduling observation did not finish")

        worker._discovery_sources = lambda: {"pending": discover}
        worker._advance_support = advance
        try:
            worker.start()
            self.assertTrue(done.wait(5), observed)
        finally:
            worker.maintenance.begin_shutdown()
            release.set()
            worker.close()
        return observed

    def test_many_projects_and_workspaces_do_not_multiply_a_users_share(self):
        scopes = {("background", str(i)): {"user_id": "large", "workspace_id": "w" + str(i // 10),
                  "project_id": "p" + str(i)} for i in range(100)}
        scopes[("background", "small")] = {"user_id": "small", "workspace_id": "w", "project_id": "p"}
        observed = self.run_work(scopes, 40)
        self.assertEqual(Counter(scope["user_id"] for scope in observed), {"large": 20, "small": 20})
        self.assertEqual(Counter(scope["workspace_id"] for scope in observed if scope["user_id"] == "large"),
                         {"w" + str(i): 2 for i in range(10)})

    def test_a_busy_project_cannot_take_its_workspaces_siblings_share(self):
        scopes = {("background", str(i)): {"user_id": "u", "workspace_id": "w1", "project_id": "p" + str(i)}
                  for i in range(100)}
        scopes[("background", "small")] = {"user_id": "u", "workspace_id": "w2", "project_id": "p"}
        observed = self.run_work(scopes, 40)
        self.assertEqual(Counter(scope["workspace_id"] for scope in observed), {"w1": 20, "w2": 20})

    def test_continuous_new_users_do_not_starve_an_existing_user(self):
        retained = ("background", "retained")
        scopes = {retained: {"user_id": "retained", "workspace_id": "w"}}

        def arrive(pending, key, index):
            if key != retained:
                pending.pop(key)
            pending[("background", "arrival-" + str(index))] = {"user_id": str(index), "workspace_id": "w"}

        observed = self.run_work(scopes, 20, arrive=arrive)
        self.assertGreaterEqual(sum(scope["user_id"] == "retained" for scope in observed), 5)

    def test_interactive_work_does_not_spend_the_same_users_background_turn(self):
        worker = ResearchWorker(Application(), workers=1)
        self.addCleanup(worker.close)
        chat = ("session", "a")
        imports = {("background", "a"), ("background", "b")}
        worker.discovery.work_scopes = {k: {"user_id": k[1], "workspace_id": "lab"} for k in imports | {chat}}
        observed = []
        for tick in range(20):
            worker.poll_at = dict.fromkeys(imports, tick + 0.5)
            self.assertEqual(worker._select(imports | {chat}, tick, resolve=False), [chat])
            worker.active.add(chat)
            observed.extend(worker._select(imports, tick + 0.5, resolve=False))
            worker.active.clear()
        self.assertEqual(Counter(observed), {key: 10 for key in imports})

    def test_other_projects_cannot_choose_between_a_projects_waits_and_background_work(self):
        for slots in (1, 4):
            for sibling_kind in ("knowledge", "ttcs"):
                with self.subTest(slots=slots, sibling=sibling_kind):
                    worker = ResearchWorker(Application(), workers=slots)
                    self.addCleanup(worker.close)
                    pending = set()
                    for project, kinds in (("a", ("knowledge", "ttcs")), ("b", (sibling_kind,))):
                        for kind in kinds:
                            for i in range(slots):
                                key = (kind, project + str(i))
                                pending.add(key)
                                worker.discovery.work_scopes[key] = {
                                    "user_id": "u", "workspace_id": "lab", "project_id": project}
                                if kind == "knowledge":
                                    worker.knowledge_demand.add(key)
                    counts = Counter((ident[0], kind) for tick in range(64 // slots)
                                     for kind, ident in worker._select(pending, tick, resolve=False))
                    self.assertEqual(counts, {("a", "knowledge"): 16, ("a", "ttcs"): 16,
                                              ("b", sibling_kind): 32})

    def test_collection_deadline_survives_a_gap_before_discovery(self):
        from aros_research.loop_work import LoopWorkBusy

        for kind, handler in (("session", "_advance_session"), ("main_tools", "_advance_tools")):
            for requested in (False, True):
                with self.subTest(kind=kind, requested=requested), patch("aros_research.worker.time") as clock:
                    worker = ResearchWorker(Application(), workers=1, interval=1)
                    self.addCleanup(worker.close)
                    worker._discovery_sources = lambda: {"pending": lambda: []}
                    worker.poll_at[("discover", "pending")] = 200
                    worker._submit = lambda _, key: worker._advance(key)
                    key = (kind, "id")
                    worker.requested.add(key)
                    clock.monotonic.return_value = 100
                    attempts = []

                    def locked(_):
                        attempts.append(clock.monotonic())
                        raise LoopWorkBusy("held")

                    def next_turn(_):
                        clock.monotonic.return_value += 0.25
                        if clock.monotonic() == 100.5:
                            worker.discovered["pending"] = {key}
                            if requested:
                                worker.requested.add(key)
                        elif clock.monotonic() > 101:
                            worker.stopped.set()

                    with patch.object(worker, handler, locked), patch.object(worker.changed, "wait", next_turn):
                        worker._run()
                    self.assertEqual(attempts, [100, 100.5 if requested else 101])

    def test_first_collection_uses_one_poll_interval_without_blocking_explicit_input(self):
        worker = ResearchWorker(Application(), workers=2, interval=1)
        self.addCleanup(worker.close)
        session, run = ("session", "s"), ("main_tools", "r")
        worker.first_collection[run] = session
        worker.requested.add(run)
        pending = {session, run}
        self.assertEqual(worker._select(pending, 1, resolve=False), [run])
        worker.requested.clear()
        worker.active.add(run)
        self.assertEqual(worker._select(pending, 1.1, resolve=False), [])
        worker.requested.add(session)
        self.assertEqual(worker._select(pending, 1.2, resolve=False), [session])
        worker.requested.clear()
        self.assertEqual(worker._select(pending, 2, resolve=False), [session])

    def test_collect_new_runs_before_repolling_their_sessions(self):
        app = Application()
        app.universe_executable = None
        app.advance = lambda *args, **kwargs: None
        worker = ResearchWorker(app, workers=16)
        self.addCleanup(worker.close)
        sessions = {("session", str(i)) for i in range(30)}
        runs = {("main_tools", sid) for _, sid in sessions}
        worker.work_at = dict.fromkeys(sessions, 1)
        with patch("aros_research.purge.session_selected", return_value=False), \
                patch("aros_research.core.execution_control.dispatch_controls"), \
                patch("aros_research.core.execution_control.interrupted", return_value=False), \
                patch("aros_research.core.dispatch.pending_runs", side_effect=lambda _, sid: [{"id": sid}]):
            for _, sid in sessions:
                worker._advance_session(sid)
            pending = sessions | runs
            worker.requested.intersection_update(pending)
            first = set(worker._select(pending, 2, resolve=False))
            self.assertEqual(len(first), 16)
            self.assertTrue(first <= runs)
            worker.requested.difference_update(first)
            worker.active.update(first)
            # A busy model must not block an explicit message or cause a
            # second Run poll while the original one is still in progress.
            slow = next(iter(first))
            worker._advance_session(slow[1])
            self.assertNotIn(slow, worker.requested)
            worker.active.clear()
            for key in first:
                worker.poll_at[key] = 60
                worker._advance_session(key[1])
                self.assertNotIn(key, worker.requested)
            user = ("session", next(iter(runs - first))[1])
            worker.requested.add(user)
            second = set(worker._select(pending, 3, resolve=False))
            self.assertIn(user, second)
            self.assertEqual(second & runs, runs - first)

    def test_new_run_and_pause_do_not_wait_for_memory_storage_or_next_poll(self):
        app = Application()
        app.universe_executable = "configured"
        worker = ResearchWorker(app, workers=1, interval=60)
        waiting, release, tool, paused = (threading.Event() for _ in range(4))

        def check_storage(domain):
            waiting.set()
            if not release.wait(5):
                raise TimeoutError("Storage was never released")
            return False

        def requests():
            keys = worker._unscoped_work()
            return ScopedWork(keys, {k: {"user_id": "owner", "workspace_id": "lab"} for k in keys})

        app.has_domain = check_storage
        app.advance = lambda *args, **kwargs: None
        worker._discovery_sources = lambda: {"requests": requests}
        worker._advance_control = lambda sid: paused.set() if sid == "other" else None
        worker._advance_tools = lambda run_id: tool.set()
        with patch("aros_research.purge.session_selected", return_value=False), \
                patch("aros_research.core.execution_control.dispatch_controls"), \
                patch("aros_research.core.execution_control.interrupted", return_value=False), \
                patch("aros_research.core.dispatch.pending_runs", return_value=[{"id": "new-run"}]), \
                patch("aros_research.spirit.memory_access.sync_files"):
            try:
                worker.wake("first")
                worker.start()
                self.assertTrue(waiting.wait(2))
                self.assertTrue(tool.wait(2))
                worker.wake("other")
                self.assertTrue(paused.wait(2))
                self.assertFalse(release.is_set())
            finally:
                release.set()
                worker.close()

    def test_missing_memory_session_does_not_block_the_remaining_batches(self):
        app = Application()
        app.universe_executable = "configured"
        app.has_domain = lambda domain: True
        worker = ResearchWorker(app)
        self.addCleanup(worker.close)
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        db.row_factory = sqlite3.Row
        db.executescript("""
            CREATE TABLE research_sessions(id TEXT PRIMARY KEY, scope TEXT, paused INTEGER, cancelled INTEGER);
            CREATE TABLE research_deleted_objects(kind TEXT, id TEXT, deleted_at TEXT);
            CREATE TABLE research_purge_sessions(session_id TEXT);
            INSERT INTO research_deleted_objects VALUES('session','7','deleted');
            INSERT INTO research_purge_sessions VALUES('8');
        """)
        db.executemany("INSERT INTO research_sessions VALUES (?, ?, ?, ?)",
                       ((str(i), '{"user_id":"u"}', i == 5, i == 6) for i in range(515)))
        app.db = db
        scans = []
        db.set_trace_callback(scans.append)
        due = ["missing", *(str(i) for i in reversed(range(515)))]
        with patch("aros_research.long_memory_access.owner") as owner:
            owner.return_value.pending_ids.return_value = []
            owner.return_value.due_sessions.return_value = due
            jobs = worker.discovery.long_memory()
        self.assertEqual(len(scans), 3)
        self.assertEqual(jobs.items, [("history_admit", i) for i in due if i not in {"missing", "5", "6", "7", "8"}])
        self.assertEqual(jobs.scopes, dict.fromkeys(jobs.items, {"user_id": "u"}))

    def test_scope_queue_holds_one_candidate_per_lane_and_demand_class(self):
        from aros_research.work_queue import WorkQueue
        keys = [("support_tools", str(i)) for i in range(10000)]
        scope = ("material", "u", "w", "p")
        scopes = dict.fromkeys(keys, scope)
        queue = WorkQueue(keys, scopes, lane=ResearchWorker._lane, demanded={keys[-1]}, requested={keys[-2]},
                          work_at={key: i for i, key in enumerate(keys)}, active=(), owners={})
        self.assertEqual(set(queue.heads({"background": 1})), {keys[0], keys[-1]})
        queue.remove(keys[0])
        self.assertEqual(set(queue.heads({"background": 1})), {keys[1], keys[-1]})
        self.assertEqual(queue.heads({"background": 0}), [])

    def test_exports_share_one_writer_per_session_without_blocking_other_work(self):
        from aros_research.work_queue import WorkQueue

        older, newer, other, unknown = [("trace_export", name) for name in ("z", "a", "b", "c")]
        sibling = ("support_tools", "same-user")
        owners = {older: {"trace_session_id": "first"}, newer: {"trace_session_id": "first"},
                  other: {"trace_session_id": "second"}, unknown: None}
        keys = [newer, unknown, other, sibling, older]
        scopes = dict.fromkeys(keys, ("material", "u", "w", "p"))

        def admitted(active=(), requested=(), age=1):
            work_at = dict.fromkeys(keys, 2)
            work_at[older] = age
            queue = WorkQueue([k for k in keys if k not in active], scopes, lane=ResearchWorker._lane,
                              demanded=set(), requested=requested, work_at=work_at,
                              active=active, owners=owners)
            result = []
            while heads := queue.heads({"background": 5}):
                self.assertEqual(len(heads), 1)
                result.extend(heads)
                queue.remove(heads[0])
            return set(result)

        independent = {other, unknown, sibling}
        self.assertEqual(admitted(), independent | {older})
        self.assertEqual(admitted(active={older}), independent)
        self.assertEqual(admitted(requested={newer}, age=2), independent | {newer})
        self.assertEqual(admitted(age=3), independent | {newer})

    def test_trace_discovery_bounds_waiting_targets_and_honours_concurrent_admission(self):
        worker = ResearchWorker(Application(), workers=1)
        self.addCleanup(worker.close)
        source = "trace_files"
        keys = [("trace_export", str(i)) for i in range(worker.discovery.TRACE_PAGE_SIZE + 1)]
        owners = {key: {"trace_session_id": key[1]} for key in keys}
        calls = []

        def discover():
            calls.append(None)
            if len(calls) == 1:
                return ScopedWork(keys[:-1], owners, paged=True)
            # While discovery reads the next page, another command is admitted.
            with worker.lock:
                worker.discovered[source].remove(keys[1])
            return ScopedWork(keys[-1:], owners, paged=True)

        worker._discovery_sources = lambda: {source: discover}
        worker._advance_admitted(("discover", source))
        worker._advance_admitted(("discover", source))
        self.assertEqual(len(calls), 1)
        worker.discovered[source].remove(keys[0])
        worker._advance_admitted(("discover", source))
        self.assertEqual(len(calls), 2)
        self.assertEqual(worker.discovered[source], set(keys[2:]))
