import unittest
from types import SimpleNamespace
from unittest.mock import patch

from aros_research import job_results, loop_work


class LostJobTests(unittest.TestCase):
    def test_only_published_local_loss_releases_review_and_reaches_memory(self):
        receipt = {"execution_id": "work", "status": "unknown", "backend_id": "local", "pid": 42}
        job = {"execution_id": "work", "origin_run_id": "origin", "receipt": receipt}
        gateway = SimpleNamespace(jobs=lambda *args, **kwargs: {"items": [job], "has_more": False})
        service = SimpleNamespace(gateway=gateway, support_work=True)
        binding = {"run_ids": ["origin"], "session_id": "session"}
        snapshot = {"status": "completed", "spec": {"scope": {}, "domain": {}, "run_id": "origin"}}
        state = {"loop_id": "loop", "jobs": [job], "support": [], "producer_runs": [],
                 "agents": [], "active_executions": []}
        with patch.object(loop_work, "view", return_value=state):
            self.assertFalse(loop_work.can_review(service, "session"))
            job["delivery"] = {"delivery_id": "observation", "receipt": dict(receipt)}
            self.assertTrue(loop_work.can_review(service, "session"))
            work = job_results.memory_children(service, binding, snapshot)
            self.assertEqual(work, {"pending": [], "initial_job_deliveries": ["observation"]})
            self.assertEqual(job["receipt"]["status"], "unknown")
            job["delivery"]["delivered_to_run_id"] = "origin"
            self.assertEqual(job_results.memory_children(service, binding, snapshot)["initial_job_deliveries"], [])
            receipt.pop("pid")
            job["delivery"]["receipt"] = dict(receipt)
            self.assertTrue(loop_work.can_review(service, "session"))
            job["delivery"]["receipt"]["execution_id"] = "unrelated"
            self.assertFalse(loop_work.can_review(service, "session"))
            job["delivery"]["receipt"] = dict(receipt)
            self.assertTrue(loop_work.can_review(service, "session"))
            receipt["backend_id"] = "remote"
            self.assertFalse(loop_work.can_review(service, "session"))
            self.assertEqual(job_results.memory_children(service, binding, snapshot)["pending"],
                             [{"execution_id": "work", "state": "unknown"}])
