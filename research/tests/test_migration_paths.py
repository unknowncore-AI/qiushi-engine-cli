from contextlib import closing
from pathlib import Path
import shutil
import sqlite3
import tempfile
import unittest
from unittest.mock import patch

from aros_research.storage import migration
from aros_research.storage.connection import connect
from aros_research.storage.heads import HEADS


class MigrationPathTests(unittest.TestCase):
    def test_installation_name_is_not_an_interpolation_template(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scripts = root / "Research 50% #1" / "migrations"
            shutil.copytree(migration._MIGRATIONS, scripts, ignore=shutil.ignore_patterns("__pycache__"))
            with patch.object(migration, "_MIGRATIONS", scripts), patch.object(migration, "_catalog", None):
                for initial in ("research_0042_poll", "research_0045"):
                    path = root / f"{initial}.sqlite"
                    with closing(connect(path)) as db:
                        migration.migrate(db, initial)
                    with closing(sqlite3.connect(path)) as db:
                        self.assertEqual(db.execute("SELECT version_num FROM alembic_version").fetchall(), [(initial,)])
                    with closing(connect(path)) as db:
                        migration.migrate(db, HEADS["research"])
                    with closing(sqlite3.connect(path)) as db:
                        rows = db.execute("SELECT version_num FROM alembic_version").fetchall()
                        self.assertEqual(rows, [(HEADS["research"],)])
