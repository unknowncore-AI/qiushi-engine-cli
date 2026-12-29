"""Exercise lock lifetimes on a temporary PostgreSQL server over a local socket."""
from contextlib import ExitStack, closing
import json
import os
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch
from uuid import uuid4

from aros_research.database import StorageConfig, connect
from aros_research.purge import ResearchPurge
from aros_research.purge_support import _owner_locks


@unittest.skipUnless(os.name == "posix" and os.environ.get("AROS_TEST_PG_BIN"), "Requires isolated PostgreSQL")
class ProjectLocks(unittest.TestCase):
    def setUp(self):
        bin_dir = Path(os.environ["AROS_TEST_PG_BIN"])
        # libpq needs the full socket pathname to fit in sockaddr_un.sun_path.
        root = Path(self.enterContext(tempfile.TemporaryDirectory(dir="/tmp")))
        init = [bin_dir / "initdb", "-D", root, "-U", "fixture", "--no-sync", "--no-locale", "-E", "UTF8"]
        if share := os.environ.get("AROS_TEST_PG_SHARE"):
            init.extend(["-L", share])
        subprocess.run(init, check=True, capture_output=True)
        ctl = [bin_dir / "pg_ctl", "-D", root, "-w"]
        subprocess.run([*ctl, "-o", "-c listen_addresses='' -k .", "-l", root / "postgres.log", "start"],
                       check=True, capture_output=True)
        self.addCleanup(subprocess.run, [*ctl, "-m", "fast", "stop"], check=True, capture_output=True)
        self.enterContext(patch.dict(os.environ, {"TEST_PURGE_PG": f"host='{root}' dbname=postgres user=fixture"}))
        self.storage = StorageConfig(kind="postgres", connection_ref="TEST_PURGE_PG",
                                     namespace="aros_" + uuid4().hex, tls_mode="disable")
        self.root = root

    def target(self, domain):
        return self.storage.target(self.root / domain, domain)

    def test_one_connection_per_domain_retains_each_lock_and_releases_on_failure(self):
        db = self.enterContext(closing(connect(self.target("research"))))
        self.addCleanup(db.engine.dispose)

        def locks():
            return db.execute("""SELECT count(*), count(DISTINCT pid) FROM pg_locks
                WHERE locktype='advisory' AND granted""").fetchone()[:]

        def interrupt(**request):
            self.assertEqual(locks(), (24, 2))
            self.assertFalse(db.in_transaction)
            raise TimeoutError("no reply")

        app = SimpleNamespace(db_target=self.target, has_domain=lambda name: name == "long_memory",
                              gateway=SimpleNamespace(purge_runs=interrupt))
        operation = ResearchPurge(app, SimpleNamespace(db=db, store=None))
        plan = {"session_ids": [f"s{i}" for i in range(6)], "batches": [{"run_ids": ["run"]}]}
        row = {"command_id": "delete", "progress": json.dumps({"prepared": True}), "plan": json.dumps(plan)}
        with self.assertRaisesRegex(TimeoutError, "no reply"):
            operation._advance(row, lambda: None)
        self.assertEqual(locks(), (0, 0))
        with closing(connect(self.target("ttcs"))) as owner, ExitStack() as stack:
            bindings = [{"owner": str(i)} for i in range(10)]
            _owner_locks(owner, "ttcs", {"bindings": bindings}, stack)
            self.assertEqual(locks(), (10, 1))
        self.assertEqual(locks(), (0, 0))
        self.assertEqual(db.engine.pool.checkedout(), 0)
