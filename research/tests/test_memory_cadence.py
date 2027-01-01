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
        from unittest.mock import patch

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
