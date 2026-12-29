"""Upstream presentation survives discovery without changing package selection."""
from contextlib import closing
from copy import deepcopy
from io import BytesIO
import json
from pathlib import Path
import tempfile
import unittest

from aros_extensions import ExtensionStore
from aros_extensions.metadata import read_metadata
from aros_extensions.registry import RegistrySource, materialize_mcp
from aros_extensions.source_metadata import presentation_metadata, skill_metadata
from aros_extensions.source_packages import materialize, package_info, repository_packages


class SourceMetadataTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def write(self, path, content):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")

    def skill(self, root, name):
        self.write(root / "SKILL.md", f"---\nname: {name}\ndescription: A complete research method\n---\nOriginal body.\n")
        self.write(root / "scripts/run.py", "print('original script')\n")

    def test_registry_display_and_icons_survive_materialization(self):
        server = {"name": "io.github.example/papers", "version": "1.2.0", "title": "Paper Search",
                  "description": "Find research papers", "websiteUrl": "https://papers.example/about",
                  "icons": [{"src": "data:image/png;base64,ignored"},
                            {"src": "https://papers.example/icon.svg", "mimeType": "image/svg+xml"}],
                  "remotes": [{"type": "streamable-http", "url": "https://papers.example/mcp"}]}
        original = deepcopy(server)
        registry = RegistrySource()
        entry = registry.entry(server)
        expected = {"display_name": "Paper Search", "homepage": server["websiteUrl"],
                    "icon_url": server["icons"][1]["src"]}
        self.assertEqual(presentation_metadata(entry), expected)
        self.assertNotIn("publisher", entry)
        self.assertEqual(entry["name"], "io.github.example-papers")
        self.assertEqual(entry["_registry"], original)
        manifest = materialize_mcp(server, self.root / "package", entry["name"])
        self.assertEqual(presentation_metadata(manifest), expected)
        self.assertEqual(presentation_metadata(package_info(self.root / "package")), expected)
        self.assertEqual(manifest["mcpServers"]["server"]["url"], "https://papers.example/mcp")
        self.assertEqual(server, original)
        with closing(ExtensionStore(self.root / "store")) as store:
            store.install(self.root / "package", kind="mcp", name=entry["name"], operation_id="registry-metadata")
            item = store.catalog(kind="mcp")["items"][0]
            self.assertEqual(presentation_metadata(item), expected)
            self.assertEqual(item["ref"]["name"], entry["name"])
            self.assertEqual(item["capability_name"], entry["name"])

    def test_json_display_priority_leaves_skill_identity_unchanged(self):
        manifest = {"name": "source-name", "title": "Registry Title", "displayName": "Market Display",
                    "display_name": "Explicit Display", "description": "Exact description",
                    "publisher": "Source Author", "icon_url": "https://source.example/logo.svg",
                    "homepage": "https://source.example", "category": "research"}
        for remove, expected in ((None, "Explicit Display"), ("display_name", "Market Display"),
                                 ("displayName", "Registry Title"), ("title", "source-name")):
            if remove:
                manifest.pop(remove)
            with self.subTest(remove=remove):
                result = read_metadata(BytesIO(json.dumps(manifest).encode()), "manifest.json")
                self.assertEqual(result["display_name"], expected)
                self.assertEqual(result["publisher"], "Source Author")
                self.assertEqual(result["icon_url"], manifest["icon_url"])
                self.assertEqual(result["homepage"], manifest["homepage"])
                self.assertNotIn("name", result)
                self.assertNotIn("_category", result)
                self.assertNotIn("category", result)
        skill = skill_metadata(b"---\nname: source-name\ntitle: Author title\ndisplayName: Friendly title\n---\nBody",
                               b"interface:\n  display_name: Interface title\n")
        self.assertEqual(skill["name"], "source-name")
        self.assertEqual(skill["display_name"], "Interface title")

    def test_skill_bytes_keep_identity_description_and_interface_icon_paths(self):
        markdown = b"\xef\xbb\xbf---\nname: papers\ndescription: >-\n  Read exact sources\n  before interpreting.\n---\nResearch body."
        interface = b'''interface:
  display_name: "Paper Reader"
  short_description: "Short catalog description"
  icon_small: "./assets/reader-small.svg"
  icon_large: "./assets/reader-large.png"
'''
        result = skill_metadata(markdown, interface)
        self.assertEqual(result, {"name": "papers", "description": "Read exact sources before interpreting.",
                                  "display_name": "Paper Reader", "_icon_path": "./assets/reader-small.svg"})
        fallback = skill_metadata(b"---\nname: papers\n---\nBody", b'''interface:
  display_name: 'Papers: exact sources'
  short_description: >-
    A short description
    spanning YAML lines.
  icon_large: "https://papers.example/large.png"
''')
        self.assertEqual(fallback, {"name": "papers", "description": "A short description spanning YAML lines.",
                                    "display_name": "Papers: exact sources", "icon_url": "https://papers.example/large.png"})

    def test_skill_package_preserves_interface_and_marketplace_presentation(self):
        root = self.root / "papers"
        self.skill(root, "papers")
        self.write(root / "agents/openai.yaml", '''interface:
  display_name: "Paper Reader"
  icon_small: "./assets/reader.svg"
''')
        self.write(root / "assets/reader.svg", "<svg xmlns='http://www.w3.org/2000/svg'/>")
        self.assertEqual(package_info(root)["_icon_path"], "./assets/reader.svg")
        declaration = {"displayName": "Lab Reader", "author": {"name": "Research Lab"},
                       "homepage": "https://lab.example/reader", "icon": "https://lab.example/reader.png",
                       "category": "research", "source": {"source": "github", "repo": "example/papers"}}
        result = package_info(root, declaration)
        self.assertEqual(result["name"], "papers")
        self.assertEqual(presentation_metadata(result), {"display_name": "Lab Reader", "publisher": "Research Lab",
            "homepage": declaration["homepage"], "icon_url": declaration["icon"], "_category": "research"})
        self.assertNotIn("_icon_path", result)
        self.assertNotIn("category", result)
        materialize(root, self.root / "installed", "papers", declaration)
        self.assertEqual((self.root / "installed/agents/openai.yaml").read_bytes(), (root / "agents/openai.yaml").read_bytes())
        self.assertEqual((self.root / "installed/scripts/run.py").read_bytes(), (root / "scripts/run.py").read_bytes())

    def test_plugin_market_subset_keeps_presentation_and_installed_selection(self):
        root = self.root / "market"
        self.skill(root / "skills/papers", "papers")
        self.skill(root / "skills/unlisted", "unlisted")
        self.skill(root / "methods/review", "review")
        manifest = {"name": "lab", "displayName": "All Lab Methods", "author": {"name": "Lab Authors"},
                    "homepage": "https://lab.example/methods", "skills": ["./methods/review"], "category": "science"}
        self.write(root / ".claude-plugin/plugin.json", json.dumps(manifest))
        declaration = {"name": "selected", "displayName": "Selected Methods", "source": "./", "strict": False,
                       "skills": ["./skills/papers"]}
        self.write(root / ".claude-plugin/marketplace.json", json.dumps({"plugins": [declaration]}))
        found = repository_packages({"root": root, "path": ""})
        info, locator = next((info, locator) for info, locator in found if info["name"] == "selected")
        self.assertEqual(info["components"], [{"kind": "skill", "path": "skills/papers/SKILL.md"}])
        self.assertEqual(presentation_metadata(info), {"display_name": "Selected Methods", "publisher": "Lab Authors",
            "homepage": "https://lab.example/methods", "_category": "science"})
        self.assertEqual(locator["declaration"], declaration)
        normal = package_info(root)
        self.assertEqual({item["path"] for item in normal["components"]},
                         {"skills/papers/SKILL.md", "skills/unlisted/SKILL.md", "methods/review/SKILL.md"})
        materialize(root, self.root / "package", "selected", declaration)
        with closing(ExtensionStore(self.root / "store")) as store:
            store.install(self.root / "package", kind="plugin", name="selected", operation_id="selected")
            self.assertEqual([item["capability_name"] for item in store.catalog(kind="skill")["items"]], ["papers"])
            item = store.catalog(kind="plugin")["items"][0]
            self.assertEqual(presentation_metadata(item), {"display_name": "Selected Methods", "publisher": "Lab Authors",
                "homepage": "https://lab.example/methods"})
            self.assertEqual(item["ref"]["name"], "selected")
            installed = package_info(store.working_root / "Plugins/selected")
            self.assertEqual(presentation_metadata(installed), presentation_metadata(info))
            self.assertTrue((store.working_root / "Plugins/selected/skills/unlisted/SKILL.md").is_file())

    def test_remote_market_declaration_metadata_needs_no_download(self):
        declaration = {"name": "remote-lab", "displayName": "Remote Lab", "author": {"name": "Lab Group"},
                       "homepage": "https://lab.example", "category": "science", "icon": "./assets/logo.png",
                       "source": {"source": "github", "repo": "example/remote-lab", "ref": "v1"}}
        self.write(self.root / ".claude-plugin/marketplace.json", json.dumps({"plugins": [declaration]}))
        found = repository_packages({"root": self.root, "path": ""})
        self.assertEqual(len(found), 1)
        info, selection = found[0]
        self.assertEqual(presentation_metadata(info), {"display_name": "Remote Lab", "publisher": "Lab Group",
            "homepage": "https://lab.example", "_category": "science", "_icon_path": "./assets/logo.png"})
        self.assertEqual(selection, {"remote_source": declaration["source"], "declaration": declaration})
        self.assertNotIn("icon_url", info)

    def test_absent_or_invalid_optional_fields_do_not_invent_presentation(self):
        self.assertEqual(presentation_metadata({"name": "vendor/package", "description": "A real description"}), {})
        self.assertEqual(presentation_metadata({"displayName": ["not a name"], "author": {"name": None},
            "homepage": False, "icons": [{"src": "data:image/png;base64,aaa"}, {"src": "file:///tmp/logo.png"},
                                       {"src": "/absolute/logo.svg"}, {"src": "//cdn.example/logo.svg"}]}), {})
        markdown = b"---\nname: retained\ndescription: Original description\n---\nOriginal method"
        for invalid in (None, b"interface: [", b"interface: null", b"- not an interface"):
            with self.subTest(interface=invalid):
                self.assertEqual(skill_metadata(markdown, invalid), {"name": "retained", "description": "Original description"})
        self.assertEqual(presentation_metadata({}, interface={"icon_small": "data:ignored", "icon_large": "./large.png"}),
                         {"_icon_path": "./large.png"})


if __name__ == "__main__":
    unittest.main()
