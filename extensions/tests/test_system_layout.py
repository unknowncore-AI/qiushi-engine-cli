"""Workspace upgrades keep edits, selected packages and external laboratories."""
from contextlib import closing, redirect_stdout
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from aros_extensions import ExtensionStore, PackageConflict, migrate_workspace_store
from aros_extensions import layout
from aros_extensions.__main__ import main
from aros_extensions.bundles import install_defaults


class SystemPackageLayout(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.workspace = self.root / "Research"
        self.workspace.mkdir()

    def source(self, name, kind="plugin", **fields):
        root = self.root / ("source-" + name)
        root.mkdir()
        if kind == "skill":
            (root / "SKILL.md").write_text("Original method")
        else:
            (root / ("plugin.json" if kind == "plugin" else "manifest.json")).write_text(
                json.dumps({"name": name, **fields}))
        return root

    def legacy(self, kind, name, source, *, store_relative=False):
        root = self.workspace / "Extensions"
        with closing(ExtensionStore(root, working_root=self.workspace)) as store:
            base = root if store_relative else self.workspace
            path = base / {"skill": "Skills", "mcp": "MCP", "plugin": "Plugins"}[kind] / name
            path.parent.mkdir(parents=True, exist_ok=True)
            with patch.object(store, "working_path", return_value=path):
                receipt = store.install(source, kind=kind, name=name, operation_id="install-" + name)
            if store_relative:
                receipt.pop("working_copy_base", None)
                receipt["path"] = path.relative_to(root).as_posix()
                encoded = json.dumps(receipt)
                store.db.execute("UPDATE installed SET receipt=? WHERE kind=? AND name=?", (encoded, kind, name))
                store.db.execute("UPDATE history SET receipt=? WHERE kind=? AND name=?", (encoded, kind, name))
                store.db.execute("UPDATE operations SET result=? WHERE operation_id=?", (encoded, "install-" + name))
                store.db.commit()
            return receipt, path

    def test_fresh_packages_use_system_without_legacy_aliases_or_component_copies(self):
        root = self.workspace / layout.STORE_PATH
        with closing(ExtensionStore(root, working_root=self.workspace)) as store:
            for kind, name, target in (("skill", "method", "skills"), ("mcp", "server", "mcp"),
                                       ("plugin", "tools", "plugins"), ("plugin", "lab", "env")):
                source = self.source(name, kind, **({"environment": {}} if name == "lab" else {}))
                receipt = store.install(source, kind=kind, name=name, operation_id=name)
                self.assertEqual(receipt["path"], f"System/{target}/{name}")
                self.assertEqual(receipt["working_copy_base"], "workspace")
            self.assertEqual([x["ref"]["name"] for x in store.discover(environment=True)["items"]], ["lab"])
        migrate_workspace_store(self.workspace)
        migrate_workspace_store(self.workspace)
        self.assertFalse(any((self.workspace / name).exists() for name in ("Skills", "MCP", "Plugins", "Extensions")))

    def test_old_workspace_and_store_packages_preserve_edits_versions_and_command_replay(self):
        for store_relative in (False, True):
            with self.subTest(store_relative=store_relative):
                self.workspace = self.root / ("Store research" if store_relative else "Workspace research")
                self.workspace.mkdir()
                name = "stored" if store_relative else "method"
                source = self.source(name, "skill")
                receipt, working = self.legacy("skill", name, source, store_relative=store_relative)
                (working / "SKILL.md").write_text("Human correction")
                with closing(ExtensionStore(self.workspace / "Extensions", working_root=self.workspace)) as store:
                    selected = store.read("skill", name, "SKILL.md", run_id="active-" + name)
                target = migrate_workspace_store(self.workspace)
                with closing(ExtensionStore(target, working_root=self.workspace)) as store:
                    current = store.current("skill", name)
                    self.assertEqual(current["revision"], receipt["revision"])
                    self.assertEqual(current["path"], f"System/skills/{name}")
                    self.assertEqual(store.read("skill", name, "SKILL.md")["text"], "Human correction")
                    self.assertEqual(store.read("skill", name, "SKILL.md", revision=receipt["revision"])["text"], "Original method")
                    self.assertEqual(store.read("skill", name, "SKILL.md", run_id="active-" + name)["ref"], selected["ref"])
                    replay = store.install(source, kind="skill", name=name, operation_id="install-" + name)
                    self.assertEqual(replay["revision"], receipt["revision"])
                    self.assertEqual(replay["path"], current["path"])
                    with self.assertRaisesRegex(PackageConflict, "user changes"):
                        store.install(source, kind="skill", name=name, operation_id="update-" + name,
                                      expected_revision=receipt["revision"])
                self.assertEqual((working / "SKILL.md").read_text(), "Human correction")

    def test_environment_moves_as_one_package_and_keeps_external_references(self):
        external = self.root / "external laboratory"
        external.mkdir()
        (external / "measurements.csv").write_text("x,y\n1,2\n")
        source = self.source("lab", environment={"resources": [{"kind": "data", "path": str(external)}]},
                             mcpServers={"lab": {"command": "/opt/lab/python", "args": ["${PACKAGE_ROOT}/server.py"]}},
                             skills=["skills/method"])
        (source / "skills/method").mkdir(parents=True)
        (source / "skills/method/SKILL.md").write_text("Read the laboratory's measurements")
        (source / "server.py").write_text("# original implementation")
        before = (source / "plugin.json").read_bytes()
        receipt, old = self.legacy("plugin", "lab", source)
        target = migrate_workspace_store(self.workspace)
        with closing(ExtensionStore(target, working_root=self.workspace)) as store:
            current = store.current("plugin", "lab")
            self.assertEqual(current["path"], "System/env/lab")
            self.assertEqual(current["revision"], receipt["revision"])
            self.assertEqual(store.read("plugin", "lab", "plugin.json")["data_base64"],
                             store.read("plugin", "lab", "plugin.json", revision=receipt["revision"])["data_base64"])
            self.assertEqual(store.catalog(kind="skill")["items"][0]["package_path"], "System/env/lab")
        self.assertEqual((old / "plugin.json").read_bytes(), before)
        self.assertEqual((external / "measurements.csv").read_text(), "x,y\n1,2\n")
        self.assertFalse((self.workspace / "System/skills/method").exists())
        record = json.loads((target / ".workspace-layout-v2").read_text())
        alias = next(item for item in record["packages"] if item["from"] == "Plugins/lab")
        self.assertEqual(alias["to"], "System/env/lab")
        self.assertTrue((self.workspace / "System/plugins/lab").samefile(self.workspace / "System/env/lab"))

    def test_interrupted_rename_repairs_alias_and_installed_location(self):
        source = self.source("method", "skill")
        receipt, old = self.legacy("skill", "method", source)
        make_alias = layout._directory_alias
        def interrupt(link, target, **kwargs):
            if link == self.workspace / "Skills":
                raise OSError("interrupted after moving files")
            make_alias(link, target, **kwargs)
        with patch.object(layout, "_directory_alias", side_effect=interrupt):
            with self.assertRaisesRegex(OSError, "interrupted"):
                migrate_workspace_store(self.workspace)
        self.assertFalse(old.exists())
        root = migrate_workspace_store(self.workspace)
        with closing(ExtensionStore(root, working_root=self.workspace)) as store:
            self.assertEqual(store.current("skill", "method")["path"], "System/skills/method")
            self.assertEqual(store.current("skill", "method")["revision"], receipt["revision"])
        self.assertEqual((old / "SKILL.md").read_text(), "Original method")

    def test_conflicting_packages_are_preserved_in_both_trees(self):
        source = self.source("method", "skill")
        _, old = self.legacy("skill", "method", source)
        other = self.workspace / "System/skills/method"
        other.mkdir()
        (other / "SKILL.md").write_text("Different package")
        with self.assertRaisesRegex(PackageConflict, "neither was overwritten"):
            migrate_workspace_store(self.workspace)
        self.assertEqual((old / "SKILL.md").read_text(), "Original method")
        self.assertEqual((other / "SKILL.md").read_text(), "Different package")

    def test_pending_install_finishes_before_working_locations_change(self):
        source = self.source("method", "skill")
        old = self.workspace / "Skills/method"
        old.parent.mkdir()
        with closing(ExtensionStore(self.workspace / "Extensions", working_root=self.workspace)) as store:
            with patch.object(store, "working_path", return_value=old), patch.object(
                    store, "_finish", side_effect=OSError("interrupted install")):
                with self.assertRaisesRegex(OSError, "interrupted install"):
                    store.install(source, kind="skill", name="method", operation_id="pending")
        root = migrate_workspace_store(self.workspace)
        with closing(ExtensionStore(root, working_root=self.workspace)) as store:
            receipt = store.current("skill", "method")
            self.assertEqual(receipt["path"], "System/skills/method")
            self.assertEqual(store.install(source, kind="skill", name="method", operation_id="pending")["revision"],
                             receipt["revision"])
            self.assertEqual(store.db.execute("SELECT COUNT(*) FROM operations WHERE pending IS NOT NULL").fetchone()[0], 0)

    def test_deferred_aliases_resume_original_moves_and_publish_only_observed_links(self):
        source = self.source("lab", environment={})
        installed, original = self.legacy("plugin", "lab", source, store_relative=True)
        (original / "notes.txt").write_text("Human research notes", encoding="utf-8")
        with closing(ExtensionStore(self.workspace / "Extensions", working_root=self.workspace)) as store:
            selected = store.read("plugin", "lab", "plugin.json", run_id="active")
        output = io.StringIO()
        with patch("sys.argv", ["aros_extensions", "migrate-workspace", "--workspace", str(self.workspace),
                                "--defer-aliases"]), redirect_stdout(output):
            self.assertEqual(main(), 0)
        response = json.loads(output.getvalue())
        self.assertEqual(response["store_root"], "System/state/extensions")
        aliases = response["directory_aliases"]
        target = self.workspace / response["store_root"]
        self.assertEqual(len(aliases), 3)
        self.assertEqual({item["from"] for item in aliases},
                         {"Extensions", "System/state/extensions/Plugins", "System/plugins/lab"})
        record = json.loads((target / layout._RECEIPT).read_text())
        self.assertNotIn("alias_target", record)
        self.assertTrue(all("alias_target" not in move for move in record["packages"]))
        self.assertEqual((self.workspace / "System/env/lab/notes.txt").read_text(), "Human research notes")
        first, *remaining = aliases
        layout._directory_alias(self.workspace / first["from"], self.workspace / first["to"])
        resumed = []
        migrate_workspace_store(self.workspace, directory_aliases=resumed)
        self.assertEqual(resumed, remaining)
        for alias in resumed:
            layout._directory_alias(self.workspace / alias["from"], self.workspace / alias["to"])
        finished = []
        migrate_workspace_store(self.workspace, directory_aliases=finished)
        self.assertEqual(finished, [])
        record = json.loads((target / layout._RECEIPT).read_text())
        self.assertIn("alias_target", record)
        self.assertTrue(all("alias_target" in move for move in record["packages"]))
        self.assertTrue(any(move["from"] == "System/state/extensions/Plugins/lab" and move["to"] == "System/env/lab"
                            for move in record["packages"]))
        with closing(ExtensionStore(target, working_root=self.workspace)) as store:
            self.assertEqual(store.current("plugin", "lab")["revision"], installed["revision"])
            self.assertEqual(store.read("plugin", "lab", "plugin.json", run_id="active")["ref"], selected["ref"])
        self.assertEqual((original / "notes.txt").read_text(), "Human research notes")
        for alias in reversed(aliases):
            path = self.workspace / alias["from"]
            layout._remove_alias(path, path.lstat())
        repair = []
        migrate_workspace_store(self.workspace, directory_aliases=repair)
        self.assertEqual(repair, aliases)
        for alias in repair:
            layout._directory_alias(self.workspace / alias["from"], self.workspace / alias["to"])
        finished = []
        migrate_workspace_store(self.workspace, directory_aliases=finished)
        self.assertEqual(finished, [])
        self.assertEqual((original / "notes.txt").read_text(), "Human research notes")
        child = self.workspace / "System/plugins/lab"
        layout._remove_alias(child, child.lstat())
        repair = []
        migrate_workspace_store(self.workspace, directory_aliases=repair)
        self.assertEqual(repair, [{"from": "System/plugins/lab", "to": "System/env/lab"}])
        layout._directory_alias(child, self.workspace / "System/env/lab")
        finished = []
        migrate_workspace_store(self.workspace, directory_aliases=finished)
        self.assertEqual(finished, [])
        self.assertEqual((original / "notes.txt").read_text(), "Human research notes")

    def test_workspace_move_repairs_recorded_absolute_aliases_and_keeps_replacements(self):
        source = self.source("lab", environment={})
        receipt, _ = self.legacy("plugin", "lab", source)
        root = migrate_workspace_store(self.workspace)
        marker = root / ".workspace-layout-v2"
        record = json.loads(marker.read_text())
        for name, destination in (("Plugins", "System/plugins"), ("System/plugins/lab", "System/env/lab")):
            alias = self.workspace / name
            layout._remove_alias(alias, alias.lstat())
            if layout.os.name == "nt":
                layout._directory_alias(alias, self.workspace / destination)
            else:
                alias.symlink_to(self.workspace / destination, target_is_directory=True)
            for item in record["packages"]:
                if item["from"] == name or (name == "System/plugins/lab" and item["from"] == "Plugins/lab"):
                    item["alias_target"] = layout.os.readlink(alias)
        marker.write_text(json.dumps(record))
        moved = self.root / "Moved research"
        self.workspace.rename(moved)
        root = migrate_workspace_store(moved)
        with closing(ExtensionStore(root, working_root=moved)) as store:
            self.assertEqual(store.current("plugin", "lab")["revision"], receipt["revision"])
            self.assertEqual(store.read("plugin", "lab", "plugin.json")["text"], '{"name": "lab", "environment": {}}')
        self.assertTrue((moved / "Plugins/lab").samefile(moved / "System/env/lab"))
        alias = moved / "System/plugins/lab"
        layout._remove_alias(alias, alias.lstat())
        other = self.root / "Other lab"
        other.mkdir()
        layout._directory_alias(alias, other)
        with self.assertRaisesRegex(PackageConflict, "was preserved"):
            migrate_workspace_store(moved)
        self.assertTrue(alias.samefile(other))

    def test_environment_update_stays_in_place_and_does_not_copy_external_data(self):
        source = self.source("lab", environment={"resources": [{"kind": "data", "path": "/srv/existing/data"}]})
        root = self.workspace / layout.STORE_PATH
        with closing(ExtensionStore(root, working_root=self.workspace)) as store:
            first = store.install(source, kind="plugin", name="lab", operation_id="first")
            (source / "method.md").write_text("Improved research method")
            updated = store.install(source, kind="plugin", name="lab", operation_id="update",
                                    expected_revision=first["revision"])
            self.assertEqual(updated["path"], "System/env/lab")
            self.assertEqual(store.read("plugin", "lab", "method.md")["text"], "Improved research method")
            self.assertEqual(json.loads(store.read("plugin", "lab", "plugin.json")["text"])["environment"],
                             {"resources": [{"kind": "data", "path": "/srv/existing/data"}]})
        self.assertFalse((self.workspace / "Plugins").exists())

    def test_defaults_do_not_recreate_an_unregistered_old_method(self):
        old = self.workspace / "Skills/research-communication"
        old.mkdir(parents=True)
        (old / "SKILL.md").write_text("User-owned method")
        with closing(ExtensionStore(self.workspace / layout.STORE_PATH, working_root=self.workspace)) as store:
            install_defaults(store)
        self.assertEqual((old / "SKILL.md").read_text(), "User-owned method")
        self.assertFalse((self.workspace / "System/skills/research-communication").exists())

    def test_removed_environment_is_not_restored_or_a_startup_blocker(self):
        source = self.source("lab", environment={})
        receipt, _ = self.legacy("plugin", "lab", source)
        root = migrate_workspace_store(self.workspace)
        with closing(ExtensionStore(root, working_root=self.workspace)) as store:
            selected = store.read("plugin", "lab", "plugin.json", run_id="old-run")
            store.uninstall(kind="plugin", name="lab", operation_id="remove", expected_revision=receipt["revision"])
        migrate_workspace_store(self.workspace)
        with closing(ExtensionStore(root, working_root=self.workspace)) as store:
            self.assertIsNone(store.current("plugin", "lab"))
            self.assertEqual(store.read("plugin", "lab", "plugin.json", run_id="old-run")["text"], selected["text"])
        self.assertFalse((self.workspace / "System/env/lab").exists())

    def test_receipt_cannot_relocate_content_outside_its_known_package_roots(self):
        source = self.source("method", "skill")
        self.legacy("skill", "method", source)
        target = migrate_workspace_store(self.workspace)
        marker = target / ".workspace-layout-v2"
        saved = json.loads(marker.read_text())
        outside = self.root / "Outside"
        outside.mkdir()
        (outside / "keep.txt").write_text("Unrelated data")
        for move in ({"from": str(outside), "to": "System/skills"},
                     {"from": "Skills", "to": "../Outside"},
                     {"from": "Sessions", "to": "System/env"}, {}):
            with self.subTest(move=move):
                marker.write_text(json.dumps({**saved, "packages": [move]}))
                with self.assertRaisesRegex(PackageConflict, "unknown package relocation"):
                    migrate_workspace_store(self.workspace)
                self.assertEqual((outside / "keep.txt").read_text(), "Unrelated data")
                self.assertEqual((self.workspace / "System/skills/method/SKILL.md").read_text(), "Original method")
        marker.write_text(json.dumps(saved))
        self.assertEqual(migrate_workspace_store(self.workspace), target)

    @unittest.skipUnless(layout.os.name == "posix", "directory-relative file operations")
    def test_external_lock_and_metadata_aliases_are_not_opened(self):
        state = self.workspace / "System/state"
        state.mkdir(parents=True)
        outside = self.root / "outside.txt"
        outside.write_text("Do not open as migration state")
        lock = state / "extension-layout.lock"
        lock.symlink_to(outside)
        with self.assertRaises(OSError):
            migrate_workspace_store(self.workspace)
        self.assertEqual(outside.read_text(), "Do not open as migration state")
        lock.unlink()
        target = migrate_workspace_store(self.workspace)
        marker = target / ".workspace-layout-v2"
        marker.unlink(missing_ok=True)
        marker.symlink_to(outside)
        with self.assertRaises(OSError):
            migrate_workspace_store(self.workspace)
        self.assertEqual(outside.read_text(), "Do not open as migration state")

    @unittest.skipUnless(layout.os.name == "posix", "directory-relative file operations")
    def test_receipt_write_keeps_its_opened_parent_after_directory_replacement(self):
        target = migrate_workspace_store(self.workspace)
        outside = self.root / "Outside"
        outside.mkdir()
        (outside / ".workspace-layout-v2").write_text("Unrelated data")
        retained = target.with_name("retained-extensions")
        dump = layout.json.dump

        def replace_parent(value, stream, **kwargs):
            target.rename(retained)
            target.symlink_to(outside, target_is_directory=True)
            return dump(value, stream, **kwargs)

        record = {"from": "Extensions", "to": layout.STORE_PATH}
        with patch.object(layout.json, "dump", side_effect=replace_parent):
            layout._write_receipt(target / ".workspace-layout-v2", record)
        self.assertEqual(json.loads((retained / ".workspace-layout-v2").read_text()), record)
        self.assertEqual((outside / ".workspace-layout-v2").read_text(), "Unrelated data")

    @unittest.skipUnless(layout.os.name == "posix", "directory-relative file operations")
    def test_external_manifest_does_not_classify_or_move_an_unregistered_package(self):
        package = self.workspace / "System/plugins/local-method"
        package.mkdir(parents=True)
        external = self.root / "other-lab.json"
        external.write_text(json.dumps({"name": "Other lab", "environment": {}}))
        (package / "plugin.json").symlink_to(external)
        migrate_workspace_store(self.workspace)
        self.assertTrue(package.is_dir())
        self.assertTrue((package / "plugin.json").is_symlink())
        self.assertFalse((self.workspace / "System/env/local-method").exists())
        self.assertEqual(json.loads(external.read_text())["name"], "Other lab")

    def test_package_relocation_keeps_its_destination_directory(self):
        source = self.workspace / "Skills/method"
        source.mkdir(parents=True)
        (source / "SKILL.md").write_text("Owned research method")
        destination = self.workspace / "System/skills"
        destination.mkdir(parents=True)
        outside = self.root / "Outside"
        outside.mkdir()
        retained = destination.with_name("retained-skills")
        replace = layout.os.replace
        replacement_blocked = False

        def replace_parent(source, target, **kwargs):
            nonlocal replacement_blocked
            try:
                destination.rename(retained)
            except PermissionError:
                replacement_blocked = True
            else:
                layout._directory_alias(destination, outside)
            return replace(source, target, **kwargs)

        with patch.object(layout.os, "replace", side_effect=replace_parent):
            layout._relocate(self.workspace, source, destination / "method")
        final = destination if replacement_blocked else retained
        self.assertEqual((final / "method/SKILL.md").read_text(), "Owned research method")
        self.assertEqual(list(outside.iterdir()), [])

    def test_legacy_migration_without_directory_relative_python_operations(self):
        source = self.source("method", "skill")
        receipt, old = self.legacy("skill", "method", source)
        (old / "SKILL.md").write_text("Retain the working edit")
        with patch.object(layout.os, "supports_dir_fd", set()):
            target = migrate_workspace_store(self.workspace)
            self.assertEqual(migrate_workspace_store(self.workspace), target)
        with closing(ExtensionStore(target, working_root=self.workspace)) as store:
            self.assertEqual(store.current("skill", "method")["revision"], receipt["revision"])
        self.assertEqual((old / "SKILL.md").read_text(), "Retain the working edit")
        self.assertEqual(list(target.glob(".workspace-layout-v2.*")), [])


if __name__ == "__main__":
    unittest.main()
