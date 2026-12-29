"""A durable selection belongs to the same job across a process restart."""
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase

from aros_research.database import transaction
from aros_research.dreaming.materials import reading_view
from aros_research.dreaming.service import DreamingService


class DreamingResumeTests(TestCase):
    def test_owner_is_not_part_of_the_expandable_file_reference(self):
        ref = dict(origin="library", object_id="record", version_id="v2")
        scope = dict(workspace_id="project", user_id="owner")
        original = dict(ref=dict(ref, scope=scope), text="Original measurements")
        self.assertEqual(reading_view(original), dict(scope=scope, ref=ref, text=original["text"]))
        self.assertEqual(original["ref"]["scope"], scope)

    def test_restart_during_selection_reconnects_to_the_only_reserved_job(self):
        path = Path(self.enterContext(TemporaryDirectory())) / "memory.sqlite"
        DreamingService(path, None, None)
        selection = "dreaming-context:existing"
        with transaction(path, write=True, owner=("dreaming-job", "job")) as db:
            db.execute("""INSERT INTO dreaming_context_recovery(job_id,record) VALUES ('job',:data)""",
                dict(data=json.dumps(dict(run_id="run", status="organizing", continuation_id=None))))
            db.execute("""INSERT INTO continuation_jobs(job_id,run_id,request,status,record)
                VALUES (:key,'run',:request,'ready','{}')""",
                dict(key=selection, request=json.dumps(dict(source_message_ids=["raw"]))))
        owner = DreamingService(path, None, None).recovery
        self.assertEqual(owner._recover_selection(owner._row("job")), selection)
        saved = owner._row("job")["record"]
        self.assertEqual((saved["continuation_id"], saved["selected"]), (selection, ["raw"]))
        self.assertEqual(owner.continuation.pending_ids(), [selection])
