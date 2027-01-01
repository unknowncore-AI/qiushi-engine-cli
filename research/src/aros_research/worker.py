"""Advance durable research domains; model turns continue in the Rust host."""
from __future__ import annotations

from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
import logging
import json
import random
import threading
import time

from .client import HarnessError, LocalHostRefused
from .external_tools import ExternalTools
from .maintenance import Maintenance
from .storage.connection import POSTGRES_POOL_SIZE, SQLITE_POOL_SIZE
from .loop_work import LoopWorkBusy, nonblocking
from .work_discovery import DiscoveryPage, KnowledgeWork, PendingResearch, ScopedWork
from .support_tool_errors import tool_failures
from .work_fairness import WorkFairness
from .work_queue import WorkQueue
from .work_scopes import RESEARCH_WORK

LOG = logging.getLogger(__name__)
INTERACTIVE = {"session", "context", "copilot", "main_tools"}
CONTROL = {"control", "group_control", "purge"}


def _host_refused(error):
    # The shutdown handler rejects new work before dispatch. A generic 503
    # may instead follow a request that was already processed.
    return isinstance(error, LocalHostRefused) or (
        isinstance(error, HarnessError) and error.status == 503 and error.error.get("code") == "host_draining"
    )


def retry_delay(attempt, *, host_refusal=False):
    # A local restart can finish in a second. Keep the longer delay for
    # timeouts, rate limits and requests that may already have been accepted.
    initial = 1 if host_refusal else 30
    ceiling = min(300, initial * 2 ** min(attempt - 1, 9))
    return random.uniform(ceiling / 2, ceiling)


