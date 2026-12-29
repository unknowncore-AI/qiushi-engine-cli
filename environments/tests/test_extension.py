from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import venv


spec = importlib.util.spec_from_file_location(
    "create_extension", Path(__file__).parents[1] / "create_extension.py"
)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class SharedBaseExtensionTest(unittest.TestCase):
    def test_selected_base_is_visible_and_only_the_new_extension_is_written(self):
        with tempfile.TemporaryDirectory(prefix="aros-env-") as temporary:
            root = Path(temporary)
            base = root / "shared-base-v1"
            venv.create(base, with_pip=False)
            base_python = base / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
            base_site = Path(module.probe(base_python)["site_packages"][0])
            shared = base_site / "aros_test_shared.py"
            shared.write_text("VALUE = 'shared-v1'\n", encoding="utf-8")
            lock = root / "base.lock"
            lock.write_text("# minimal Python base v1\n", encoding="utf-8")
            destination = root / "project" / "env-v1"
            receipt = module.create_extension(base_python, lock, "base-v1", destination, with_pip=False)
            extension_python = Path(receipt["extension_python"])
            extension_site = Path(module.probe(extension_python)["site_packages"][0])
            (extension_site / "aros_test_project.py").write_text("VALUE = 'project-v1'\n", encoding="utf-8")
            actual = json.loads(subprocess.check_output([
                str(extension_python), "-B", "-c",
                "import json, aros_test_shared, aros_test_project; "
                "print(json.dumps([aros_test_shared.VALUE, aros_test_project.VALUE]))",
            ], text=True))
            self.assertEqual(actual, ["shared-v1", "project-v1"])
            self.assertEqual(shared.read_text(encoding="utf-8"), "VALUE = 'shared-v1'\n")
            self.assertFalse((base_site / "aros_test_project.py").exists())
            self.assertEqual(receipt["declared_base_id"], "base-v1")
            self.assertEqual(len(receipt["base_lock_sha256"]), 64)
            self.assertEqual(json.loads((destination / "aros-environment.json").read_text()), receipt)
            with self.assertRaises(FileExistsError):
                module.create_extension(base_python, lock, "base-v1", destination, with_pip=False)
            with self.assertRaisesRegex(ValueError, "outside the shared base"):
                module.create_extension(base_python, lock, "base-v1", base / "project", with_pip=False)


if __name__ == "__main__":
    unittest.main()
