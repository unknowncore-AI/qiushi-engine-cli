from collections import Counter
from contextlib import contextmanager
import threading
import unittest

from aros_research.work_discovery import ScopedWork
from aros_research.worker import ResearchWorker


class Application:
    @contextmanager
    def service(self):
        yield self


class WorkFairnessTests(unittest.TestCase):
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
