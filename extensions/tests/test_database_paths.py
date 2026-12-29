"""Package versions remain readable through native local path spellings."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import os
from pathlib import Path
import sqlite3
import tempfile
import unittest

from aros_extensions import ExtensionStore


class DatabasePaths(unittest.TestCase):
    def test_package_store_readonly_and_reopen_preserve_version(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "研究 % #"
            if os.name == "nt":
                root = root / ("long-research-" * 12) / ("extensions-" * 12)
            root.mkdir(parents=True)
            skill = root / "Skills/method"
            skill.mkdir(parents=True)
            (skill / "SKILL.md").write_text("---\nname: method\ndescription: Retained method\n---\nMethod body\n", encoding="utf-8")
            with closing(ExtensionStore(root)) as store:
                receipt = store.adopt(kind="skill", name="method", operation_id="adopt")
            alternate = Path("\\\\?\\" + str(root)) if os.name == "nt" else root
            if os.name == "nt":
                self.assertGreater(len(str(root)), 260)

            def reopen(index):
                for turn in range(10):
                    path = alternate if (index + turn) % 2 else root
                    with closing(ExtensionStore(path, read_only=bool(turn % 2))) as store:
                        self.assertEqual(store.current("skill", "method"), receipt)
                        self.assertIn("Method body", store.read("skill", "method", "SKILL.md", revision=receipt["revision"])["text"])
                        if store.read_only:
                            with self.assertRaises(sqlite3.OperationalError):
                                store.db.execute("DELETE FROM installed")
            with ThreadPoolExecutor(max_workers=4) as workers:
                list(workers.map(reopen, range(4)))
            self.assertEqual((skill / "SKILL.md").read_text(encoding="utf-8").count("Method body"), 1)


if __name__ == "__main__":
    unittest.main()
