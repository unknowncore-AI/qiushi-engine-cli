"""Catalog renames preserve installed packages, pinned reads and command receipts."""
from contextlib import closing
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from aros_extensions import ExtensionStore, PackageConflict, PackageError
from aros_extensions.bundles import bundled_catalog, install_bundle, install_defaults


class BundleAliasesTests(unittest.TestCase):
    def test_prepared_installation_finishes_after_its_bundle_is_retired(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / "retired"
            source.mkdir()
            (source / "SKILL.md").write_text("---\nname: retired\ndescription: Original method\n---\nOriginal instructions.\n")
            with closing(ExtensionStore(root / "store")) as store:
                with patch.object(store, "_switch", side_effect=RuntimeError("interrupted")):
                    with self.assertRaisesRegex(RuntimeError, "interrupted"):
                        store.install(source, kind="skill", name="retired", operation_id="original-install",
                                      source_identity="bundled:retired@1.0.0")
            with closing(ExtensionStore(root / "store")) as store:
                receipt = install_bundle(store, "retired", operation_id="original-install")
                self.assertEqual(receipt["name"], "retired")
                self.assertIn("Original instructions.", store.read("skill", "retired", "SKILL.md")["text"])
                self.assertEqual(install_bundle(store, "retired", operation_id="original-install"), receipt)
                with self.assertRaises(PackageConflict):
                    install_bundle(store, "different", operation_id="original-install")
                with self.assertRaises(PackageConflict):
                    install_bundle(store, "retired", operation_id="original-install", expected_revision="changed")
                with self.assertRaises(PackageError):
                    install_bundle(store, "retired", operation_id="new-install")

    def test_startup_updates_legacy_name_without_moving_its_pinned_run(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            workspace = root / "workspace"
            workspace.mkdir()
            legacy = root / "legacy"
            legacy.mkdir()
            (legacy / "SKILL.md").write_text("---\nname: qiushi-python\n---\nOriginal instructions.\n")
            with closing(ExtensionStore(workspace / "System/state/extensions", working_root=workspace)) as store:
                old = store.install(legacy, kind="skill", name="qiushi-python", operation_id="old-install",
                                    source_identity="bundled:qiushi-python@1.0.0")
                retained = store.read("skill", "qiushi-python", "SKILL.md", run_id="existing-run")
                install_defaults(store)
                updated = store.current("skill", "qiushi-python")
                self.assertNotEqual(updated["revision"], old["revision"])
                self.assertFalse((workspace / "System/skills/scientific-python").exists())
                self.assertIn("Scientific Python", store.read("skill", "qiushi-python", "SKILL.md", run_id="new-run")["text"])
                pinned = store.read("skill", "qiushi-python", "SKILL.md", run_id="existing-run")
                for key in ("ref", "run_ref", "text"):
                    self.assertEqual(pinned[key], retained[key])
                install_defaults(store)
                self.assertEqual(store.current("skill", "qiushi-python"), updated)

    def test_old_installation_and_command_keep_their_identity(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            workspace = root / "workspace"
            workspace.mkdir()
            legacy = root / "legacy"
            legacy.mkdir()
            (legacy / "SKILL.md").write_text("---\nname: qiushi-python\ndescription: Existing method\n---\nOriginal instructions.\n")
            with closing(ExtensionStore(workspace / "System/state/extensions", working_root=workspace)) as store:
                old = store.install(legacy, kind="skill", name="qiushi-python", operation_id="old-install",
                                    source_identity="bundled:qiushi-python@1.0.0")
                retained = store.read("skill", "qiushi-python", "SKILL.md", run_id="existing-run")
                self.assertEqual(install_bundle(store, "qiushi-python", operation_id="old-install"), old)
                self.assertFalse((workspace / "System/skills/scientific-python").exists())
                with self.assertRaises(PackageConflict):
                    install_bundle(store, "qiushi-python", operation_id="upgrade", expected_revision="wrong")
                updated = install_bundle(store, "qiushi-python", operation_id="upgrade", expected_revision=old["revision"])
                self.assertEqual(updated["name"], "qiushi-python")
                self.assertIn("Scientific Python", store.read("skill", "qiushi-python", "SKILL.md")["text"])
                pinned = store.read("skill", "qiushi-python", "SKILL.md", run_id="existing-run")
                for key in ("ref", "run_ref", "text"):
                    self.assertEqual(pinned[key], retained[key])
                self.assertEqual(install_bundle(store, "qiushi-python", operation_id="old-install"), old)
                self.assertEqual(install_bundle(store, "qiushi-python", operation_id="upgrade", expected_revision=old["revision"]), updated)

    def test_fresh_legacy_ids_select_canonical_packages_without_exposing_aliases(self):
        aliases = {"qiushi-python": "scientific-python", "qiushi-math-physics-tools": "math-physics",
                   "qiushi-lean-proof": "lean-proof", "qiushi-github-publish": "research-release"}
        catalog = bundled_catalog()["items"]
        names = {item["bundle_id"] for item in catalog}
        self.assertTrue(set(aliases.values()) <= names)
        self.assertFalse(set(aliases) & names)
        self.assertTrue(all("aliases" not in item for item in catalog))
        with tempfile.TemporaryDirectory() as temporary:
            workspace = Path(temporary)
            with closing(ExtensionStore(workspace / "System/state/extensions", working_root=workspace)) as store:
                for old, canonical in aliases.items():
                    with self.subTest(name=old):
                        receipt = install_bundle(store, old, operation_id="install:" + old)
                        self.assertEqual(receipt["name"], canonical)
                        self.assertTrue((workspace / "System/skills" / canonical / "SKILL.md").is_file())
                        self.assertFalse((workspace / "System/skills" / old).exists())
                        self.assertEqual(install_bundle(store, old, operation_id="install:" + old), receipt)


if __name__ == "__main__":
    unittest.main()
