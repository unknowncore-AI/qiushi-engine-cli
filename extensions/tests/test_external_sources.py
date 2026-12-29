"""External source selection reaches the existing installer and Run reader."""
import functools
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import io
import json
from pathlib import Path
import subprocess
import tarfile
import tempfile
import threading
import unittest
from unittest.mock import patch

from aros_extensions import ExtensionStore, PackageConflict, PackageError
from aros_extensions.sources import ExtensionSources


class QuietHandler(SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass


class ExternalSourceTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.workspace = Path(self.temp.name)
        self.store = ExtensionStore(self.workspace / "store")
        self.addCleanup(self.store.close)
        self.repo = self.store.working_root / "upstream"
        self.repo.mkdir()
        self.git("init", "-q")
        self.git("config", "user.email", "fixture@example.test")
        self.git("config", "user.name", "Fixture")
        self.sources = ExtensionSources(self.store)

    def git(self, *args):
        return subprocess.check_output(["git", "-C", str(self.repo), *args], stderr=subprocess.STDOUT).decode().strip()

    def commit(self):
        self.git("add", ".")
        return self.git("commit", "-qm", "Fixture content")

    def skill(self, name, text="Original research method", relative=None):
        directory = self.repo / (relative or "skills/" + name)
        directory.mkdir(parents=True, exist_ok=True)
        (directory / "SKILL.md").write_text(f"---\nname: {name}\ndescription: Research methods for papers\n---\n{text}\n")
        (directory / "scripts").mkdir(exist_ok=True)
        (directory / "scripts/resource.txt").write_text(text)
        return directory

    def serve(self, directory):
        server = ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(QuietHandler, directory=str(directory)))
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return "http://127.0.0.1:" + str(server.server_port)

    def test_bundled_display_name_preserves_source_identity_custom_labels_and_removal(self):
        def bundled(sources):
            return next(item for item in sources.list()["sources"] if item["source_id"] == "bundled")

        original = bundled(self.sources)
        self.assertEqual((original["label"], original["url"]), ("Origo", "aros://bundled"))
        self.store.db.execute("UPDATE extension_sources SET label='AROS' WHERE source_id='bundled'")
        self.store.db.commit()
        reopened = ExtensionSources(self.store)
        self.assertEqual(bundled(reopened), original)
        self.assertEqual(self.store.db.execute("SELECT label FROM extension_sources WHERE source_id='bundled'").fetchone()[0], "AROS")
        reopened.add("aros://bundled", label="Laboratory methods", operation_id="custom-label")
        self.assertEqual(bundled(ExtensionSources(self.store))["label"], "Laboratory methods")
        reopened.remove("bundled", operation_id="hide-builtins")
        self.assertNotIn("bundled", [item["source_id"] for item in ExtensionSources(self.store).list()["sources"]])

    def test_translated_source_search_retains_the_selected_package_and_default_description(self):
        skill = self.skill("papers")
        (skill / "SKILL.md").write_text(
            "---\nname: papers\ndescription: Read papers\ndescriptions:\n  zh-CN: 阅读论文\n---\n", encoding="utf-8")
        (self.repo / "plugin.json").write_text(json.dumps({
            "name": "lab", "description": "Compare papers", "descriptions": {"zh": "比较论文"}}))
        self.commit()
        sid = self.sources.add(self.repo.as_uri())["source"]["source_id"]
        for name, language, text in (("papers", "zh-CN", "阅读论文"), ("lab", "zh", "比较论文")):
            entry, = self.sources.search(text, source_id=sid)["items"]
            self.assertEqual(entry["name"], name)
            self.assertEqual(entry["descriptions"], {language: text})
            self.assertIn("papers", entry["description"])
            detail = self.sources.inspect(entry_id=entry["entry_id"])["entry"]
            self.assertEqual(detail["entry_id"], entry["entry_id"])
            self.assertEqual(detail["descriptions"], entry["descriptions"])

    def test_marketplace_keeps_the_default_text_when_translations_are_bounded(self):
        market = self.repo / "market.json"
        descriptions = {"zh-CN": "读取文件", **{tag: tag for tag in ("it", "es", "de", "ja", "fr", "ko", "pt")}, "en": "Read files"}
        market.write_text(json.dumps({"format": 1, "plugins": [{
            "name": "reader", "description": descriptions,
            "versions": [{"version": "1", "source": {"type": "npm"}}],
        }]}))
        sid = self.sources.add(market.as_uri())["source"]["source_id"]
        entry, = self.sources.search("读取", source_id=sid)["items"]
        self.assertEqual(entry["description"], "Read files")
        self.assertEqual(entry["descriptions"]["zh-CN"], "读取文件")
        self.assertEqual(len(entry["descriptions"]), 8)

    def test_subscription_replay_and_persistent_removal(self):
        source = self.sources.add(self.repo.as_uri(), label="Our methods", operation_id="subscribe")
        self.assertEqual(source, self.sources.add(self.repo.as_uri(), label="Our methods", operation_id="subscribe"))
        with self.assertRaises(PackageConflict):
            self.sources.add(self.repo.as_uri(), label="Changed", operation_id="subscribe")
        sid = source["source"]["source_id"]
        self.sources.remove(sid, operation_id="remove")
        self.assertNotIn(sid, [s["source_id"] for s in ExtensionSources(self.store).list()["sources"]])
        self.sources.remove("huggingface-skills")
        self.assertNotIn("huggingface-skills", [s["source_id"] for s in ExtensionSources(self.store).list()["sources"]])

    def test_search_fills_local_tail_without_fetching_another_remote_source(self):
        for source in self.sources.list()["sources"]:
            if source["kind"] not in {"installed", "bundled"}:
                self.sources.remove(source["source_id"])
        (self.repo / "plugin.json").write_text(json.dumps({"name": "remote-lab", "environment": {}}))
        self.commit()
        first_source = self.sources.add(self.repo.as_uri(), label="First environment")["source"]["source_id"]
        local = self.workspace / "local-package"
        local.mkdir()
        (local / "plugin.json").write_text(json.dumps({"name": "local-lab", "environment": {}}))
        self.store.install(local, kind="plugin", name="local-lab", operation_id="local-install")

        combined = self.sources.search(kind="plugin", environment=True, limit=100)
        expected = [item["entry_id"] for item in combined["items"]]
        self.assertEqual([item["name"] for item in combined["items"]], ["remote-lab", "local-lab"])
        self.assertNotIn("next_cursor", combined)
        actual, cursor = [], None
        while True:
            page = self.sources.search(kind="plugin", environment=True, limit=1, cursor=cursor)
            self.assertLessEqual(len(page["items"]), 1)
            actual.extend(item["entry_id"] for item in page["items"])
            cursor = page.get("next_cursor")
            if cursor is None:
                break
        self.assertEqual(actual, expected)

        self.sources.add((self.workspace / "not-fetched").as_uri(), label="Later environment")
        with patch.object(self.sources, "_catalog", wraps=self.sources._catalog) as catalogs:
            page = self.sources.search(kind="plugin", environment=True, limit=100)
        self.assertEqual([call.args[0]["source_id"] for call in catalogs.call_args_list], [first_source])
        self.assertEqual([item["name"] for item in page["items"]], ["remote-lab"])
        self.assertIn("next_cursor", page)
        self.assertNotIn("errors", page)

    def test_repository_search_install_version_and_run_selection(self):
        self.skill("papers")
        self.skill("data")
        self.commit()
        sid = self.sources.add(self.repo.as_uri())["source"]["source_id"]
        first = self.sources.search("research", source_id=sid, limit=1)
        second = self.sources.search("research", source_id=sid, limit=1, cursor=first["next_cursor"])
        self.assertEqual({first["items"][0]["name"], second["items"][0]["name"]}, {"papers", "data"})
        selected = next(x for x in self.sources.search("papers", source_id=sid)["items"] if x["name"] == "papers")
        detail = self.sources.inspect(entry_id=selected["entry_id"])
        self.assertEqual(detail["components"], ["skill"])
        self.skill("papers", "Updated method")
        self.commit()
        receipt = self.sources.install(selected["entry_id"], "install-papers")
        self.assertIn("Original", self.store.read("skill", "papers", "SKILL.md", run_id="ongoing")["text"])
        self.assertEqual("Original research method", self.store.read("skill", "papers", "scripts/resource.txt")["text"])
        self.sources.cache.ttl = 0
        self.store.db.execute("UPDATE extension_sources SET fetched=0 WHERE source_id=?", (sid,))
        self.store.db.commit()
        current = next(x for x in self.sources.search("papers", source_id=sid)["items"] if x["name"] == "papers")
        self.assertNotEqual(current["entry_id"], selected["entry_id"])
        self.sources.install(current["entry_id"], "update-papers", expected_revision=receipt["revision"])
        self.assertIn("Updated", self.store.read("skill", "papers", "SKILL.md")["text"])
        self.assertIn("Original", self.store.read("skill", "papers", "SKILL.md", run_id="ongoing")["text"])
        self.assertEqual(receipt, self.sources.install(selected["entry_id"], "install-papers"))
        installed = self.sources.search("papers", source_id="installed")
        self.assertTrue(installed["items"][0]["installed"])

    def test_repository_refresh_keeps_installation_identity_and_frozen_research(self):
        self.skill("papers", relative="skills/primary")
        self.commit()
        sid = self.sources.add(self.repo.as_uri())["source"]["source_id"]
        original = self.sources.search(source_id=sid)["items"][0]
        receipt = self.sources.install(original["entry_id"], "install-named", name="lab-method")
        frozen = self.store.read("skill", "lab-method", "SKILL.md", run_id="ongoing")["text"]

        self.skill("papers", "Updated method", relative="skills/primary")
        self.skill("papers", "Independent method", relative="skills/independent")
        self.commit()
        entries = self.sources.search(source_id=sid, refresh=True)["items"]
        updated = next(item for item in entries if self.sources._entry(item["entry_id"])["_locator"]["path"] == "skills/primary")
        independent = next(item for item in entries if item is not updated)
        self.assertNotEqual(updated["entry_id"], original["entry_id"])
        self.assertEqual(updated["installed"]["ref"]["name"], "lab-method")
        self.assertEqual(updated["installed"]["base_revision"], receipt["revision"])
        self.assertNotIn("installed", independent)

        result = self.sources.install(updated["entry_id"], "update-named", expected_revision=receipt["revision"])
        self.assertEqual(result["name"], "lab-method")
        self.assertIsNone(self.store.current("skill", "papers"))
        self.assertIn("Updated method", self.store.read("skill", "lab-method", "SKILL.md")["text"])
        self.assertEqual(self.store.read("skill", "lab-method", "SKILL.md", run_id="ongoing")["text"], frozen)
        self.assertEqual(self.sources.install(updated["entry_id"], "update-named", expected_revision=receipt["revision"]), result)
        self.assertEqual(self.sources.install(original["entry_id"], "install-named", name="lab-method"), receipt)

        other = self.store.working_root / "other-source"
        subprocess.run(["git", "clone", "-q", str(self.repo), str(other)], check=True, capture_output=True)
        other_sid = self.sources.add(other.as_uri())["source"]["source_id"]
        self.assertTrue(all("installed" not in item for item in self.sources.search(source_id=other_sid)["items"]))

    def test_marketplace_components_without_root_manifest(self):
        self.skill("papers")
        self.skill("unlisted")
        (self.repo / ".claude-plugin").mkdir()
        (self.repo / ".claude-plugin/marketplace.json").write_text(json.dumps({"name": "lab", "plugins": [
            {"name": "methods", "source": "./", "strict": False, "skills": ["./skills/papers"], "hooks": {"PostToolUse": []}}
        ]}))
        self.commit()
        self.assertEqual(self.sources.inspect(url=self.repo.as_uri())["action"], "subscribe")
        sid = self.sources.add(self.repo.as_uri())["source"]["source_id"]
        plugin = next(x for x in self.sources.search(source_id=sid)["items"] if x["kind"] == "plugin")
        detail = self.sources.inspect(entry_id=plugin["entry_id"])
        self.assertEqual(detail["components"], ["skill"])
        self.assertIn("hooks", detail["unsupported_components"])
        self.sources.install(plugin["entry_id"], "install-market")
        installed_manifest = json.loads((self.store.working_root / "Plugins/methods/plugin.json").read_text())
        self.assertEqual(installed_manifest["skills"], ["skills/papers"])
        methods = self.store.catalog(kind="skill")["items"]
        self.assertEqual([item["capability_name"] for item in methods], ["papers"])
        self.assertTrue((self.store.working_root / "Plugins/methods/skills/unlisted/SKILL.md").is_file())
        self.assertEqual(self.store.read("plugin", "methods", "skills/papers/scripts/resource.txt")["text"], "Original research method")
        self.assertTrue((self.store.working_root / "Plugins/methods/.claude-plugin/marketplace.json").is_file())

    def test_plugin_custom_skill_paths_supplement_conventional_directory(self):
        self.skill("papers")
        self.skill("review", relative="methods/review")
        (self.repo / "plugin.json").write_text(json.dumps({"name": "lab", "skills": ["./methods/review"]}))
        self.commit()
        detail = self.sources.inspect(url=self.repo.as_uri())
        self.sources.install(detail["entry"]["entry_id"], "install-plugin")
        methods = self.store.catalog(kind="skill")["items"]
        self.assertEqual({item["entrypoint"] for item in methods}, {"skills/papers/SKILL.md", "methods/review/SKILL.md"})

    def test_portable_mcp_plugin_configuration_and_installed_inspect(self):
        (self.repo / "plugin.json").write_text(json.dumps({"name": "service", "description": "MCP plugin"}))
        (self.repo / "mcp.json").write_text(json.dumps({"mcpServers": {
            "remote": {"type": "streamable-http", "url": "https://example.test/api", "headers": {"Authorization": "Bearer ${SERVICE_TOKEN}", "X-Region": "us"}},
            "local": {"command": "node", "args": ["${PLUGIN_ROOT}/server.js"], "env": {"TOKEN": "${SERVICE_TOKEN}", "MODE": "read"}}
        }}))
        (self.repo / "server.js").write_text("// package resource")
        self.commit()
        detail = self.sources.inspect(url=self.repo.as_uri())
        self.assertEqual(detail["components"], ["mcp"])
        self.assertEqual(detail["requirements"][0]["name"], "SERVICE_TOKEN")
        receipt = self.sources.install(detail["entry"]["entry_id"], "plugin-install", configuration={"SERVICE_TOKEN": "env:WORK_TOKEN"})
        manifest = json.loads(self.store.read("plugin", "service", "plugin.json")["text"])
        self.assertEqual(manifest["mcpServers"]["remote"]["headers"]["Authorization"], {"reference": "env:WORK_TOKEN", "prefix": "Bearer "})
        self.assertEqual(manifest["mcpServers"]["remote"]["static_headers"], {"X-Region": "us"})
        self.assertEqual(manifest["mcpServers"]["local"]["env"], {"MODE": "read"})
        self.assertEqual(manifest["mcpServers"]["local"]["env_refs"]["TOKEN"]["reference"], "env:WORK_TOKEN")
        self.assertEqual(self.sources.inspect(entry_id=detail["entry"]["entry_id"])["entry"]["installed"]["base_revision"], receipt["revision"])
        with patch.object(self.sources.cache, "snapshot", side_effect=RuntimeError("offline")):
            self.assertEqual(self.sources.install(detail["entry"]["entry_id"], "plugin-install"), receipt)

    def test_github_market_file_link_is_a_subscription_and_root_mcp_url(self):
        self.skill("papers")
        (self.repo / ".claude-plugin").mkdir()
        (self.repo / ".claude-plugin/marketplace.json").write_text('{"name":"fixture","plugins":[]}')
        self.commit()
        snapshot = self.sources.cache.snapshot(self.sources.cache.resolve(self.repo.as_uri()))
        snapshot["path"] = ".claude-plugin"
        with patch.object(self.sources.cache, "snapshot", return_value=snapshot):
            detail = self.sources.inspect(url="https://github.com/example/skills/blob/main/.claude-plugin/marketplace.json")
        self.assertEqual(detail["action"], "subscribe")
        self.assertEqual(self.sources.inspect(url="https://mcp.example.test/")["components"], ["mcp"])

    def test_http_market_git_selection_is_frozen_after_inspect(self):
        self.skill("standalone", relative=".")
        self.commit()
        web = self.workspace / "web"
        web.mkdir()
        (web / "market.json").write_text(json.dumps({"name": "fixture", "plugins": [{"name": "standalone", "source": {"source": "url", "url": self.repo.as_uri()}}]}))
        base = self.serve(web)
        sid = self.sources.add(base + "/market.json")["source"]["source_id"]
        original = self.sources.search(source_id=sid)["items"][0]
        selected = self.sources.inspect(entry_id=original["entry_id"])["entry"]
        self.skill("standalone", "New head", relative=".")
        self.commit()
        self.sources.cache.ttl = 0
        receipt = self.sources.install(original["entry_id"], "http-import")
        self.assertEqual(receipt, self.sources.install(original["entry_id"], "http-import"))
        self.assertEqual(selected["entry_id"], self.sources.inspect(entry_id=original["entry_id"])["entry"]["entry_id"])
        self.assertIn("Original", self.store.read("skill", "standalone", "SKILL.md")["text"])

    def test_npm_market_preserves_resources_without_running_lifecycle(self):
        web = self.workspace / "web"
        web.mkdir()
        with tarfile.open(web / "method.tgz", "w:gz") as archive:
            files = {"package/SKILL.md": "---\nname: npm-method\ndescription: Paper method\n---\nRead resources.",
                     "package/resources/data.txt": "complete resource", "package/package.json": '{"scripts":{"install":"exit 99"}}'}
            for name, value in files.items():
                raw = value.encode()
                item = tarfile.TarInfo(name)
                item.size = len(raw)
                archive.addfile(item, io.BytesIO(raw))
        base = self.serve(web)
        (web / "npm-method").write_text(json.dumps({"dist-tags": {"latest": "1.0.0"}, "versions": {"1.0.0": {"version": "1.0.0", "dist": {"tarball": base + "/method.tgz"}}}}))
        (web / "market.json").write_text(json.dumps({"plugins": [{"name": "npm-method", "source": {"source": "npm", "package": "npm-method", "registry": base}}]}))
        sid = self.sources.add(base + "/market.json")["source"]["source_id"]
        found = self.sources.search(source_id=sid)["items"][0]
        detail = self.sources.inspect(entry_id=found["entry_id"])
        receipt = self.sources.install(detail["entry"]["entry_id"], "npm-import")
        self.assertEqual(receipt["kind"], "skill")
        self.assertEqual(self.store.read("skill", "npm-method", "resources/data.txt")["text"], "complete resource")

    def test_direct_mcp_url_and_registry_pagination_use_one_installer(self):
        detail = self.sources.inspect(url="https://example.test/mcp")
        self.assertEqual(detail["components"], ["mcp"])
        receipt = self.sources.install(detail["entry"]["entry_id"], "remote-mcp")
        manifest = json.loads(self.store.read("mcp", receipt["name"], "manifest.json")["text"])
        self.assertEqual(next(iter(manifest["mcpServers"].values()))["url"], "https://example.test/mcp")
        from aros_extensions.registry import RegistrySource
        response = {"servers": [{"server": {"name": "org.example/one", "version": "1", "description": "Paper", "remotes": [{"type": "streamable-http", "url": "https://example.test/mcp"}]}}], "metadata": {"nextCursor": "page-two"}}
        with patch("aros_extensions.sources._fetch_json", return_value=response):
            page = self.sources.search("paper", source_id="mcp-registry", limit=1)
        self.assertNotIn("_registry", page["items"][0])
        self.assertIn("next_cursor", page)
        self.assertEqual(self.sources.inspect(entry_id=page["items"][0]["entry_id"])["components"], ["mcp"])


if __name__ == "__main__":
    unittest.main()
