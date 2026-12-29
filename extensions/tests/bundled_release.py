"""Run with the installed wheel and optional scientific dependencies, not PYTHONPATH.

AROS_BROWSER_EXECUTABLE may select an existing local Chromium for this check.
No model, credential, remote website, Wolfram engine or existing service is used.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import zipfile

import aros_extensions


class InstalledBundleTests(unittest.TestCase):
    def test_complete_wheel_packages_install_and_execute_browser_and_presentation(self):
        self.assertIn("site-packages", str(Path(aros_extensions.__file__)))
        with tempfile.TemporaryDirectory(prefix="aros-shipped-tools-") as temporary:
            workspace = Path(temporary)
            def command(*args):
                result = subprocess.run([sys.executable, "-B", *map(str, args)], cwd=workspace,
                    capture_output=True, text=True, timeout=60)
                self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
                return result.stdout
            catalog = json.loads(command("-m", "aros_extensions", "bundled"))
            self.assertNotIn("ai-image", {item["bundle_id"] for item in catalog["items"]})
            self.assertFalse((Path(aros_extensions.__file__).parent / "bundled/skills/ai-image").exists())
            receipts = {}
            for item in catalog["items"]:
                bundle_id = item["bundle_id"]
                receipt = json.loads(command("-m", "aros_extensions", "install-bundle", bundle_id,
                    "--workspace", workspace, "--command-id", "install-" + bundle_id))
                self.assertFalse(any("__pycache__" in entry["path"] or entry["path"].endswith(".pyc")
                                     for entry in receipt["files"]))
                for entry in receipt["files"]:
                    self.assertTrue((workspace / receipt["path"] / entry["path"]).exists())
                receipts[bundle_id] = receipt
            self.assertTrue((workspace / "Skills/research-release/repo_template/.gitignore").is_file())
            self.assertTrue((workspace / "Skills/research-writing/templates/nature_final/sn-nature.bst").is_file())
            self.assertEqual(json.loads(command("-m", "aros_extensions", "install-bundle", "research-release",
                "--workspace", workspace, "--command-id", "install-research-release")), receipts["research-release"])

            browser = workspace / "Skills/browser-playwright"
            options = ["--browser-executable", os.environ["AROS_BROWSER_EXECUTABLE"]] if os.environ.get("AROS_BROWSER_EXECUTABLE") else []
            capture = json.loads(command(browser / "scripts/capture.py", "--file", browser / "examples/local-page.html",
                "--output", "page-evidence", "--click", "#reveal", "--wait-for", "#result", *options))
            self.assertEqual(capture["status"], "captured")
            self.assertEqual(capture["title"], "Research browser check")
            self.assertIn("Interaction recorded: 2 + 2 = 4.", (workspace / "page-evidence/page.txt").read_text())
            self.assertTrue((workspace / "page-evidence/page.png").read_bytes().startswith(b"\x89PNG"))
            self.assertEqual(capture["page_errors"], [])

            slides = workspace / "Skills/research-writing/slides"
            command(slides / "pptx_starter.py", "--output", "editable.pptx", "--contract", "layout.json")
            with zipfile.ZipFile(workspace / "editable.pptx") as deck:
                self.assertTrue(any(name.startswith("ppt/slides/slide") and name.endswith(".xml") for name in deck.namelist()))
                self.assertIsNone(deck.testzip())
            command(slides / "text_fit.py", "layout.json", "--output", "fit-report.json")


if __name__ == "__main__":
    unittest.main()
