import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import Mock, patch

from aros_research.database import transaction
from aros_research.long_memory import LongMemoryService


class SessionMemoryLimits(TestCase):
    def test_unpublished_spirit_does_not_poll_the_workspace(self):
        from aros_research.api import ResearchApplication
        from aros_research.spirit.memory_access import sync_files

        root = self.enterContext(TemporaryDirectory())
        gateway = Mock(spec=["read_text"])
        app = ResearchApplication(root, gateway)
        with app.service() as service:
            sid = service.create_session("Compare samples", scope={"user_id": "u", "workspace_id": "lab"},
                                         model={"model": "fixture"}, workspace_root=root,
                                         sync_instruction_files=False)["id"]
            gateway.read_text.reset_mock()
            self.assertEqual(sync_files(app, service, sid)[0]["status"], "unpublished")
            gateway.read_text.assert_not_called()

    def test_unpublished_navigator_preserves_existing_notes_until_the_first_publication(self):
        from aros_research.long_memory.files import sync

        root = self.enterContext(TemporaryDirectory())
        gateway = Mock()
        scope = {"user_id": "u", "workspace_id": "lab"}
        gateway.budget_group.return_value = {"scope": scope}
        memory = LongMemoryService(Path(root) / "history.sqlite", gateway, Mock())
        memory.configure("lab", scope=scope, goal="Calibrate", model={"model": "fixture"},
                         workspace_root=root, budget_group_id="lab", memory_directory="notes")
        paths = ["notes/Navigator/" + name + ".md" for name in ("history", "evidence", "trajectory")]
        gateway.read_text.return_value = "User notes before publication"
        self.assertEqual(sync(memory, "lab"), [{"path": p, "status": "unpublished"} for p in paths])
        gateway.read_text.assert_not_called()
        bundle = {"ref": {"object_id": "history", "version_id": "first"},
                  "dense": {"history": "First entry", "evidence": "Data", "trajectory": "Plan"}}
        with patch.object(memory, "context", return_value=bundle):
            self.assertEqual(sync(memory, "lab"), [{"path": p, "ref": bundle["ref"], "status": "conflict"}
                                                   for p in paths])
        self.assertEqual([call.args[0] for call in gateway.read_text.call_args_list], paths)
        gateway.write_text.assert_not_called()

    def test_new_session_uses_navigator_defaults_and_reopen_keeps_the_saved_limits(self):
        from aros_research.api import ResearchApplication
        root = self.enterContext(TemporaryDirectory())
        scope = {"user_id": "u", "workspace_id": "team"}
        gateway = Mock(spec=["budget_group", "update_budget_group"])
        gateway.budget_group.return_value = {"scope": scope}
        gateway.update_budget_group.return_value = {"revision": 1}
        app = ResearchApplication(root, gateway, universe_executable="unused")
        with app.service() as service:
            sid = service.create_session("Calibrate", scope=scope, model={"model": "fixture"},
                                         workspace_root=root, sync_instruction_files=False)["id"]
        url = f"/v1/research/sessions/{sid}/memory"
        initial = app.dispatch("POST", url, {})
        self.assertEqual(initial["config"]["output_limits"]["sparse"], 8000)
        for limit in (10000, 6800):
            edited = app.dispatch("POST", url, {"output_limits": {"sparse": limit}})
            reopened = ResearchApplication(root, gateway, universe_executable="unused")
            current = reopened.dispatch("POST", url, {})
            self.assertEqual(current["config"]["output_limits"]["sparse"], limit)
            self.assertEqual(current["revision"], edited["revision"])


