"""Selected packages stay coherent across edits, concurrent readers and reply loss."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import json
from pathlib import Path
import shutil
import stat
import tempfile
import threading
import unittest
from unittest.mock import patch

from aros_extensions import ExtensionStore, PackageConflict, PackageError


class RunPackages(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.workspace = Path(temporary.name)
        self.root = self.workspace / "System/state/extensions"
        self.working = self.workspace / "Skills/method"
        (self.working / "scripts").mkdir(parents=True)
        (self.working / "references/empty").mkdir(parents=True)
        (self.working / "SKILL.md").write_text("---\nname: method\ndescription: Original method\n---\nRead scripts/check.py\n")
        (self.working / "scripts/check.py").write_text("print('one')\n")
        (self.working / "scripts/check.py").chmod(0o755)
        (self.working / "references/data.bin").write_bytes(bytes(range(256)))
        self.store = ExtensionStore(self.root, working_root=self.workspace)
        self.addCleanup(lambda: self.store.close())
        self.installed = self.store.adopt(kind="skill", name="method", operation_id="install")

    def open(self):
        return ExtensionStore(self.root, working_root=self.workspace, create_working=False)

    def read(self, run, path="SKILL.md", **arguments):
        return self.store.read("skill", "method", path, run_id=run, **arguments)

    def test_complete_current_package_is_selected_once_without_installation_or_working_changes(self):
        script = self.working / "scripts/check.py"
        script.write_text("print('two')\n", newline="\n")
        working_identity = self.working.stat().st_ino
        preview = self.store.catalog(kind="skill")["items"][0]
        first = self.read("run", expected_token=preview["token"], limit=17)
        selected = first["ref"]["revision"]
        self.assertNotEqual(selected, self.installed["revision"])
        self.assertEqual(self.store.current("skill", "method"), self.installed)
        script.write_text("print('three')\n", newline="\n")
        (self.working / "new.txt").write_text("Later addition")
        (self.working / "SKILL.md").write_text("A later working guide")
        # The original call and its live preview token are safe to retry even
        # when its successful first response was lost before reaching the Run.
        self.assertEqual(self.read("run", expected_token=preview["token"], limit=17), first)
        tail = self.read("run", offset=first["next_offset"], expected_token=first["token"])
        self.assertIn("Original method", first["text"] + tail["text"])
        self.assertEqual(self.read("run", "scripts/check.py")["text"], "print('two')\n")
        listing = self.store.list_files("skill", "method", run_id="run")
        self.assertNotIn("new.txt", {item["path"] for item in listing["items"]})
        self.assertEqual(listing["ref"], first["ref"])
        archive = self.root / first["package_path"]
        self.assertEqual((archive / "references/data.bin").read_bytes(), bytes(range(256)))
        self.assertTrue((archive / "references/empty").is_dir())
        self.assertEqual(stat.S_IMODE((archive / "scripts/check.py").stat().st_mode),
                         stat.S_IMODE(script.stat().st_mode))
        newer = self.read("next-run", "scripts/check.py")
        self.assertEqual(newer["text"], "print('three')\n")
        self.assertNotEqual(newer["ref"], first["ref"])
        with patch("aros_extensions.selections.shutil.copytree", side_effect=AssertionError("same package must reuse its archive")):
            self.assertEqual(self.read("another-run", "scripts/check.py")["ref"], newer["ref"])
        self.assertEqual(self.working.stat().st_ino, working_identity)
        self.assertEqual(script.read_text(), "print('three')\n")
        self.assertEqual(self.store.current("skill", "method"), self.installed)
        self.assertEqual(len(self.store.history("skill", "method")), 3)

    def test_concurrent_plugin_guides_choose_one_whole_package_and_accept_original_preview_tokens(self):
        plugin = self.workspace / "Plugins/lab"
        for name in ("analyze", "review"):
            guide = plugin / "skills" / name / "SKILL.md"
            guide.parent.mkdir(parents=True)
            guide.write_text(f"---\nname: {name}\ndescription: {name} method\n---\nRead ../../shared.py\n")
        (plugin / "plugin.json").write_text(json.dumps({"name": "lab"}))
        (plugin / "shared.py").write_text("print('installed')\n")
        installed = self.store.adopt(kind="plugin", name="lab", operation_id="plugin")
        (plugin / "shared.py").write_text("print('selected')\n", newline="\n")
        items = [item for item in self.store.catalog(kind="skill")["items"] if item["ref"]["kind"] == "plugin"]
        ready = threading.Barrier(4)

        def choose(index):
            with closing(self.open()) as store:
                ready.wait()
                item = items[index % len(items)]
                return store.read("plugin", "lab", item["entrypoint"], run_id="parallel",
                                  expected_token=item["token"])

        with ThreadPoolExecutor(max_workers=4) as readers:
            pages = list(readers.map(choose, range(4)))
        self.assertEqual(len({page["ref"]["revision"] for page in pages}), 1)
        self.assertEqual(len(self.store.history("plugin", "lab")), 2)
        self.assertEqual(len(list((self.root / ".versions").iterdir())), 3)
        (plugin / "shared.py").write_text("print('later')\n")
        self.assertEqual(self.store.read("plugin", "lab", "shared.py", run_id="parallel")["text"], "print('selected')\n")
        self.assertEqual(self.store.current("plugin", "lab"), installed)
        self.assertFalse((self.workspace / "Skills/analyze").exists())

    def test_slow_failed_package_copy_does_not_hold_or_remove_another_packages_selection(self):
        small = self.workspace / "Skills/small"
        small.mkdir()
        (small / "SKILL.md").write_text("Small installed method")
        self.store.adopt(kind="skill", name="small", operation_id="small-install")
        (small / "SKILL.md").write_text("Small current method")
        (self.working / "scripts/check.py").write_text("print('large current package')\n", newline="\n")
        opened = threading.Barrier(3)
        copying, release = threading.Event(), threading.Event()

        def large_read():
            with closing(self.open()) as store:
                copy = store._copy_file

                def slow_copy(source, target):
                    result = copy(source, target)
                    if Path(source).name == "check.py":
                        copying.set()
                        if not release.wait(5):
                            raise AssertionError("test did not release the slow copy")
                        raise OSError("copy interrupted after creating partial content")
                    return result

                with patch.object(store, "_copy_file", side_effect=slow_copy):
                    opened.wait()
                    return store.read("skill", "method", "SKILL.md", run_id="large")

        def small_read():
            with closing(self.open()) as store:
                opened.wait()
                if not copying.wait(5):
                    raise AssertionError("large package never entered its copy")
                return store.read("skill", "small", "SKILL.md", run_id="small")

        with ThreadPoolExecutor(max_workers=2) as readers:
            large = readers.submit(large_read)
            independent = readers.submit(small_read)
            opened.wait()
            try:
                self.assertTrue(copying.wait(5))
                selected = independent.result(timeout=1)
                self.assertEqual(selected["text"], "Small current method")
                self.assertFalse(large.done(), "the independent read must finish while the large copy is blocked")
            finally:
                release.set()
            with self.assertRaisesRegex(OSError, "copy interrupted"):
                large.result(timeout=5)
        self.assertEqual(self.store.read("skill", "small", "SKILL.md", run_id="small")["ref"], selected["ref"])
        self.assertEqual(len(list((self.root / ".versions").iterdir())), 3,
                         "only the failed capture's partial archive must be removed")
        self.assertEqual(self.read("large", "scripts/check.py")["text"], "print('large current package')\n")

    def test_restart_finishes_the_selected_cut_without_recapturing_later_edits(self):
        (self.working / "scripts/check.py").write_text("print('captured')\n", newline="\n")
        item = self.store.catalog()["items"][0]
        with patch("aros_extensions.selections.commit", side_effect=OSError("lost after durable preparation")):
            with self.assertRaises(OSError):
                self.read("lost", expected_token=item["token"])
        self.assertEqual(self.store.current("skill", "method"), self.installed)
        self.assertEqual(self.store.catalog()["items"][0]["content_status"], "readable")
        self.store.close()
        (self.working / "SKILL.md").write_text("Later guide")
        (self.working / "scripts/check.py").write_text("print('later')\n")
        self.store = self.open()
        with patch("aros_extensions.selections.shutil.copytree", side_effect=AssertionError("recovery cannot recapture")):
            recovered = self.read("lost", expected_token=item["token"])
            self.assertIn("Original method", recovered["text"])
            self.assertEqual(self.read("lost", "scripts/check.py")["text"], "print('captured')\n")
            self.assertEqual(self.store.recover(), [])
        self.assertEqual((self.working / "SKILL.md").read_text(), "Later guide")
        self.assertEqual(self.store.current("skill", "method"), self.installed)

    def test_edited_plugin_metadata_does_not_turn_a_read_into_installation_validation(self):
        plugin = self.workspace / "Plugins/lab"
        guide = plugin / "skills/analyze/SKILL.md"
        guide.parent.mkdir(parents=True)
        guide.write_text("---\nname: analyze\ndescription: An analysis method\n---\nRead ../../shared.py\n")
        manifest = plugin / "plugin.json"
        manifest.write_text(json.dumps({"name": "lab"}))
        (plugin / "shared.py").write_text("print('selected')\n", newline="\n")
        installed = self.store.adopt(kind="plugin", name="lab", operation_id="plugin")
        for state in ("invalid", "missing"):
            if state == "invalid":
                manifest.write_text("{unfinished")
            else:
                manifest.unlink()
            with self.subTest(state=state):
                item = next(item for item in self.store.catalog(kind="skill")["items"]
                            if item["ref"]["kind"] == "plugin")
                self.assertEqual(item["content_status"], "readable")
                selected = self.store.read("plugin", "lab", item["entrypoint"],
                                           run_id=state, expected_token=item["token"])
                self.assertIn("An analysis method", selected["text"])
                self.assertEqual(self.store.read("plugin", "lab", "shared.py", run_id=state)["text"],
                                 "print('selected')\n")
                with self.assertRaises(PackageError):
                    self.store.checkpoint(kind="plugin", name="lab", operation_id=state,
                                          expected_revision=installed["revision"])
                self.assertEqual(self.store.current("plugin", "lab"), installed)

    def test_stale_preview_and_copy_race_do_not_bind_or_publish_a_mixed_package(self):
        item = self.store.catalog()["items"][0]
        (self.working / "SKILL.md").write_text("Changed guide")
        with self.assertRaises(PackageConflict):
            self.read("stale", expected_token=item["token"])
        self.assertEqual(len(self.store.history("skill", "method")), 1)
        copy = self.store._copy_file

        def change_after_copy(source, target):
            result = copy(source, target)
            if Path(source).name == "check.py":
                Path(source).write_text("print('concurrent correction')\n", newline="\n")
            return result

        with patch.object(self.store, "_copy_file", side_effect=change_after_copy):
            with self.assertRaises(PackageConflict):
                self.read("raced")
        self.assertEqual(len(list((self.root / ".versions").iterdir())), 1)
        self.assertEqual(self.store.recover(), [])
        self.assertEqual(self.read("raced", "scripts/check.py")["text"], "print('concurrent correction')\n")
        self.assertEqual(self.store.current("skill", "method"), self.installed)

    def test_explicit_versions_preserve_the_default_and_uninstall_preserves_selected_reads(self):
        (self.working / "SKILL.md").write_text("New installed guide")
        newer = self.store.checkpoint(kind="skill", name="method", operation_id="new",
                                      expected_revision=self.installed["revision"])
        original = self.read("reader", revision=self.installed["revision"])
        self.assertIn("Original method", self.read("reader")["text"])
        explicit = self.read("reader", revision=newer["revision"])
        self.assertEqual(explicit["text"], "New installed guide")
        self.assertEqual(explicit["run_ref"], original["ref"])
        self.assertEqual(explicit["current_base_revision"], newer["revision"])
        self.assertIsNone(explicit["current_ref"]["revision"])
        self.assertIn("Original method", self.read("reader")["text"])
        self.store.uninstall(kind="skill", name="method", operation_id="remove", expected_revision=newer["revision"])
        shutil.rmtree(self.workspace / "Skills")
        self.store.close()
        self.store = self.open()
        self.assertFalse((self.workspace / "Skills").exists(), "archive reads must not recreate user working paths")
        retained = self.read("reader")
        self.assertEqual(retained["ref"], original["ref"])
        self.assertIsNone(retained["current_ref"])
        self.assertIsNone(retained["current_base_revision"])
        self.assertIn("Original method", retained["text"])
        self.assertIsNotNone(self.store.list_files("skill", "method", run_id="reader")["run_ref"])


if __name__ == "__main__":
    unittest.main()
