"""Research environments keep package lifecycle and exact resource identities."""
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from aros_extensions import ExtensionStore, PackageError
from aros_extensions.research_environments import installed_metadata
from aros_extensions.research_software import install
from aros_extensions.source_packages import materialize, package_info
from aros_extensions.sources import ExtensionSources


class ResearchEnvironmentTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.workspace = self.root / "Research"
        self.workspace.mkdir()
        self.store = ExtensionStore(self.workspace / "System/state/extensions", working_root=self.workspace)
        self.addCleanup(self.store.close)
        self.sources = ExtensionSources(self.store)

    def package(self, name, **fields):
        root = self.root / ("source-" + name)
        (root / "skills/research").mkdir(parents=True)
        (root / "skills/research/SKILL.md").write_text("---\nname: research\ndescription: Research method\n---\nUse exact resources.\n")
        manifest = {"name": name, "skills": ["skills/research"], **fields}
        (root / "plugin.json").write_text(json.dumps(manifest))
        self.store.install(root, kind="plugin", name=name, operation_id="install-" + name)
        return root

    def test_undeclared_skills_are_listed_by_their_own_names(self):
        root = self.package("hss-research")
        result = installed_metadata({"environment": {}}, root, software="hss-research", workspace_root=self.workspace)
        skills = [item for item in result["environment"]["resources"] if item["kind"] == "skills"]
        self.assertEqual([(item["title"], "description" in item) for item in skills], [("research", False)])

    def composition(self):
        return {
            "execution_environments": [{"id": "photonics", "version": "2", "backend_id": "laboratory"}],
            "resources": [
                {"kind": "knowledge", "title": "Methods", "ref": {
                    "origin": "universe", "object_id": "methods", "version_id": "version-2"},
                 "scope": {"user_id": "owner", "workspace_id": "lab", "project_id": "optics"}},
                {"kind": "data", "path": "workspace:///Knowledge/data/measurements"},
            ],
        }

    def test_generic_environment_pages_are_filtered_before_offset(self):
        self.package("a-plugin")
        root = self.package("b-environment", environment=self.composition(), display_name="Research laboratory")
        self.package("c-plugin")
        self.package("d-environment", environment={})
        original = (root / "plugin.json").read_bytes()
        first = self.store.discover(kind="plugin", environment=True, limit=1)
        second = self.store.discover(kind="plugin", environment=True, offset=first["next_offset"], limit=1)
        self.assertEqual(first["items"][0]["ref"]["name"], "b-environment")
        self.assertEqual(second["items"][0]["ref"]["name"], "d-environment")
        self.assertIsNone(second["next_offset"])
        self.assertEqual(first["items"][0]["environment"], self.composition())
        self.assertEqual([item["ref"]["name"] for item in self.store.discover(kind="plugin", environment=False)["items"]],
                         ["a-plugin", "c-plugin"])
        self.assertEqual([item["ref"]["name"] for item in self.store.catalog(kind="plugin", environment=True, offset=1)["items"]],
                         ["d-environment"])
        skills = self.store.catalog(kind="skill", environment=True)["items"]
        self.assertEqual([item["ref"]["name"] for item in skills], ["b-environment", "d-environment"])
        self.assertEqual(skills[0]["package_display_name"], "Research laboratory")
        self.assertEqual(skills[0]["environment"], self.composition())
        self.assertEqual(skills[1]["environment"], second["items"][0]["environment"])
        self.assertEqual((root / "plugin.json").read_bytes(), original)
        self.assertFalse((self.workspace / "Knowledge/data/measurements").exists())

    def test_package_resources_follow_installed_location_and_preserve_authored_titles(self):
        contents = {"presentation": {"zh-CN": {"summary": "研究说明"}}, "resources": [
            {"kind": "guidance", "package_path": "skills/research/SKILL.md", "titles": {"zh-CN": "使用方法"}},
            {"kind": "guidance", "package_path": "../outside.md"},
            {"kind": "guidance", "package_path": "absent.md"},
        ]}
        self.package("my-environment", environment=contents)
        item = self.store.catalog(kind="plugin", environment=True)["items"][0]
        actual = item["environment"]
        self.assertEqual(actual["presentation"], contents["presentation"])
        resource = actual["resources"][0]
        self.assertEqual(resource["kind"], "guidance")
        self.assertEqual(resource["titles"]["zh-CN"], "使用方法")
        self.assertEqual(resource["path"], "workspace:///System/env/my-environment/skills/research/SKILL.md")
        self.assertNotIn("path", actual["resources"][1])
        self.assertNotIn("path", actual["resources"][2])
        self.assertNotIn("path", contents["resources"][0])

    def test_source_search_and_inspection_preserve_exact_composition(self):
        self.package("a-plugin")
        root = self.package("b-environment", environment=self.composition())
        self.package("c-plugin")
        self.package("d-environment", environment={})
        first = self.sources.search(kind="plugin", source_id="installed", environment=True, limit=1)
        second = self.sources.search(kind="plugin", source_id="installed", environment=True, cursor=first["next_cursor"], limit=1)
        self.assertEqual([first["items"][0]["name"], second["items"][0]["name"]], ["b-environment", "d-environment"])
        self.assertNotIn("next_cursor", second)
        with self.assertRaisesRegex(PackageError, "cursor"):
            self.sources.search(kind="plugin", source_id="installed", environment=False, cursor=first["next_cursor"])
        detail = self.sources.inspect(entry_id=first["items"][0]["entry_id"])
        self.assertEqual(detail["environment"], self.composition())
        self.assertEqual(detail["entry"]["environment"], self.composition())
        self.assertEqual(package_info(root)["environment"], self.composition())
        self.assertEqual(detail["components"], ["skill"])

    def test_legacy_renamed_iop_uses_source_and_remote_data_without_rewriting(self):
        root = self.root / "legacy"
        root.mkdir()
        manifest = b'{"name":"my-lab"}'
        (root / "plugin.json").write_bytes(manifest)
        profile = {"mode": "ssh", "host": "scientist@instrument-host", "home": "/srv/data/optical measurements"}
        (root / "connection.json").write_text(json.dumps(profile))
        source = {"source_id": "iop-lab", "label": "Old user label", "url": "https://github.com/Cherish0925/AI4Instruments"}
        entry = self.sources._remember(source, {"kind": "plugin", "name": "iop-publisher"},
                                       {"type": "research_software", "software": "iop-lab"})
        receipt = self.store.install(root, kind="plugin", name="my-lab", operation_id="legacy",
                                     source_identity="external:" + entry["entry_id"])
        item = self.store.discover(kind="plugin", environment=True)["items"][0]
        self.assertEqual(item["ref"]["name"], "my-lab")
        self.assertEqual(item["display_name"], "IOP")
        self.assertEqual([entry for entry in item["environment"]["resources"] if entry["kind"] == "data"], [
            {"kind": "data", "uri": "ssh://scientist@instrument-host/srv/data/optical%20measurements"}])
        self.assertEqual((self.workspace / receipt["path"] / "plugin.json").read_bytes(), manifest)
        self.assertEqual(self.store.current("plugin", "my-lab"), receipt)
        self.assertEqual(self.sources.search(kind="plugin", source_id="installed", environment=True)["items"][0]["environment"],
                         item["environment"])

    def test_legacy_optics_uses_its_actual_data_setting_and_not_its_alias(self):
        original = self.package("my-optics", homepage="https://github.com/Cherish0925/optics-photonics",
                                mcpServers={"optics": {"command": "python", "env": {"OPTICS_HOME": "${WORKSPACE_ROOT}/original/measurements"}}})
        self.package("iop-lab")
        before = (original / "plugin.json").read_bytes()
        items = self.store.discover(kind="plugin", environment=True)["items"]
        self.assertEqual([item["ref"]["name"] for item in items], ["my-optics"])
        self.assertEqual(items[0]["display_name"], "Optics-Photonics-AI-Lab")
        self.assertEqual([entry for entry in items[0]["environment"]["resources"] if entry["kind"] == "data"], [{"kind": "data", "path": "workspace:///original/measurements"}])
        self.assertEqual((original / "plugin.json").read_bytes(), before)

    def test_imported_remote_iop_exposes_service_without_inventing_local_data(self):
        root = self.root / "remote-lab"
        root.mkdir()
        manifest = {"name": "laboratory", "homepage": "https://github.com/EnvFoundry/IOP"}
        (root / "plugin.json").write_text(json.dumps(manifest))
        profile = json.dumps({"mode": "remote", "endpoint": "https://laboratory.example"})
        (root / "connection.json").write_text(profile)
        receipt = self.store.install(root, kind="plugin", name="laboratory", operation_id="remote")
        item = self.store.discover(kind="plugin", environment=True)["items"][0]
        resources = item["environment"]["resources"]
        self.assertIn({"kind": "service", "uri": "https://laboratory.example"}, resources)
        self.assertFalse(any(resource["kind"] == "data" for resource in resources))
        self.assertEqual((self.workspace / receipt["path"] / "connection.json").read_text(), profile)

    def test_environment_skills_keep_authored_metadata_across_catalog_queries(self):
        root = self.root / "optics-package"
        methods = {
            "named": "name: Wavefront design\ndescription: Construct an optical wavefront.\ndescriptions:\n  zh-CN: 构建光学波前。",
            "unnamed": "description: Measure the resulting wavefront.",
        }
        for name, header in methods.items():
            directory = root / "skills" / name
            directory.mkdir(parents=True)
            (directory / "SKILL.md").write_text(f"---\n{header}\n---\nResearch method.\n")
        (root / "plugin.json").write_text(json.dumps({
            "name": "my-laboratory", "description": "Laboratory tools.",
            "skills": ["skills/named", "skills/unnamed"],
        }))
        source = {"source_id": "optics-photonics", "label": "Optics catalogue",
                  "url": "https://github.com/EnvFoundry/Optics-Photonics-AI-Lab"}
        self.sources._remember(source, {"kind": "plugin", "name": "other-laboratory",
            "display_name": "Another laboratory"},
            {"type": "research_software", "software": "optics-photonics", "variant": "other"})
        entry = self.sources._remember(source, {
            "kind": "plugin", "name": "optics-publisher", "display_name": "Optical research laboratory",
            "description": "Environment overview.", "environment": {"resources": [
                {"kind": "guidance", "path": "${PACKAGE_ROOT}/skills/named/SKILL.md"},
            ]},
        }, {"type": "research_software", "software": "optics-photonics"})
        self.store.install(root, kind="plugin", name="my-laboratory", operation_id="install-optics",
                           source_identity="external:" + entry["entry_id"])

        package = self.store.catalog(kind="plugin", environment=True)["items"][0]
        self.assertEqual(package["display_name"], "Optical research laboratory")
        self.assertEqual(package["description"], "Laboratory tools.")
        statements = []
        self.store.db.set_trace_callback(statements.append)
        try:
            items = self.store.catalog(kind="skill", environment=True)["items"]
        finally:
            self.store.db.set_trace_callback(None)
        self.assertEqual(len([sql for sql in statements if sql.startswith(
            "SELECT value FROM extension_source_entries")]), 1)
        self.assertEqual([item["capability_name"] for item in items], ["named", "unnamed"])
        self.assertEqual(items[0]["display_name"], "Wavefront design")
        self.assertEqual(items[0]["description"], "Construct an optical wavefront.")
        self.assertEqual(items[0]["descriptions"], {"zh-CN": "构建光学波前。"})
        self.assertIsNone(items[1]["display_name"])
        self.assertEqual(items[1]["description"], "Measure the resulting wavefront.")
        for item in items:
            self.assertEqual(item["environment"], package["environment"])
            self.assertEqual(item["package_display_name"], "Optical research laboratory")
        self.assertEqual(items[0]["environment"]["resources"][0]["path"],
                         "workspace:///System/env/my-laboratory/skills/named/SKILL.md")
        self.assertEqual(self.store.catalog(kind="skill", query="Wavefront design")["items"], [items[0]])
        first = self.store.catalog(kind="skill", limit=1)
        second = self.store.catalog(kind="skill", limit=1, offset=first["next_offset"])
        self.assertEqual(first["items"] + second["items"], items)
        self.assertIsNone(second["next_offset"])

    def test_iop_install_records_actual_local_home_and_does_not_copy_data(self):
        destination = self.root / "generated"
        home = self.workspace / "existing-measurements"
        home.mkdir()
        (home / "result.csv").write_text("value\n42\n")
        def prepare(store, locator, target, name, configuration):
            target.mkdir()
            (target / "plugin.json").write_text(json.dumps({"name": name, "mcpServers": {}}))
            (target / "connection.json").write_text(json.dumps({"mode": "local", "home": str(home)}))
        with patch("aros_extensions.iop_deployment.prepare_plugin", side_effect=prepare):
            install(self.store, {"software": "iop-lab"}, destination, "laboratory", {})
        manifest = json.loads((destination / "plugin.json").read_text())
        self.assertEqual(manifest["display_name"], "IOP")
        self.assertEqual(manifest["environment"]["resources"], [{"kind": "data", "path": "workspace:///existing-measurements"}])
        self.assertEqual((home / "result.csv").read_text(), "value\n42\n")
        self.assertFalse((destination / "existing-measurements").exists())

    def test_reference_only_environment_installs_without_invented_tools(self):
        root = self.root / "references"
        root.mkdir()
        environment = self.composition()
        (root / "plugin.json").write_text(json.dumps({"name": "references", "environment": environment}))
        target = self.root / "materialized"
        info = materialize(root, target, "shared-laboratory")
        self.assertEqual(info["components"], [])
        self.assertEqual(json.loads((target / "plugin.json").read_text())["environment"], environment)
        self.store.install(target, kind="plugin", name="shared-laboratory", operation_id="references")
        selected = self.store.discover(kind="plugin", environment=True)["items"][0]
        self.assertEqual(selected["environment"], environment)
        self.assertEqual(selected["ref"]["name"], "shared-laboratory")
        self.assertIs(selected["has_mcp_services"], False)
        found = self.sources.search(kind="plugin", source_id="installed", environment=True)["items"][0]
        self.assertIs(found["installed"]["has_mcp_services"], False)
        self.package("service-laboratory", environment={}, mcpServers={"catalogue": {"command": "python"}})
        served = self.store.discover(kind="plugin", name="service-laboratory")["items"][0]
        self.assertIs(served["has_mcp_services"], True)

    def test_generic_package_resources_resolve_without_rewriting_authored_files(self):
        environment = self.composition()
        environment["resources"] += [
            {"kind": "guidance", "title": "Research method", "path": "${PACKAGE_ROOT}/skills/research/SKILL.md"},
            {"kind": "notes", "path": "${WORKSPACE_ROOT}/Knowledge/notes"},
            {"kind": "data", "uri": "ssh://laboratory/data/measurements"},
            {"kind": "workspace", "path": "${WORKSPACE_ROOT}"},
        ]
        source = self.package("new-field", environment=environment, display_name="Research in a new field")
        original = (source / "plugin.json").read_bytes()
        receipt = self.store.current("plugin", "new-field")
        installed = self.workspace / receipt["path"]
        item = self.store.discover(kind="plugin", environment=True)["items"][0]
        projected = item["environment"]
        self.assertEqual(projected["execution_environments"], environment["execution_environments"])
        self.assertEqual(projected["resources"][:2], environment["resources"][:2])
        self.assertEqual(projected["resources"][2]["path"], "workspace:///System/env/new-field/skills/research/SKILL.md")
        self.assertEqual(projected["resources"][3]["path"], "workspace:///Knowledge/notes")
        self.assertEqual(projected["resources"][4], environment["resources"][4])
        self.assertEqual(projected["resources"][5]["path"], "workspace:///")
        method = self.workspace / projected["resources"][2]["path"].removeprefix("workspace:///")
        self.assertEqual(method.read_bytes(), (source / "skills/research/SKILL.md").read_bytes())
        self.assertEqual((installed / "plugin.json").read_bytes(), original)
        self.assertEqual((source / "plugin.json").read_bytes(), original)

    def test_publisher_resources_replace_legacy_guesses_and_keep_authored_labels(self):
        environment = {"resources": [
            {"kind": "method", "title": "Study protocol", "path": "${PACKAGE_ROOT}/skills/research/SKILL.md"},
            {"kind": "data", "title": "Measurements", "path": "${WORKSPACE_ROOT}/my-laboratory"},
        ]}
        self.package("my-optics", environment=environment, display_name="Optical research methods",
                     homepage="https://github.com/EnvFoundry/Optics-Photonics-AI-Lab",
                     mcpServers={"optics": {"command": "python", "env": {
                         "OPTICS_HOME": "${WORKSPACE_ROOT}/my-laboratory"}}})
        item = self.store.discover(kind="plugin", environment=True)["items"][0]
        self.assertEqual(item["display_name"], "Optical research methods")
        self.assertEqual(item["environment"]["resources"], [
            {"kind": "method", "title": "Study protocol", "path": "workspace:///System/env/my-optics/skills/research/SKILL.md"},
            {"kind": "data", "title": "Measurements", "path": "workspace:///my-laboratory"},
        ])


if __name__ == "__main__":
    unittest.main()