class MemoryCadence(TestCase):
    def setUp(self):
        root = self.enterContext(TemporaryDirectory())
        scope = {"user_id": "u", "workspace_id": "lab"}
        gateway = Mock()
        gateway.budget_group.return_value = {"scope": scope}
        self.memory = LongMemoryService(Path(root) / "history.sqlite", gateway, Mock())
        self.memory.configure("lab", scope=scope, goal="Calibrate the sensor", model={"model": "fixture"},
                              workspace_root=root, budget_group_id="lab", dense_interval=4, sparse_interval=2)

    def observations(self, *numbers, voltage=8):
        self.memory.record_steps("lab", [
            {"id": str(n), "ordinal": n, "role": "Agent3", "phase": "Explore", "artifacts": [],
             "meta_trace": {"Deep-Reasoning": f"Recorded at {voltage} V.",
                            "Research-Relay": {"tx_task": "Measure", "rx_task": "Interpret"}}}
            for n in numbers])

    def test_pending_poll_does_not_copy_the_model_spec(self):
        from aros_research.long_memory.observations import PendingRuns

        owner = "long-memory:poll"
        spec = json.dumps({"messages": [{"role": "user", "content": "x" * 200000}]})
        snapshot = json.dumps({"status": "running", "last_event_seq": 1, "revision": 2})
        observations = json.dumps({"tools": {}, "usage": {}})
        control = json.dumps({"snapshot": {"status": "running", "last_event_seq": 1},
                              "observations": {"cancelled_before_create": False,
                                                "rejected_before_create": False}})
        with transaction(self.memory.path, write=True) as db:
            db.execute("""INSERT INTO auxiliary_runs
                (owner,branch_id,run_id,spec,snapshot,cursor,observations,control_data)
                VALUES(:owner,'dense:0','run-0',:spec,:snapshot,0,:observations,:control)""",
                       {"owner": owner, "spec": spec, "snapshot": snapshot,
                        "observations": observations, "control": control})

        pending = PendingRuns(self.memory.runs)
        self.assertEqual(pending.rows(owner, branches_only=True), [{"branch_id": "dense:0"}])
        row, = pending.rows(owner)
        self.assertEqual(row["run_id"], "run-0")
        self.assertEqual(json.loads(row["snapshot"])["revision"], 2)
        self.assertNotIn("spec", row)

    def test_replayed_published_revision_does_not_load_its_private_payloads(self):
        from aros_research.long_memory.revisions import _command_revision

        request = {"expected_ref": {"object_id": "o", "version_id": "v"},
                   "modules": {"history": "new"}, "source": {"kind": "file"}}
        with transaction(self.memory.path, write=True) as db:
            db.execute("""INSERT INTO long_memory_revisions
                (session_id,revision,command_id,request,base_job,modules,bundle,publication,status,created_at,ref)
                VALUES('lab',1,'replay',:request,'job',:modules,:bundle,:publication,'published','now',:ref)""",
                       {"request": json.dumps(request), "modules": json.dumps({"history": "x" * 200000}),
                        "bundle": json.dumps({"coverage": ["source"]}),
                        "publication": json.dumps({"text": "x" * 200000}),
                        "ref": json.dumps({"object_id": "o", "version_id": "v"})})
        with transaction(self.memory.path) as db:
            row = _command_revision(db, "lab", "replay")
            self.assertEqual(row["status"], "published")
            self.assertNotIn("modules", row)
            self.assertNotIn("publication", row)

    def test_memory_control_reads_only_state_and_branch_names(self):
        from aros_research.long_memory.service import _control_records

        owner = "long-memory:control"
        with transaction(self.memory.path, write=True) as db:
            db.execute("""INSERT INTO long_memory_jobs
                (job_id,session_id,kind,source_revision,request,status,outputs,errors,publication_request)
                VALUES('control','lab','dense',0,:request,'running',:outputs,:errors,:publication)""",
                       {"request": json.dumps({"messages": [{"content": "x" * 200000}]}),
                        "outputs": json.dumps({}), "errors": json.dumps({"message": "old"}),
                        "publication": json.dumps({"text": "x" * 200000})})
            db.execute("""INSERT INTO auxiliary_runs
                (owner,branch_id,run_id,spec,snapshot,cursor,observations,control_data)
                VALUES(:owner,'dense:0','control-run',:spec,:snapshot,0,'{}','{}')""",
                       {"owner": owner, "spec": json.dumps({"messages": [{"content": "x" * 200000}]}),
                        "snapshot": json.dumps({"status": "running"})})
            job, rows = _control_records(db, "control", owner)
            self.assertEqual((job["status"], job["kind"]), ("running", "dense"))
            self.assertEqual([row["branch_id"] for row in rows], ["dense:0"])
            self.assertNotIn("request", job)
            self.assertNotIn("spec", rows[0])

    def test_control_and_input_share_compact_status_including_uncreated_runs(self):
        from aros_research.ttcs._runs import RunBindings, control_run_rows

        owner = "long-memory:input"
        with transaction(self.memory.path, write=True) as db:
            for branch in ("reserved", "working", "done", "cancelled", "rejected"):
                spec = {"run_id": "run-" + branch, "messages": [{"content": "x" * 200000}]}
                RunBindings.attach(db, owner, branch, spec)
                if branch in {"working", "done"}:
                    RunBindings._snapshot(db, spec["run_id"], {"spec": spec, "revision": 1,
                        "status": "running" if branch == "working" else "completed", "last_event_seq": 1})
                if branch in {"cancelled", "rejected"}:
                    RunBindings._observations(db, spec["run_id"], {"tools": {}, "usage": {},
                        branch + "_before_create": {"reason": branch}})
            rows = control_run_rows(db, owner)
            self.assertEqual([row["status"] for row in rows], [None, "running", "completed", "cancelled", "failed"])
            self.assertEqual(set(dict(rows[0])), {"run_id", "branch_id", "status"})

    def test_memory_view_does_not_copy_run_specs(self):
        from aros_research.long_memory.service import _view_run_rows

        owner = "long-memory:view"
        with transaction(self.memory.path, write=True) as db:
            db.execute("""INSERT INTO auxiliary_runs
                (owner,branch_id,run_id,spec,snapshot,cursor,observations,control_data)
                VALUES(:owner,'dense:0','view-run',:spec,:snapshot,0,:observations,'{}')""",
                       {"owner": owner, "spec": json.dumps({"messages": [{"content": "x" * 200000}]}),
                        "snapshot": json.dumps({"status": "completed", "revision": 5}),
                        "observations": json.dumps({"tools": {}, "usage": {}})})
            row, = _view_run_rows(db, owner)
            self.assertEqual(row["run_id"], "view-run")
            self.assertEqual(json.loads(row["snapshot"])["revision"], 5)
            self.assertNotIn("spec", row)

    def test_memory_recovery_status_does_not_copy_job_payloads(self):
        with transaction(self.memory.path, write=True) as db:
            db.execute("""INSERT INTO long_memory_jobs
                (job_id,session_id,kind,source_revision,request,status,outputs,errors,publication_request)
                VALUES('status-only','lab','dense',0,:request,'running',:outputs,:errors,:publication)""",
                       {"request": json.dumps({"messages": [{"content": "x" * 200000}]}),
                        "outputs": json.dumps({"history": "x" * 200000}),
                        "errors": json.dumps({"message": "x" * 200000}),
                        "publication": json.dumps({"text": "x" * 200000})})
        row = self.memory._job("status-only", fields="status")
        self.assertEqual(row["status"], "running")
        self.assertNotIn("request", row)
        self.assertNotIn("outputs", row)

    def test_memory_recover_checks_status_before_loading_the_job(self):
        with transaction(self.memory.path, write=True) as db:
            db.execute("""INSERT INTO long_memory_jobs
                (job_id,session_id,kind,source_revision,request,status,outputs,errors,publication_request)
                VALUES('recover-status','lab','dense',0,'{}','running','{}','{}','{}')""")
        original = self.memory._job

        def checked(job_id, *, fields="*", db=None):
            self.assertEqual(fields, "status")
            return original(job_id, fields=fields, db=db)

        with (patch.object(self.memory, "_job", side_effect=checked),
              patch.object(self.memory, "pending_ids", return_value=["recover-status"]),
              patch.object(self.memory, "sync", return_value="synced")):
            self.assertEqual(self.memory.recover(), ["synced"])

    def test_memory_history_view_omits_publication_payload(self):
        from aros_research.long_memory.service import VIEW_JOB_FIELDS
        job = {"job_id": "view-job", "session_id": "lab", "kind": "dense", "status": "paused",
               "source_revision": 0, "request": {"plan": {}}, "outputs": {}, "errors": {},
               "publication_ref": None}
        with (patch.object(self.memory, "_job", return_value=job) as read,
              patch.object(self.memory.pending_runs, "rows", return_value=[])):
            self.memory._poll_view("view-job")
        read.assert_called_once_with("view-job", fields=VIEW_JOB_FIELDS)

    def test_memory_sync_reads_run_observations_without_copying_the_spec(self):
        from aros_research.long_memory.batching import _sync_run_row

        owner = "long-memory:sync"
        with transaction(self.memory.path, write=True) as db:
            db.execute("""INSERT INTO auxiliary_runs
                (owner,branch_id,run_id,spec,snapshot,cursor,observations,control_data)
                VALUES(:owner,'dense:0','sync-run',:spec,:snapshot,2,:observations,'{}')""",
                       {"owner": owner, "spec": json.dumps({"messages": [{"content": "x" * 200000}]}),
                        "snapshot": json.dumps({"status": "completed", "last_event_seq": 2}),
                        "observations": json.dumps({"tools": {}, "usage": {}})})
            row = _sync_run_row(db, "lab", "job", owner, "dense:0")
            self.assertEqual(row["run_id"], "sync-run")
            self.assertEqual(row["latest_source"], None)
            self.assertNotIn("spec", row)

    def test_memory_tick_parent_check_does_not_copy_job_outputs(self):
        parent = {"run_id": "parent-run", "domain": {"kind": "research_step", "id": "step", "session_id": "lab"}}
        with (patch.object(self.memory, "plan", return_value={"status": "active", "job_id": "active-job"}),
              patch.object(self.memory, "_job", return_value={"request": {"plan": {"parent": parent}}}) as read,
              patch.object(self.memory, "get", return_value={}),
              patch("aros_research.long_memory.children.freeze_parent", return_value=parent)):
            self.assertEqual(self.memory.tick("lab", parent=parent), {})
        read.assert_called_once_with("active-job", fields="request")

    def without_reserved_inputs_or_publications(self):
        from aros_research.database import Connection
        execute = Connection.execute

        def checked(db, statement, parameters=None):
            result = execute(db, statement, parameters)
            if result.cursor.returns_rows:
                fields = set(result.cursor.keys())
                self.assertFalse(fields & {"spec", "publication_request"}, fields)
            return result

        return patch.object(Connection, "execute", checked)

    def test_job_routes_check_session_before_reading_children_or_delivering_input(self):
        from aros_research import long_memory_access as access

        self.observations(1, 2)
        self.memory.publisher.read.return_value = None
        with patch.object(self.memory.runs, "flush"):
            job = self.memory.tick("lab")
        app, research = Mock(), Mock()
        self.memory.child_work_view = children = Mock(return_value={"pending": [], "results": []})
        job_id = job["job_id"]
        with patch.object(access, "owner", return_value=self.memory):
            with self.assertRaises(KeyError):
                access.job_action(app, research, "other", job_id)
            with self.assertRaises(KeyError):
                access.job_action(app, research, "other", job_id, "pause", command_id="pause")
            with self.assertRaises(KeyError):
                access.task_input(app, research, "other", job_id, text="outside", command_id="wrong")
            children.assert_not_called()
            app.wake.assert_not_called()
            with self.without_reserved_inputs_or_publications(), patch.object(self.memory.runs, "flush"):
                view = access.task_input(app, research, "lab", job_id, text="Keep outliers", command_id="correct")
            children.assert_called_once()
            self.assertEqual(view["branches"], job["branches"])
            with transaction(self.memory.path) as db:
                rows = db.execute("SELECT message,receipt FROM long_memory_inputs").fetchall()
                self.assertEqual([row["message"] for row in rows], ["Keep outliers"])
                self.assertEqual(json.loads(rows[0]["receipt"])["run_ids"], [b["run_id"] for b in job["branches"]])

    def test_active_poll_keeps_receipts_and_reloads_only_changed_or_waiting_runs(self):
        self.observations(1, 2, 3, 4)
        self.memory.publisher.read.return_value = None
        gateway, runs = self.memory.runs.gateway, {}

        def create(spec, command):
            snapshot = {"spec": spec, "status": "running", "revision": 1, "last_event_seq": 1,
                        "messages": spec["messages"]}
            runs[spec["run_id"]] = snapshot
            return snapshot

        gateway.create.side_effect = create
        gateway.get.side_effect = runs.__getitem__
        gateway.state.side_effect = lambda run: {"run_id": run, **runs[run]}
        gateway.pending_tools.return_value = []
        gateway.iter_receipt_events.side_effect = lambda run, after: [] if after else [
            {"run_id": run, "seq": 1, "kind": "tool_completed",
             "data": {"result": {"tool_call_id": "detector", "is_error": False,
                                 "content": [{"type": "text", "text": "8 V"}]}}}]
        job = self.memory.tick("lab")["job_id"]
        with self.without_reserved_inputs_or_publications():
            first = self.memory.sync(job)
            self.assertEqual(len(first["branches"]), 3)
            gateway.get.reset_mock()
            self.assertEqual(self.memory.sync(job), first)
            gateway.get.assert_not_called()
            changed, pending, _ = runs
            runs[changed]["revision"] += 1
            gateway.pending_tools.side_effect = lambda run: ["work"] if run == pending else []
            current = self.memory.sync(job)
            self.assertCountEqual([call.args[0] for call in gateway.get.call_args_list], [changed, pending])
            saved = self.memory.get(job)
            self.assertTrue(saved["branches_complete"])
            self.assertEqual([b["revision"] for b in saved["branches"]], [2, 1, 1])
            for view in (current, saved):
                for branch in view["branches"]:
                    self.assertEqual(branch["tool_results"][0]["content"][0]["text"], "8 V")
                    self.assertEqual(branch["event_cursor"], 1)
            with patch.object(self.memory.runs, "flush"):
                self.assertEqual(self.memory.control(job, "pause", "rest")["status"], "paused")

    def test_poll_includes_just_finished_branches_once_in_owner_order(self):
        from aros_research.ttcs._runs import RunBindings

        with transaction(self.memory.path, write=True) as db:
            for owner in ("first", "second"):
                for branch in ("done", "running", "old", "last"):
                    spec = {"run_id": owner + "-" + branch}
                    RunBindings.attach(db, owner, branch, spec)
                    RunBindings._snapshot(db, spec["run_id"], {"spec": spec, "revision": 1, "last_event_seq": 0,
                        "status": "running" if branch == "running" else "completed"})
        self.assertEqual(self.memory.pending_runs.rows("first", branches_only=True), [{"branch_id": "running"}])
        rows = self.memory.pending_runs.rows("first", observed=["last", "running", "done", "done"])
        self.assertEqual([row["run_id"] for row in rows], ["first-done", "first-running", "first-last"])

    def test_http_poll_accepts_a_full_reply_without_fetching_it_twice(self):
        from urllib.parse import parse_qs, urlsplit
        from aros_research.client import HttpHarnessClient
        from aros_research.ttcs._runs import RunBindings

        host = HttpHarnessClient()
        bindings = RunBindings(self.memory.path, host)
        spec = {"run_id": "optics"}
        snapshot = {"spec": spec, "status": "running", "revision": 4, "last_event_seq": 8, "stream_after_seq": 0}
        with transaction(self.memory.path, write=True) as db:
            RunBindings.attach(db, "owner", "one", spec)
            RunBindings._snapshot(db, "optics", snapshot)
        state = {"run_id": "optics", "status": "running", "revision": 4, "last_event_seq": 8, "stream_after_seq": 0}
        with (patch.object(host, "_json", side_effect=[snapshot, {"unchanged": state}, snapshot,
                                                       {**snapshot, "status": "paused", "revision": 5}]) as request,
              patch.object(host, "iter_receipt_events", side_effect=lambda run, after:
                           [] if after else [{"seq": 8, "run_id": run, "kind": "status_changed"}]) as events):
            self.assertEqual(bindings.refresh("owner", skip_unchanged_active=True), {})
            self.assertEqual(bindings.refresh("owner", skip_unchanged_active=True), {"optics": state})
            events.assert_called_once_with("optics", 0)
            # An older Host ignores the query and returns a complete snapshot.
            self.assertEqual(bindings.refresh("owner", skip_unchanged_active=True), {})
            self.assertEqual(bindings.refresh("owner", skip_unchanged_active=True), {})
            self.assertEqual(request.call_count, 4)
            self.assertEqual(request.call_args_list[0].args[0], "/v1/runs/optics")
            for call in request.call_args_list[1:]:
                self.assertEqual(parse_qs(urlsplit(call.args[0]).query), {
                    "observed_revision": ["4"], "observed_event": ["8"],
                    "observed_stream": ["0"], "observed_status": ["running"]})
            self.assertEqual(events.call_count, 3)
        self.assertEqual(json.loads(bindings.rows("owner")[0]["snapshot"])["status"], "paused")

    def publish_dense(self, plan):
        self.assertEqual(plan["kind"], "dense")
        with transaction(self.memory.path, write=True, owner=("long-memory-session", "lab")) as db:
            db.execute("""INSERT INTO long_memory_jobs
                (job_id,session_id,kind,source_revision,request,status,publication_request)
                VALUES(:id,'lab','dense',:cut,:request,'publishing',:publication)""",
                {"id": plan["job_id"], "cut": plan["source_revision"], "request": json.dumps({"plan": plan}),
                 "publication": json.dumps({"object_id": "anchor"})})
        self.memory.publisher.publish_text.return_value = {"object_id": "anchor", "version_id": plan["job_id"]}
        with patch.object(self.memory, "get"):
            self.memory.publish(plan["job_id"])

    def test_changed_sources_defer_only_unaccepted_background_work(self):
        from aros_research import long_memory_access
        from aros_research.ttcs import Conflict

        self.observations(1, 2)
        research = Mock()
        research.store.require.return_value = {"paused": False, "cancelled": False}
        self.memory.publisher.read.side_effect = lambda _: self.observations(3)
        with self.assertRaises(Conflict):
            self.memory.tick("lab", force=True)

        self.memory.publisher.read.side_effect = lambda _: self.observations(4)
        with (patch.object(long_memory_access, "configure"),
              patch.object(long_memory_access, "owner", return_value=self.memory)):
            self.assertIsNone(long_memory_access.admit(None, research, "lab"))
            self.assertEqual(self.memory.pending_ids(), [])
            self.assertEqual(self.memory.due_sessions(), ["lab"])

            self.memory.publisher.read.side_effect = None
            self.memory.publisher.read.return_value = None
            with patch.object(self.memory.runs, "flush", side_effect=Conflict("delivery failed")):
                with self.assertRaisesRegex(Conflict, "delivery failed"):
                    long_memory_access.admit(None, research, "lab")
        job = self.memory.tick("lab")
        self.assertEqual(job["kind"], "dense")
        self.assertEqual([r["source"]["step_id"] for r in job["plan"]["raw_refs"]], list("1234"))
        self.assertEqual(self.memory.pending_ids(), [job["job_id"]])

    def test_queued_observations_use_the_new_anchor(self):
        self.observations(1, 2)
        self.assertEqual(self.memory.plan("lab")["kind"], "sparse")
        self.observations(3, 4)
        plan = self.memory.plan("lab")
        self.observations(5, 6, 7, 8, 9)
        self.publish_dense(plan)
        self.assertEqual(self.memory.due_sessions(), ["lab"])
        reading = self.memory.plan("lab")
        self.assertEqual(reading["kind"], "sparse")
        self.assertEqual(reading["anchor_job"], plan["job_id"])
        self.assertEqual([r["source"]["step_id"] for r in reading["raw_refs"]], list("56789"))

    def test_publication_clears_only_edits_in_its_input(self):
        self.observations(1, 2, 3, 4)
        pending = self.memory.plan("lab")
        self.observations(1, voltage=6)
        self.publish_dense(pending)
        repair = self.memory.plan("lab")
        self.observations(5)
        self.publish_dense(repair)
        self.assertEqual(self.memory.plan("lab")["kind"], "sparse")
