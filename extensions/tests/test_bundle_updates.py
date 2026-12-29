"""Bundled updates follow their installation owner without replacing user work."""
from contextlib import closing
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from aros_extensions import bundles, ExtensionStore
from aros_extensions.layout import STORE_PATH


class BundleUpdateTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.shipped = self.root / "bundled"
        self.shipped.mkdir()
        self.workspace = self.root / "Research"
        self.workspace.mkdir()
        self.store = ExtensionStore(self.workspace / STORE_PATH, working_root=self.workspace)
        self.addCleanup(self.store.close)
        self.patch = patch.object(bundles, "_ROOT", self.shipped)
        self.patch.start()
        self.addCleanup(self.patch.stop)

    def release(self, version, names, *, defaults=()):
        items = []
        for name in names:
            source = self.shipped / "skills" / name
            source.mkdir(parents=True, exist_ok=True)
            (source / "SKILL.md").write_text(f"---\nname: {name}\nversion: {version}\n---\nMethod {version}\n")
            (source / "resource.txt").write_text(f"Resource {version}")
            items.append({"bundle_id": name, "kind": "skill", "name": name,
                          "version": version, "source": f"skills/{name}", "default": name in defaults})
        (self.shipped / "catalog.json").write_text(json.dumps({"format": 1, "items": items}))

    def test_default_and_selected_optional_update_and_run_selection_stays_fixed(self):
        self.release("1.0.0", ["default", "optional", "unused"], defaults=["default"])
        bundles.install_defaults(self.store)
        bundles.install_bundle(self.store, "optional", operation_id="choose-optional")
        before = {name: self.store.current("skill", name) for name in ["default", "optional"]}
        old = self.store.read("skill", "default", "SKILL.md", run_id="old-run")
        self.release("1.1.0", ["default", "optional", "unused", "new"], defaults=["default", "new"])
        prepared = bundles.install_defaults(self.store)
        self.assertEqual({item["name"] for item in prepared}, {"default", "optional", "new"})
        for name in before:
            current = self.store.current("skill", name)
            self.assertNotEqual(current["revision"], before[name]["revision"])
            self.assertEqual(self.store.read("skill", name, "resource.txt")["text"], "Resource 1.1.0")
            self.assertEqual(self.store.installation_source(current), f"bundled:{name}@1.1.0")
        self.assertEqual(self.store.read("skill", "default", "SKILL.md", run_id="old-run")["text"], old["text"])
        self.assertIn("1.1.0", self.store.read("skill", "default", "SKILL.md", run_id="new-run")["text"])
        self.assertIsNone(self.store.current("skill", "unused"))
        operations = self.store.db.execute("SELECT COUNT(*) FROM operations").fetchone()[0]
        self.assertEqual(bundles.install_defaults(self.store), prepared)
        self.assertEqual(self.store.db.execute("SELECT COUNT(*) FROM operations").fetchone()[0], operations)

    def test_edits_checkpoints_untracked_files_and_removal_remain_owned(self):
        names = ["edited", "checkpoint", "adopted", "removed", "untracked", "missing"]
        self.release("1.0.0", names, defaults=names)
        bundles.install_defaults(self.store)
        (self.workspace / "System/skills/edited/SKILL.md").write_text("User draft")
        for name in ["checkpoint", "adopted"]:
            prior = self.store.current("skill", name)
            (self.workspace / f"System/skills/{name}/SKILL.md").write_text(f"User {name}")
            operation = self.store.checkpoint if name == "checkpoint" else self.store.adopt
            receipt = operation(kind="skill", name=name, operation_id=name, expected_revision=prior["revision"])
            self.assertIsNone(self.store.installation_source(receipt))
        removed = self.store.current("skill", "removed")
        self.store.uninstall(kind="skill", name="removed", operation_id="remove", expected_revision=removed["revision"])
        untracked = self.store.current("skill", "untracked")
        self.store.uninstall(kind="skill", name="untracked", operation_id="remove-untracked", expected_revision=untracked["revision"])
        path = self.workspace / "System/skills/untracked"
        path.mkdir()
        (path / "SKILL.md").write_text("A separately authored package")
        (self.workspace / "System/skills/missing/SKILL.md").unlink()
        before = {name: self.store.current("skill", name) for name in names}
        self.release("1.1.0", names, defaults=names)
        bundles.install_defaults(self.store)
        self.assertEqual({name: self.store.current("skill", name) for name in names}, before)
        self.assertEqual((self.workspace / "System/skills/edited/SKILL.md").read_text(), "User draft")
        self.assertEqual((path / "SKILL.md").read_text(), "A separately authored package")
        self.assertFalse((self.workspace / "System/skills/removed").exists())
        self.assertFalse((self.workspace / "System/skills/missing/SKILL.md").exists())

    def test_same_version_content_updates_and_interpreter_caches_are_ignored(self):
        self.release("1.0.0", ["default"], defaults=["default"])
        bundles.install_defaults(self.store)
        original = self.store.current("skill", "default")
        old = self.store.read("skill", "default", "resource.txt", run_id="old-run")
        source = self.shipped / "skills/default"
        (source / "__pycache__").mkdir()
        (source / "__pycache__/script.pyc").write_bytes(b"interpreter cache")
        (source / "script.pyo").write_bytes(b"another interpreter cache")
        bundles.install_defaults(self.store)
        self.assertEqual(self.store.current("skill", "default"), original)
        for content in ("Same-version fix", "Second same-version fix"):
            (source / "resource.txt").write_text(content)
            prepared = bundles.install_defaults(self.store)
            current = self.store.current("skill", "default")
            self.assertNotEqual(current["revision"], original["revision"])
            self.assertEqual(self.store.read("skill", "default", "resource.txt")["text"], content)
            operation = self.store.installation_operation(current)
            self.assertIn(current["digest"], operation["operation_id"])
            self.assertEqual(operation["request"]["source"], "bundled:default@1.0.0")
            self.assertEqual(bundles.install_defaults(self.store), prepared)
            original = current
        self.assertEqual(self.store.read("skill", "default", "resource.txt", run_id="old-run")["text"], old["text"])
        self.assertEqual(self.store.read("skill", "default", "resource.txt", run_id="new-run")["text"], content)
        self.assertFalse((self.workspace / "System/skills/default/__pycache__").exists())

    def test_activation_lineage_survives_multiple_preparations_without_gateway(self):
        self.release("1.0.0", ["default", "optional"], defaults=["default"])
        bundles.install_defaults(self.store)
        bundles.install_bundle(self.store, "optional", operation_id="choose")
        old = {name: self.store.current("skill", name)["revision"] for name in ["default", "optional"]}
        self.release("1.1.0", ["default", "optional"], defaults=["default"])
        bundles.install_defaults(self.store)
        middle = {name: self.store.current("skill", name)["revision"] for name in old}
        self.release("1.2.0", ["default", "optional"], defaults=["default"])
        prepared = bundles.install_defaults(self.store)
        with closing(ExtensionStore(self.workspace / STORE_PATH, working_root=self.workspace)) as reopened:
            self.assertEqual(bundles.install_defaults(reopened), prepared)
        for item in prepared:
            self.assertEqual(item["activation_revisions"], [item["revision"], middle[item["name"]], old[item["name"]]])
            self.assertEqual(item["activate_default"], item["name"] == "default")


if __name__ == "__main__":
    unittest.main()
