"""Live package edits and fixed captures share their original working tree."""
from contextlib import closing, ExitStack
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from aros_extensions import ExtensionStore, PackageConflict
from aros_extensions import layout, packages


class PackageEdits(unittest.TestCase):
    def test_recovery_retains_original_versions_and_edits_after_directory_moves(self):
        for workspace_based in (False, True):
            with self.subTest(workspace_based=workspace_based), tempfile.TemporaryDirectory() as temporary:
                workspace = Path(temporary) / "Research"
                workspace.mkdir()
                root = workspace / "Extensions"
                source = Path(temporary) / "source"
                source.mkdir()
                (source / "SKILL.md").write_text("Original method", encoding="utf-8")
                with closing(ExtensionStore(root, working_root=workspace if workspace_based else root)) as store:
                    original = store.install(source, kind="skill", name="method", operation_id="original")
                    (source / "SKILL.md").write_text("Updated method", encoding="utf-8")
                    relocate = packages._relocate

                    def interrupt_install(workspace, source, target, **options):
                        if source.parent.name == ".staging":
                            raise OSError("Interrupted after preserving the previous working tree")
                        relocate(workspace, source, target, **options)

                    with patch.object(packages, "_relocate", side_effect=interrupt_install):
                        with self.assertRaises(OSError):
                            store.install(source, kind="skill", name="method", operation_id="update",
                                          expected_revision=original["revision"])
                    updated = store.recover()[0]
                    self.assertEqual(store.read("skill", "method", "SKILL.md")["text"], "Updated method")
                    self.assertEqual(store.read("skill", "method", "SKILL.md", revision=original["revision"])["text"],
                                     "Original method")
                    self.assertEqual(list((root / ".staging").iterdir()), [])
                    working = (workspace if workspace_based else root) / updated["path"]
                    (working / "SKILL.md").write_text("Later human edit", encoding="utf-8")

                    def interrupt_uninstall(*arguments, **options):
                        relocate(*arguments, **options)
                        raise OSError("Interrupted after archiving the working tree")

                    with patch.object(packages, "_relocate", side_effect=interrupt_uninstall):
                        with self.assertRaises(OSError):
                            store.uninstall(kind="skill", name="method", operation_id="remove",
                                            expected_revision=updated["revision"])
                    removed = store.recover()[0]
                    self.assertEqual((root / removed["preserved_working_copy"] / "SKILL.md").read_text(),
                                     "Later human edit")
                    self.assertIsNone(store.current("skill", "method"))
                    self.assertEqual(store.recover(), [])

    def test_invalid_recovery_paths_preserve_pending_operations_and_other_files(self):
        with tempfile.TemporaryDirectory() as temporary:
            workspace = Path(temporary) / "Research"
            workspace.mkdir()
            outside = Path(temporary) / "other-research"
            outside.mkdir()
            (outside / "keep.txt").write_text("Unrelated research", encoding="utf-8")
            source = Path(temporary) / "source"
            source.mkdir()
            (source / "SKILL.md").write_text("Method", encoding="utf-8")
            root = workspace / "System/state/extensions"
            with closing(ExtensionStore(root, working_root=workspace)) as store:
                with patch.object(store, "_finish", side_effect=OSError("Interrupted before publication")):
                    with self.assertRaises(OSError):
                        store.install(source, kind="skill", name="method", operation_id="install")
                original = store.db.execute("SELECT pending FROM operations WHERE operation_id='install'").fetchone()[0]
                for field, value in (("stage", str(outside)), ("backup", ".staging/../../other-research"),
                                     ("path", "System/env/method"), ("version_path", str(outside))):
                    with self.subTest(field=field):
                        pending = json.loads(original)
                        (pending["receipt"] if field in {"path", "version_path"} else pending)[field] = value
                        encoded = json.dumps(pending)
                        store.db.execute("UPDATE operations SET pending=? WHERE operation_id='install'", (encoded,))
                        with self.assertRaises(PackageConflict):
                            store.recover()
                        self.assertEqual(store.db.execute("SELECT pending FROM operations WHERE operation_id='install'").fetchone()[0], encoded)
                        self.assertEqual((outside / "keep.txt").read_text(), "Unrelated research")
                store.db.execute("UPDATE operations SET pending=? WHERE operation_id='install'", (original,))
                staging = root / ".staging"
                saved = root / ".staging-owned"
                staging.rename(saved)
                layout._directory_alias(staging, outside)
                with self.assertRaises((OSError, PackageConflict)):
                    store.recover()
                layout._remove_alias(staging, staging.lstat())
                saved.rename(staging)
                installed = store.recover()[0]
                with patch.object(store, "_remove", side_effect=OSError("Interrupted removal")):
                    with self.assertRaises(OSError):
                        store.uninstall(kind="skill", name="method", operation_id="remove",
                                        expected_revision=installed["revision"])
                original = store.db.execute("SELECT pending FROM operations WHERE operation_id='remove'").fetchone()[0]
                pending = json.loads(original)
                pending["archive"] = str(outside / "archive")
                store.db.execute("UPDATE operations SET pending=? WHERE operation_id='remove'", (json.dumps(pending),))
                with self.assertRaises(PackageConflict):
                    store.recover()
                self.assertFalse((outside / "archive").exists())
                self.assertEqual(store.read("skill", "method", "SKILL.md", revision=installed["revision"])["text"], "Method")
                store.db.execute("UPDATE operations SET pending=? WHERE operation_id='remove'", (original,))
                self.assertEqual(store.recover()[0]["status"], "uninstalled")
                self.assertEqual((outside / "keep.txt").read_text(), "Unrelated research")

    def test_all_package_kinds_refresh_live_reads_and_capture_without_replacing_files(self):
        for kind, collection, marker in (("skill", "Skills", "SKILL.md"),
                                         ("mcp", "MCP", "manifest.json"),
                                         ("plugin", "Plugins", "plugin.json")):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as temporary, ExitStack() as opened:
                workspace = Path(temporary)
                working = workspace / collection / "method"
                working.mkdir(parents=True)

                def edit(version):
                    description = f"Method version {version}"
                    text = (f"---\nname: method\ndescription: {description}\n---\nGuide {version}\n"
                            if kind == "skill" else json.dumps({"name": "method", "description": description}))
                    (working / marker).write_text(text, encoding="utf-8")
                    (working / "script.py").write_text(f"print({version!r})\n")

                edit("one")
                original_inode = working.stat().st_ino
                store = opened.enter_context(closing(ExtensionStore(workspace / "System/state/extensions", working_root=workspace)))
                initial = store.adopt(kind=kind, name="method", operation_id="adopt")
                observed = store.catalog(kind=kind)["items"][0]
                edit("two")
                current = store.catalog(kind=kind)["items"][0]
                self.assertEqual(current["description"], "Method version two")
                self.assertEqual(current["base_revision"], initial["revision"])
                self.assertNotEqual(current["token"], observed["token"])
                self.assertIn("two", store.read(kind, "method", marker, expected_token=current["token"])["text"])
                with self.assertRaises(PackageConflict):
                    store.read(kind, "method", marker, expected_token=observed["token"])

                # An interrupted command owns the already captured cut. Recovery
                # must not replace later edits or snapshot a different version.
                with patch.object(store, "_finish", side_effect=RuntimeError("interrupted after preparation")):
                    with self.assertRaises(RuntimeError):
                        store.checkpoint(kind=kind, name="method", operation_id="capture",
                                         expected_revision=initial["revision"])
                edit("three")
                captured = store.recover()[0]
                replay = store.checkpoint(kind=kind, name="method", operation_id="capture",
                                          expected_revision=initial["revision"])
                self.assertEqual(replay, captured)
                self.assertEqual(captured["path"], f"{collection}/method")
                self.assertEqual(captured["working_copy_base"], "workspace")
                self.assertEqual(working.stat().st_ino, original_inode)
                self.assertIn("three", store.read(kind, "method", "script.py")["text"])
                self.assertIn("two", store.read(kind, "method", "script.py", revision=captured["revision"])["text"])
                self.assertIn("one", store.read(kind, "method", "script.py", revision=initial["revision"])["text"])
                self.assertEqual(len(store.history(kind, "method")), 2)


if __name__ == "__main__":
    unittest.main()