class ResearchWorker:
    def __init__(self, application, *, workers: int = 16, background_workers: int | None = None,
                 interval: float = 1.0, maintenance=None):
        self.application = application
        self.interval = interval
        self.maintenance = maintenance if maintenance is not None else Maintenance()
        self.maintenance.bind_storage(getattr(application, "data_dir", None))
        self.pool = ThreadPoolExecutor(max_workers=workers, thread_name_prefix="research")
        background_workers = workers if background_workers is None else background_workers
        self.background_pool = ThreadPoolExecutor(max_workers=background_workers, thread_name_prefix="research-background")
        self.control_pool = ThreadPoolExecutor(max_workers=workers, thread_name_prefix="research-control")
        self.capacity = {"interactive": workers, "background": background_workers, "control": workers}
        self.stopped = self.maintenance.requested
        self.changed = threading.Event()
        self.lock = threading.Lock()
        self.active: set[tuple[str, str]] = set()
        self.advancing_progress: set[str] = set()
        self.retired_active: set[tuple[str, str]] = set()
        self.requested: set[tuple[str, str]] = set()
        self.first_collection = {}
        self.refresh_discovery = False
        self.retry_at: dict[tuple[str, str], float] = {}
        self.failure_attempts: dict[tuple[str, str], int] = {}
        self.poll_at: dict[tuple[str, str], float] = {}
        self.work_at: dict[tuple[str, str], float] = {}
        self.fairness = {lane: WorkFairness() for lane in self.capacity}
        self.knowledge_demand: set[tuple[str, str]] = set()
        self.knowledge_file_scan = {}
        self.discovery = PendingResearch(application, background_capacity=background_workers,
                                         work_snapshot=self._knowledge_work, requested_work=self._unscoped_work)
        self.discovered: dict[str, set[tuple[str, str]]] = {}
        self.paged_sources: set[str] = set()
        self.discovery_pool = None
        from .legacy_run_bindings import attach
        self.research_bindings = attach(application)
        self.bindings_thread = (threading.Thread(
            target=lambda: self.research_bindings.recover(stop=self.stopped),
            name="research-directory-recovery") if self.research_bindings is not None else None)
        self.thread = threading.Thread(target=self._run, name="research-continuation")

    def start(self):
        if self.bindings_thread is not None:
            self.bindings_thread.start()
        self.thread.start()

    def wake(self, session_id: str | None, *, reviewed_step=False):
        if self.stopped.is_set():
            return
        with self.lock:
            if session_id is not None:
                for kind in ("control", "session"):
                    key = (kind, session_id)
                    self.requested.add(key)
                    self.retry_at.pop(key, None)
                if reviewed_step:
                    # A completed review can release a deferred Step. Enter the
                    # ordinary background queue even while an older page drains.
                    self.requested.add(("progress_admit", session_id))
                if "requests" in self._discovery_sources():
                    key = ("discover", "requests")
                    self.requested.add(key)
                    self.retry_at.pop(key, None)
            else:
                self.refresh_discovery = True
        self.changed.set()

    def close(self):
        self.maintenance.begin_quiesce()
        self.changed.set()
        if self.thread.ident is not None:
            self.thread.join()
        if self.bindings_thread is not None and self.bindings_thread.ident is not None:
            self.bindings_thread.join()
        if self.discovery_pool is not None:
            self.discovery_pool.shutdown(wait=True, cancel_futures=True)
        self.pool.shutdown(wait=True, cancel_futures=True)
        self.background_pool.shutdown(wait=True, cancel_futures=True)
        self.control_pool.shutdown(wait=True, cancel_futures=True)
        with self.lock:
            self.active.clear()
            self.retired_active.clear()

    def _run(self):
        sources = self._discovery_sources()
        # Leave half the SQLite connections for Session and background work.
        # Explicit wakeups retain an independent slot when all scans are busy.
        storage = getattr(self.application, "storage", None)
        scans = len(sources)
        if storage is not None:
            scans = min(scans, POSTGRES_POOL_SIZE if storage.kind == "postgres" else max(1, SQLITE_POOL_SIZE // 2))
        self.capacity.update(discovery=scans, requests=1)
        self.discovery_pool = ThreadPoolExecutor(max_workers=min(len(sources), scans + 1),
                                                 thread_name_prefix="research-discovery")
        with self.lock:
            now = time.monotonic()
            for index, name in enumerate(sources):
                self.poll_at.setdefault(("discover", name), now + self.interval * index / len(sources))
        while not self.stopped.is_set():
            self.changed.clear()
            wake_at = time.monotonic() + self.interval
            try:
                with self.lock:
                    pending = {("discover", name) for name in sources}
                    if self.refresh_discovery:
                        self.requested.update(pending)
                        for key in pending:
                            self.retry_at.pop(key, None)
                        self.refresh_discovery = False
                    for items in self.discovered.values():
                        pending.update(items)
                    pending.update(self.requested)
                    now = time.monotonic()
                    selected = self._select(pending, now, resolve="requests" in sources)
                    # An initial request can precede the scan that discovers the same work.
                    self.poll_at = {key: value for key, value in self.poll_at.items()
                                    if key in self.work_at or (value > now and key[0] in {"session", "main_tools"})}
                    self.active.update(selected)
                    self.requested.difference_update(selected)
                    for source, items in self.discovered.items():
                        if source == "knowledge" or source in self.paged_sources:
                            items.difference_update(selected)
                    deadlines = (max(self.retry_at.get(key, 0),
                                     0 if key in self.requested else self.poll_at.get(key, 0))
                                 for key in pending - self.active)
                    wake_at = min((deadline for deadline in deadlines if now < deadline < wake_at), default=wake_at)
                for key in selected:
                    if not self.stopped.is_set():
                        executor = (self.discovery_pool if key[0] == "discover" else
                                    self.control_pool if key[0] in CONTROL else
                                    self.pool if key[0] in INTERACTIVE else self.background_pool)
                        self._submit(executor, key)
            except Exception:
                LOG.exception("Could not schedule pending research work")
            self.changed.wait(max(0, wake_at - time.monotonic()))

    def _submit(self, executor, key):
        ownership = "pending"

        def advance():
            nonlocal ownership
            with self.lock:
                if ownership != "pending":
                    return
                ownership = "started"
            self._advance(key)

        try:
            executor.submit(advance)
        except Exception:
            with self.lock:
                if ownership != "pending":
                    return
                ownership = "withdrawn"
                self.active.discard(key)
                if key in self.retired_active:
                    self.retired_active.discard(key)
                    self.changed.set()
                    return
                self.requested.add(key)
                first_failure = key not in self.failure_attempts
                attempt = self.failure_attempts.get(key, 0) + 1
                self.failure_attempts[key] = attempt
                self.retry_at[key] = time.monotonic() + retry_delay(attempt)
            if first_failure:
                LOG.exception("Could not schedule research work for %s/%s", *key)
            self.changed.set()

    @staticmethod
    def _lane(key):
        if key[0] == "discover":
            return "requests" if key[1] == "requests" else "discovery"
        if key[0] in CONTROL:
            return "control"
        return "interactive" if key[0] in INTERACTIVE else "background"

    def _select(self, pending, now, *, resolve):
        # Each pool has independent slots. Charging a user's interactive work to
        # the background pool can starve that user's imports indefinitely.
        ready = defaultdict(list)
        occupied = defaultdict(Counter)
        scopes = defaultdict(dict)
        available = self.capacity.copy()
        for key in self.active:
            available[self._lane(key)] -= 1
        self.work_at = {key: self.work_at.get(key, now) for key in pending | self.active}
        needs_lookup = False
        for key in self.work_at:
            lane = self._lane(key)
            if key[0] != "discover":
                scope = self._work_scope(key)
                scopes[lane][key] = scope
                if key in self.active:
                    occupied[lane][scope] += 1
            if key in self.active or self.retry_at.get(key, 0) > now:
                continue
            if key not in self.requested and self.poll_at.get(key, 0) > now:
                continue
            if resolve and key[0] in RESEARCH_WORK and key not in self.discovery.work_scopes:
                # A new Run or context request may have arrived just after a scan.
                if key in self.requested:
                    needs_lookup = True
                continue
            ready[lane].append(key)

        # A new Run and its automatic Session poll compete for the same
        # pool. Collect the Run first, once, without delaying explicit wakes
        # or waiting for the Run to finish (it may need Session input).
        if self.first_collection:
            self.first_collection = {key: session for key, session in self.first_collection.items()
                                     if key in self.requested and key not in self.retry_at}
            waiting = {self.first_collection[key] for key in ready["interactive"]
                       if key in self.first_collection} - self.requested
            ready["interactive"] = [key for key in ready["interactive"] if key not in waiting]

        selected = []
        lookup = ("discover", "requests")
        if ready["requests"] or (needs_lookup and lookup not in self.active and self.retry_at.get(lookup, 0) <= now):
            selected.append(lookup)
        if ready["discovery"]:
            ready["discovery"].sort(key=lambda k: (self.work_at[k], k not in self.requested, k))
            selected.extend(ready["discovery"][:available["discovery"]])
        for lane, fairness in self.fairness.items():
            owners = scopes[lane]
            fairness.retain(owners.values())
            if not ready[lane] or available[lane] <= 0:
                continue
            queue = WorkQueue(ready[lane], owners, lane=self._lane, demanded=self.knowledge_demand,
                              requested=self.requested, work_at=self.work_at, active=self.active,
                              owners=self.discovery.work_scopes)
            heads = queue.heads(available)
            batch = fairness.prepare((owners[k] for k in heads), occupied[lane])
            while heads and available[lane] > 0:
                key = min(heads, key=lambda k: (batch.order[owners[k]],
                                                (k in self.knowledge_demand) == (owners[k] in fairness.last_demanded),
                                                self.work_at[k], k not in self.requested, k))
                selected.append(key)
                available[lane] -= 1
                batch.admitted(owners[key], drained=queue.remove(key), more=available[lane] > 0,
                               demanded=key in self.knowledge_demand)
                if available[lane]:
                    heads = queue.heads(available)
        for key in selected:
            self.work_at[key] = time.monotonic()
            if session := self.first_collection.get(key):
                # A second scheduling pass can follow immediately. Leave the first
                # observation one poll interval. Explicit input and delivery bypass it.
                self.poll_at[session] = max(self.poll_at.get(session, 0), now + self.interval)
        return selected

    def _work_scope(self, key):
        scope = self.discovery.work_scopes.get(key)
        if scope is None and key[0] in {"acquisition", "knowledge_search", "knowledge_overview", "knowledge_synthesis", "knowledge_user_task", "knowledge_semantic", "knowledge_maintenance"}:
            scope = json.loads(key[1])["scope"]
        if scope is not None:
            return ("material", scope.get("user_id"), scope.get("workspace_id"), scope.get("project_id"))
        return ("unscoped",)

    def _discovery_sources(self):
        return self.discovery.sources()

    def _knowledge_work(self):
        with self.lock:
            now = time.monotonic()
            retained = {key for key in self.discovered.get("knowledge", ())
                        if self.retry_at.get(key, 0) <= now and self.poll_at.get(key, 0) <= now}
            return set(self.active), retained

    def _unscoped_work(self):
        with self.lock:
            return [key for key in self.requested if key[0] in RESEARCH_WORK
                    and key not in self.discovery.work_scopes]

    def _support_pending(self):
        for name, source in self._discovery_sources().items():
            if name != "sessions":
                yield from source()

    @staticmethod
    def _purged_keys(plan, pending):
        records = plan["records"]
        sessions = set(plan["session_ids"])
        keys = {(kind, sid) for sid in sessions for kind in ("session", "control", "memory", "dialogue_capture",
            "spirit_memory_admit", "spirit_memory_files", "progress_admit", "history_capture", "history_admit", "history_files")}
        keys.update((kind, run) for batch in plan["batches"] for run in batch["run_ids"]
                    for kind in ("main_tools", "support_tools", "run_statistics"))
        for kind, field in (("context", "context_request_ids"), ("progress_job", "progress_job_ids"),
                            ("copilot", "copilot_message_ids"), ("spirit_memory", "spirit_memory_job_ids"),
                            ("trace_export", "trace_export_ids"), ("notification_delivery", "notification_delivery_ids"),
                            ("group_control", "group_control_ids")):
            keys.update((kind, ident) for ident in records.get(field, ()))
        keys.update(key for key in pending if key[0] == "explanation" and json.loads(key[1])["session_id"] in sessions)
        for domain, data in plan["support"]["domains"].items():
            if domain in {"ttcs", "knowledge"}:
                kind = "ttcs_files" if domain == "ttcs" else "knowledge_trace"
                keys.update((kind, ident) for ident in data.get("trace_export_ids", ()))
            for task in data["tasks"]:
                kind = task["kind"]
                if kind in {"ttcs", "memory_job", "knowledge_native", "knowledge_logical"}:
                    work = {"ttcs": "ttcs", "memory_job": "history_job",
                            "knowledge_native": "knowledge", "knowledge_logical": "knowledge"}[kind]
                    keys.add((work, task["id"]))
                elif kind in {"knowledge_overviews", "knowledge_syntheses"}:
                    work = "knowledge_overview" if kind == "knowledge_overviews" else "knowledge_synthesis"
                    keys.add((work, json.dumps({"operation_id": task["operation_id"], "scope": task["scope"]}, sort_keys=True)))
        return keys

    def _waiting_exports(self, retained):
        # Only one command per target can take its file lock. Keep its oldest
        # unserved candidate across scans without caching every page of a study.
        heads = {}
        for key in retained:
            scope = self.discovery.work_scopes.get(key) or {}
            target = scope.get("trace_session_id") or key
            entry = (self.work_at.get(key, float("inf")), key not in self.requested, key)
            if target not in heads or entry < heads[target]:
                heads[target] = entry
        return {entry[2] for entry in heads.values()}

    def _advance(self, key):
        with self.maintenance.operation() as admitted:
            if not admitted:
                with self.lock:
                    self.active.discard(key)
                    self.retired_active.discard(key)
                return
            self._advance_admitted(key)

    @nonblocking()
    def _advance_admitted(self, key):
        retired = set()
        try:
            with self.lock:
                if key in self.retired_active:
                    retired.add(key)
                    return
            kind, ident = key
            if kind == "discover":
                with self.lock:
                    retained = self.discovered.get(ident)
                    waiting = set()
                    if ident in self.paged_sources and retained:
                        if ident != "trace_files":
                            return
                        waiting = self._waiting_exports(retained)
                        if len(waiting) >= self.discovery.TRACE_PAGE_SIZE:
                            return
                observed_at = time.monotonic()
                discovered = self._discovery_sources()[ident]()
                pending = set(discovered)
                with self.lock:
                    if isinstance(discovered, KnowledgeWork):
                        current = self.discovered.get(ident, set())
                        pending = ((current & pending & discovered.retained)
                                   | (pending - discovered.retained - self.active))
                        pending = {item for item in pending if self.poll_at.get(item, 0) <= observed_at
                                   and self.retry_at.get(item, 0) <= time.monotonic()}
                        self.knowledge_demand = discovered.demanded & (pending | self.active)
                    elif isinstance(discovered, DiscoveryPage) or (isinstance(discovered, ScopedWork) and discovered.paged):
                        self.paged_sources.add(ident)
                        # Admission can drain the previous page during the SQL read.
                        if waiting:
                            pending.update(waiting & retained)
                        pending = {item for item in pending - self.active
                                   if self.poll_at.get(item, 0) <= observed_at
                                   and self.retry_at.get(item, 0) <= time.monotonic()}
                    else:
                        self.paged_sources.discard(ident)
                    # The requests scan resolves owners. The request itself stays
                    # queued until admitted and must not be replayed by a late scan.
                    self.discovered[ident] = set() if ident == "requests" else pending
                    if isinstance(discovered, ScopedWork):
                        self.discovery.work_scopes.update(discovered.scopes)
                    current = self.active | self.requested
                    for items in self.discovered.values():
                        current.update(items)
                    self.discovery.work_scopes = {item: scope for item, scope in self.discovery.work_scopes.items()
                                                  if item in current}
            elif kind == "session":
                if self._advance_session(ident):
                    retired.add(key)
            elif kind in {"main_tools", "support_tools"}:
                pending = True
                if kind == "support_tools":
                    try:
                        pending = bool(self.application.gateway.pending_tools(ident))
                    except HarnessError as error:
                        if error.status != 404:
                            raise
                if pending and self._advance_tools(ident):
                    retired.add(key)
            elif kind == "control":
                if self._advance_control(ident):
                    retired.add(key)
            elif kind == "purge":
                from .purge import ResearchPurge
                with self.application.service() as service:
                    result = ResearchPurge(self.application, service).advance(ident)
                    if result["status"] == "completed":
                        plan = json.loads(service.store.one("SELECT plan FROM research_purges WHERE command_id=:id",
                                                            {"id": ident})["plan"])
                        with self.lock:
                            pending = self.active | self.requested | self.retry_at.keys() | self.failure_attempts.keys() | self.poll_at.keys()
                            for items in self.discovered.values():
                                pending.update(items)
                            retired.update(self._purged_keys(plan, pending))
                            for sid in plan["session_ids"]:
                                self.discovery.spirit_memory_candidates.pop((service.db.target, sid), None)
            elif kind == "group_control":
                from .group_commands import GroupCommands
                with self.application.service() as service:
                    result = GroupCommands(service).advance_control(ident)
                for delivery in result["deliveries"]:
                    self.wake(delivery["session_id"])
            elif kind == "memory":
                from .capture import publish_committed
                with self.application.service() as service:
                    publish_committed(service, ident, self.application.memory())
            elif kind == "dialogue_capture":
                from .capture import publish_dialogue
                with self.application.service() as service:
                    publish_dialogue(service, ident, self.application.memory())
            elif kind in {"spirit_memory", "spirit_memory_admit"}:
                from .spirit.memory_access import owner
                with self.application.service() as service:
                    memory = owner(self.application, service)
                    if kind == "spirit_memory":
                        memory.advance(ident)
                    else:
                        shared = service.read_shared_context(ident)
                        memory.request(ident, shared_snapshot=shared)
            elif kind == "spirit_memory_files":
                from .spirit.memory_access import sync_files
                with self.application.service() as service:
                    sync_files(self.application, service, ident)
            elif kind == "explanation":
                from .step_explanations import admit, advance
                request = json.loads(ident)
                with self.application.service() as service:
                    job_id = request.get("job_id")
                    if job_id is None:
                        job = admit(service, request["session_id"], request["step_id"], request["language"])
                        job_id = job["id"] if job else None
                    if job_id is not None:
                        advance(service, job_id)
            elif kind == "copilot":
                from .observers import copilot
                with self.application.service() as service:
                    copilot.advance(service, ident)
            elif kind in {"progress_job", "progress_admit"}:
                self._advance_progress(kind, ident)
            elif kind == "run_statistics":
                from .purge import session_selected
                from .run_statistics import advance
                with self.application.service() as service:
                    owner = service.store.one("SELECT session_id FROM research_runs WHERE id=:id", {"id": ident})
                    if owner is None or session_selected(service, owner["session_id"]):
                        retired.add(key)
                    else:
                        advance(service, ident)
            elif kind == "trace_export":
                from .trace_files import advance
                with self.application.service() as service:
                    advance(service, ident, blocking=False)
            elif kind in {"notification_projection", "notification_delivery"}:
                from .notifications.worker import advance
                advance(self.application, kind, ident)
            elif kind == "context":
                from .context_recovery import ContextRecovery
                from .core.execution_control import interrupted
                with self.application.service() as service:
                    request = service.store.require("research_context_requests", ident)
                    if not interrupted(service, request["session_id"]):
                        ContextRecovery(self.application, service).advance(ident)
            elif kind == "history_files":
                from .long_memory_access import sync_files
                if self.application.has_domain("long_memory"):
                    with self.application.service() as service:
                        sync_files(self.application, service, ident)
            elif kind in {"history_capture", "history_admit", "history_job"}:
                from .long_memory_access import capture, admit, advance
                operation = {"history_capture": capture, "history_admit": admit, "history_job": advance}[kind]
                with self.application.service() as service:
                    if kind == "history_job":
                        operation(self.application, service, ident, on_run_observed=lambda snapshot:
                            ExternalTools(self.application.gateway, self.application.tool_handlers(service), state_path=service.db.target).advance(snapshot,
                                observations=tool_failures(self.application.data_dir, self.application.storage,
                                                           snapshot, "Memory/Navigator")))
                    else:
                        operation(self.application, service, ident)
            elif kind == "memory_index":
                from .capture import backfill_sources
                with self.application.service() as service:
                    backfill_sources(service, self.application.memory().dreaming)
            elif kind == "dreaming_auto":
                from .support_api import SupportAPI
                SupportAPI(self.application).dreaming().auto_tick(json.loads(ident))
            else:
                self._advance_support(kind, ident)
            with self.lock:
                self.retry_at.pop(key, None)
                self.failure_attempts.pop(key, None)
        except LoopWorkBusy:
            pass
        except Exception as error:
            with self.lock:
                if key in self.retired_active:
                    retired.add(key)
                    return
            from .continuation_errors import category
            failure = category(error)
            if failure == "contention":
                with self.lock:
                    self.retry_at[key] = time.monotonic() + self.interval
                return
            host_refusal = _host_refused(error)
            held = False
            if failure in {"contract", "internal"} and key[0] in {"session", "main_tools", "context"}:
                try:
                    held = self._interrupt_continuation(key, failure)
                except Exception:
                    LOG.exception("Could not retain the continuation interruption for %s/%s", *key)
            with self.lock:
                first_failure = key not in self.failure_attempts
                attempt = self.failure_attempts.get(key, 0) + 1
                self.failure_attempts[key] = attempt
                if held:
                    self.retry_at.pop(key, None)
                else:
                    delay = retry_delay(attempt, host_refusal=host_refusal)
                    self.retry_at[key] = time.monotonic() + delay
            if first_failure and not held and host_refusal:
                LOG.warning("Host did not accept %s/%s. Retrying in %.2fs", *key, delay)
            elif first_failure:
                LOG.exception("Research continuation %s (%s) for %s/%s",
                              "interrupted" if held else "deferred", failure, *key)
        finally:
            with self.lock:
                self.retired_active.update(retired & self.active)
                if key in self.retired_active:
                    retired.add(key)
                    self.retired_active.discard(key)
                self.active.discard(key)
                self.poll_at[key] = time.monotonic() + self.interval
                self.requested.difference_update(retired)
                self.knowledge_demand.difference_update(retired)
                for pending in self.discovered.values():
                    pending.difference_update(retired)
                for item in retired:
                    self.poll_at.pop(item, None)
                    self.retry_at.pop(item, None)
                    self.failure_attempts.pop(item, None)
                    self.discovery.work_scopes.pop(item, None)
            self.changed.set()

    def _interrupt_continuation(self, key, failure):
        from .core.execution_control import interrupt_continuation
        kind, ident = key
        with self.application.service() as service:
            if kind == "session":
                session_id = ident
            else:
                table = "research_runs" if kind == "main_tools" else "research_context_requests"
                row = service.store.one(f"SELECT session_id FROM {table} WHERE id=:id", {"id": ident})
                if row is None:
                    return False
                session_id = row["session_id"]
                run_id = ident if kind == "main_tools" else service.store.require(table, ident)["run_id"]
                run = service.store.require("research_runs", run_id)
                if run["kind"] == "dialogue" or (run["kind"] == "branch" and run["step_id"] is None):
                    return False
            message = (
                "Research continuation stopped because data has an incompatible format."
                if failure == "contract" else
                "Research continuation stopped because of an internal error."
            )
            interrupt_continuation(service, session_id, code=f"continuation_{failure}_error",
                                   message=message, work={"kind": kind, "id": ident})
        self.wake(session_id)
        return True

    def _advance_progress(self, kind, ident):
        from . import progress
        with self.application.service() as service:
            job_id = progress.admit(service, ident, new_only=True) if kind == "progress_admit" else ident
            if job_id is None:
                return
            # The job becomes discoverable before its first Host call returns.
            # Admission and polling have different queue keys but one Run.
            with self.lock:
                if job_id in self.advancing_progress:
                    return
                self.advancing_progress.add(job_id)
            try:
                progress.advance(service, job_id)
            finally:
                with self.lock:
                    self.advancing_progress.remove(job_id)

    def _advance_control(self, session_id):
        from .core.dispatch import dispatch_domain_controls
        from .purge import session_selected
        with self.application.service() as service:
            if session_selected(service, session_id):
                return True
            try:
                dispatch_domain_controls(service, session_id)
            except Exception:
                if not session_selected(service, session_id):
                    raise
                return True

    def _advance_session(self, session_id):
        with self.application.service() as service:
            from .purge import session_selected
            if session_selected(service, session_id):
                return True
            try:
                from .core.execution_control import dispatch_controls, interrupted
                dispatch_controls(service, session_id)
                if interrupted(service, session_id):
                    return
                with self.lock:
                    self.requested.add(("spirit_memory_files", session_id))
                    if self.application.universe_executable:
                        self.requested.add(("history_files", session_id))
                service.advance(session_id, include_snapshot=False, observe_runs=False)
                from .core.dispatch import pending_runs
                runs = pending_runs(service, session_id)
                with self.lock:
                    for run in runs:
                        key = ("main_tools", run["id"])
                        # Discovery owns subsequent polls, including slow model
                        # turns. Re-requesting an active key bypasses poll_at.
                        if key in self.active or key in self.poll_at or key in self.requested:
                            continue
                        session = ("session", session_id)
                        self.first_collection[key] = session
                        if session in self.work_at:
                            self.work_at.setdefault(key, self.work_at[session])
                        self.requested.add(key)
            except Exception:
                if not session_selected(service, session_id):
                    raise
                return True

    def _advance_tools(self, run_id):
        from .core.dispatch import collect_run, refresh
        from .core.execution_control import interrupted
        from .purge import session_selected
        with self.application.service() as service:
            row = service.store.one("SELECT session_id,actor,kind,consumed,revision FROM research_runs WHERE id=:run", {"run": run_id})
            if row is None:
                return True
            if row["consumed"] and row["kind"] in {"core", "spirit", "dialogue"}:
                return True
            session_id = row["session_id"]
            try:
                if session_selected(service, session_id):
                    return True
                if interrupted(service, session_id):
                    return
                if row["kind"] != "auxiliary":
                    collect_run(service, run_id)
                    observed = service.store.one("SELECT consumed,revision,step_id FROM research_runs WHERE id=:id",
                                                 {"id": run_id})
                    if observed is None:
                        raise KeyError(run_id)
                    if observed["consumed"] or observed["revision"] != row["revision"]:
                        review = row["kind"] == "spirit" and observed["step_id"] is not None
                        self.wake(session_id, reviewed_step=review and bool(observed["consumed"]))
                    if observed["consumed"]:
                        return True
                session = service.store.one("SELECT paused,cancelled FROM research_sessions WHERE id=:id", {"id": session_id})
                if session is None:
                    return True
                if row["consumed"] or session["paused"] or session["cancelled"]:
                    return
                if row["kind"] != "auxiliary" and self.application.universe_executable:
                    from .context_recovery import ContextRecovery
                    requests = ContextRecovery(self.application, service).automatic(session_id, run_id=run_id)
                    with self.lock:
                        self.requested.update(("context", request["job_id"]) for request in requests)
                admitted = self.application.gateway.pending_tools(run_id)
                if not admitted:
                    return
                refresh(service, run_id)
                observed = service.store.one("SELECT status,snapshot FROM research_runs WHERE id=:run", {"run": run_id})
                if not observed["snapshot"]:
                    return
                current = json.loads(observed["snapshot"])

                def control(run, call):
                    domain = run["spec"]["domain"]
                    sid = domain.get("session_id", session_id)
                    caller = dict(actor=row["actor"], run_id=run["spec"]["run_id"], tool_call_id=call["tool_call_id"])
                    if call["name"] == "active":
                        handled = service.handle_active(sid, call["arguments"], **caller)
                    else:
                        handled = service.handle_session(sid, call["arguments"], snapshot=run,
                                                         link_wait_input=True, **caller)
                    return handled.get("result")

                handlers = {"active": control, "session": control, **self.application.tool_handlers(service)}
                ExternalTools(self.application.gateway, handlers, state_path=service.db.target).advance(current, admitted_calls=admitted,
                    observations=tool_failures(self.application.data_dir, self.application.storage, current, row["actor"]))
            except Exception:
                if not session_selected(service, session_id):
                    raise
                return True

    def _advance_support(self, kind, ident):
        from .support_api import SupportAPI
        if kind == "knowledge":
            from .core.execution_control import interrupted
            with self.application.service() as research:
                work = research.store.one("SELECT session_id FROM research_support_work WHERE kind='knowledge' AND task_id=:id",
                                          {"id": ident})
                if work is not None and interrupted(research, work["session_id"]):
                    return
        api = SupportAPI(self.application)
        if kind == "dreaming_files":
            api.dreaming().export_files(ident)
            return
        if kind == "knowledge_maintenance":
            from contextlib import closing
            from .knowledge.maintenance import KnowledgeMaintenance
            request = json.loads(ident)
            with closing(api.knowledge(request["scope"])) as service:
                KnowledgeMaintenance(service).advance(request["scope"])
            return
        if kind == "knowledge_files":
            from contextlib import closing
            from .knowledge.document_files import KnowledgeDocumentFiles
            with closing(api.knowledge()) as service:
                self.knowledge_file_scan = KnowledgeDocumentFiles(service).advance(**self.knowledge_file_scan)
            return
        if kind == "knowledge_semantic":
            from contextlib import closing
            from .knowledge.semantic import KnowledgeSemantic
            request = json.loads(ident)
            with closing(api.knowledge(request["scope"])) as service:
                KnowledgeSemantic(service).advance(request["scope"])
            return
        if kind == "knowledge_trace":
            from contextlib import closing
            from .auxiliary_recovery import continuation_for
            with closing(api.knowledge()) as service:
                service.trace().advance(ident, continuation=lambda:
                    continuation_for(self.application) if self.application.has_domain("continuation") else None)
            return
        if kind == "ttcs_files":
            api.ttcs().export_file(ident)
            return
        if kind == "knowledge_user_task":
            from contextlib import closing
            request = json.loads(ident)
            with closing(api.knowledge(request["scope"])) as service:
                service.user_tasks().resume(request["operation_id"], scope=request["scope"])
            return
        if kind in {"knowledge_overview", "knowledge_synthesis"}:
            request = json.loads(ident)
            service = api.knowledge(request["scope"])
            try:
                resume = service.resume_overview if kind == "knowledge_overview" else service.resume_synthesis
                receipt = resume(request["operation_id"], scope=request["scope"])
                with self.application.service() as research:
                    for run_id in receipt["run_ids"]:
                        if research.store.one("SELECT id FROM research_runs WHERE id=:id", {"id": run_id}):
                            continue
                        child = self.application.gateway.get(run_id)
                        if child["spec"]["domain"].get("session_id"):
                            research.observe_related_run(child, actor="Knowledge")
            finally:
                service.close()
            return
        if kind in {"acquisition", "knowledge_search"}:
            request = json.loads(ident)
            service = api.knowledge(request["scope"])
            try:
                if kind == "acquisition":
                    service.advance_acquisition_item(request["operation_id"], request["ordinal"], scope=request["scope"])
                else:
                    service.resume_search(request["operation_id"], scope=request["scope"])
            finally:
                service.close()
                if kind == "acquisition":
                    self.discovery.acquisitions.release(ident)
            self.changed.set()
            return
        if kind == "knowledge":
            service = api.knowledge()
            try:
                owner = service.tasks().owner(ident)
                if owner is not None:
                    receipt = service.tasks().advance(ident, **owner)
                    if receipt["status"] in {"completed", "failed", "cancelled"}:
                        receipt = service.tasks().current_receipt(ident, **owner)
                else:
                    service.resume_submission(ident)
                    receipt = service.collect(ident)
                if receipt["status"] in {"completed", "failed", "cancelled"}:
                    from .support_results import publish_knowledge
                    with self.application.service() as research:
                        publish_knowledge(research, receipt)
            finally:
                service.close()
            return
        service = api.ttcs() if kind == "ttcs" else api.dreaming()
        if kind != "ttcs":
            work = service.sync(ident)
        with self.application.service() as research:
            if kind == "ttcs":
                from .support_controls import sync_ttcs
                work = sync_ttcs(research, service, ident)
                if work is None:
                    return
            runs = work["runs"] if kind == "ttcs" else [work["run"]]
            delivery = None
            for run in runs:
                if run is None or not run.get("run_id") or run["status"] == "pending":
                    continue
                admitted = None
                if kind == "ttcs":
                    if run["status"] in {"completed", "failed", "cancelled"}:
                        continue
                    # sync_ttcs already reports new snapshots to Research. Reopen
                    # a transcript only when a tool needs the live call context.
                    admitted = self.application.gateway.pending_tools(run["run_id"])
                    if not admitted:
                        continue
                if delivery is None:
                    delivery = ExternalTools(self.application.gateway, self.application.tool_handlers(research),
                                             state_path=research.db.target)
                current = self.application.gateway.get(run["run_id"])
                actor = "TTCS/" + run["role"] if kind == "ttcs" else "Dreaming"
                if current["spec"]["domain"].get("session_id"):
                    research.observe_related_run(current, actor=actor)
                delivery.advance(current, admitted_calls=admitted, observations=tool_failures(
                    self.application.data_dir, self.application.storage, current, actor))
            if kind == "ttcs" and work["terminal"] and all(item.get("events_complete") for item in work["runs"]):
                from .support_results import publish_ttcs
                publish_ttcs(research, service.collect(ident, "research-support"))
        if kind == "dreaming" and work["status"] in {"ready", "publishing"}:
            service.publish(ident)
