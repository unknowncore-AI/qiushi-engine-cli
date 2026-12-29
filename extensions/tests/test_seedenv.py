import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from aros_extensions import ExtensionStore, PackageError
from aros_extensions.research_software import configuration_defaults
from aros_extensions.sources import ExtensionSources, SourceCacheMiss


class SeedEnvTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        (self.root / "Research").mkdir()
        self.store = ExtensionStore(self.root / "Research/System/state/extensions", working_root=self.root / "Research")
        self.addCleanup(self.store.close)
        self.sources = ExtensionSources(self.store)
        self.revisions = {}
        self.head = "a" * 40
        self.repository(self.head, "0.1.0")
        self.snapshots = self.enterContext(patch("aros_extensions.source_repositories.RepositoryCache.snapshot",
                                                 autospec=True, side_effect=self.snapshot))
        self.metadata = self.enterContext(patch("aros_extensions.source_catalog.RepositoryCatalog.files",
                                                autospec=True, side_effect=self.files))
        self.enterContext(patch("aros_extensions.sources._fetch_json", side_effect=AssertionError("SeedEnv needs no release API")))

    def repository(self, revision, version):
        root = self.root / revision
        source = root / "src/seedenv"
        source.mkdir(parents=True)
        (source / "__init__.py").write_text("")
        (source / "hosts.py").write_text(
            "from pathlib import Path\nimport shutil\n"
            "def export_plugin(output):\n"
            "    shutil.copytree(Path(__file__).parents[2] / 'export', output)\n", encoding="utf-8")
        (root / "pyproject.toml").write_text(f'[project]\nname = "seedenv"\nversion = "{version}"\n')
        (root / "LICENSE").write_text("SeedEnv fixture license\n")
        exported = root / "export"
        (exported / "seedenv/data/writing/templates").mkdir(parents=True)
        (exported / "seedenv/__init__.py").write_text("")
        (exported / "seedenv/data/writing/templates/report.tex").write_text("\\documentclass{article}\n")
        (exported / "seedenv/data/catalog.json").write_text('{"modules": []}\n')
        (exported / "server.py").write_text(f'VERSION = "{version}"\n')
        (exported / "skills/seedenv").mkdir(parents=True)
        (exported / "skills/seedenv/SKILL.md").write_text(
            "---\nname: seedenv\ndescription: Prepare selected research tools\n---\nReuse existing tools.\n")
        (exported / "plugin.json").write_text(json.dumps({
            "name": "seedenv", "version": version, "skills": ["skills/seedenv"], "environment": {"resources": []},
            "mcpServers": {"seedenv": {"transport": "stdio", "command": "${RESEARCH_PYTHON}",
                "args": ["-B", "${PACKAGE_ROOT}/server.py"], "protocol_version": "2025-11-25"}},
        }))
        self.revisions[revision] = root

    def snapshot(self, cache, locator, *, refresh=False):
        self.assertEqual(locator["repository"], "https://github.com/EnvFoundry/SeedEnv")
        revision = self.head if locator["ref"] == "main" else locator["ref"]
        return {"repository": locator["repository"], "revision": revision, "root": self.revisions[revision], "path": ""}

    def files(self, catalog, locator, paths, *, refresh=False):
        source = self.snapshot(catalog.cache, locator)
        root = source.pop("root")
        return {**source, "files": {path: (root / path).read_bytes() for path in paths if (root / path).is_file()}}

    def card(self):
        return self.sources.search(kind="plugin", source_id="seedenv")["items"][0]

    def select(self):
        return self.sources.inspect(entry_id=self.card()["entry_id"])

    def test_official_cards_are_metadata_only_and_custom_sources_survive(self):
        self.sources.add("https://github.com/example/research-tools", label="Our methods")
        before = self.sources.list()
        items = self.sources.search(kind="plugin", environment=True)["items"]
        self.assertEqual([item["name"] for item in items], ["seedenv", "hss-research", "iop-lab", "optics-photonics"])
        self.assertEqual({item["publisher"] for item in items}, {"EnvFoundry"})
        self.snapshots.assert_not_called()
        self.metadata.assert_not_called()
        self.assertEqual(ExtensionSources(self.store).list(), before)
        selected = self.select()
        self.assertEqual(selected["components"], ["mcp", "skill"])
        self.assertEqual(selected["entry"]["version"], "0.1.0")
        self.assertFalse((self.store.working_root / "System/software/seedenv").exists())
        self.assertEqual(self.store.discover(kind="plugin")["items"], [])

    def test_install_keeps_inspected_source_when_main_advances(self):
        selected = self.select()["entry"]
        self.head = "b" * 40
        self.repository(self.head, "0.2.0")
        receipt = self.sources.install(selected["entry_id"], "install")
        self.assertEqual(receipt["path"], "System/env/seedenv")
        target = self.store.working_root / receipt["path"]
        manifest = json.loads((target / "plugin.json").read_text())
        self.assertEqual(manifest["version"], "0.1.0")
        server = manifest["mcpServers"]["seedenv"]
        self.assertEqual(server["command"], "${RESEARCH_PYTHON}")
        self.assertEqual(server["env"]["SEEDENV_HOME"], "${WORKSPACE_ROOT}/System/software/seedenv")
        self.assertEqual(manifest["environment"]["resources"], [
            {"kind": "data", "path": "workspace:///System/software/seedenv"}])
        self.assertTrue((target / "seedenv/data/writing/templates/report.tex").is_file())
        self.assertTrue((target / "skills/seedenv/SKILL.md").is_file())
        self.assertEqual((target / "LICENSE").read_text(), "SeedEnv fixture license\n")
        self.assertFalse((self.store.working_root / "System/software/seedenv").exists())
        with patch("aros_extensions.research_software.export_seedenv", side_effect=AssertionError("operation already completed")):
            self.assertEqual(self.sources.install(selected["entry_id"], "install"), receipt)
        self.assertEqual(self.select()["entry"]["version"], "0.2.0")
        refreshed = self.sources.inspect(entry_id=selected["entry_id"])
        self.assertEqual(refreshed["entry"]["version"], "0.2.0")
        self.assertEqual(refreshed["entry"]["installed"]["package_path"], "System/env/seedenv")
        self.assertEqual(self.sources.install(selected["entry_id"], "install"), receipt)

    def test_reopen_follows_branch_without_refreshing_lists_or_replacing_selections(self):
        original = self.select()["entry"]
        cached = ExtensionSources(self.store, cache_only=True)
        self.metadata.reset_mock()
        card = cached.search(kind="plugin", source_id="seedenv")["items"][0]
        self.assertEqual(card, original)
        with self.assertRaises(SourceCacheMiss):
            cached.inspect(entry_id=card["entry_id"])
        self.metadata.assert_not_called()
        self.head = "b" * 40
        self.repository(self.head, "0.2.0")
        current = self.select()["entry"]
        self.assertEqual(current["version"], "0.2.0")
        self.assertNotEqual(current["entry_id"], original["entry_id"])
        self.snapshots.assert_not_called()
        receipt = self.sources.install(original["entry_id"], "earlier")
        manifest = self.store.working_root / receipt["path"] / "plugin.json"
        self.assertEqual(json.loads(manifest.read_text())["version"], "0.1.0")

        def offline(catalog, locator, paths, *, refresh=False):
            if refresh:
                raise TimeoutError()
            return self.files(catalog, locator, paths)

        self.metadata.side_effect = offline
        self.assertEqual(self.select()["entry"]["version"], "0.2.0")

    def test_update_and_remove_preserve_software_home_and_installed_alias(self):
        home = self.store.working_root / "System/software/my-science"
        home.mkdir(parents=True)
        (home / "result.csv").write_text("value\n42\n")
        selected = self.select()["entry"]
        first = self.sources.install(selected["entry_id"], "install", name="lab-tools",
                                     configuration={"data_home": "System/software/my-science"})
        pinned_root = self.store._package("plugin", "lab-tools", first["revision"])[1]
        manifest = json.loads((pinned_root / "plugin.json").read_text())
        self.assertEqual(manifest["mcpServers"]["seedenv"]["env"]["SEEDENV_HOME"],
                         "${WORKSPACE_ROOT}/System/software/my-science")
        self.assertEqual(manifest["environment"]["resources"],
                         [{"kind": "data", "path": "workspace:///System/software/my-science"}])
        old_server = (pinned_root / "server.py").read_bytes()
        self.head = "b" * 40
        self.repository(self.head, "0.2.0")
        installed = self.sources.search(kind="plugin", source_id="installed")["items"][0]
        detail = self.sources.inspect(entry_id=installed["entry_id"])
        self.assertEqual(detail["requirements"][0]["default"], "${WORKSPACE_ROOT}/System/software/my-science")
        updated = self.sources.install(detail["entry"]["entry_id"], "update", expected_revision=first["revision"])
        self.assertEqual(updated["name"], "lab-tools")
        self.assertNotEqual(updated["revision"], first["revision"])
        self.assertEqual(configuration_defaults(self.store, {"software": "seedenv"}, self.store._view(updated, None)),
                         {"data_home": "${WORKSPACE_ROOT}/System/software/my-science"})
        self.assertEqual((pinned_root / "server.py").read_bytes(), old_server)
        self.assertEqual((home / "result.csv").read_text(), "value\n42\n")
        self.store.uninstall(kind="plugin", name="lab-tools", operation_id="remove", expected_revision=updated["revision"])
        self.assertEqual((home / "result.csv").read_text(), "value\n42\n")

    def test_export_failure_does_not_publish_an_installation(self):
        (self.revisions[self.head] / "src/seedenv/hosts.py").write_text(
            'def export_plugin(output):\n    raise RuntimeError("fixture export failed")\n')
        selected = self.select()["entry"]
        with self.assertRaisesRegex(PackageError, "fixture export failed"):
            self.sources.install(selected["entry_id"], "failed")
        self.assertIsNone(self.store.current("plugin", "seedenv"))
        self.assertFalse((self.store.working_root / "System/software/seedenv").exists())


if __name__ == "__main__":
    unittest.main()
