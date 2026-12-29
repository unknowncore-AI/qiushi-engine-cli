"""Discovery reads metadata; selected installation still acquires complete files."""
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.parse import parse_qs, unquote, urlsplit
import zipfile

from aros_extensions import ExtensionStore, PackageError
from aros_extensions.source_catalog import RepositoryCatalog
from aros_extensions.source_packages import package_info
from aros_extensions.sources import ExtensionSources


class SourceCatalogTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.store = ExtensionStore(Path(temporary.name) / "store")
        self.addCleanup(self.store.close)
        self.sources = ExtensionSources(self.store)
        self.revision = "a" * 40
        self.files = {}
        self.calls = []

    def test_invalid_filters_are_not_empty_search_results(self):
        skill = self.store.working_root / "spectra"
        skill.mkdir()
        (skill / "SKILL.md").write_text("Read spectra.")
        self.store.install(skill, kind="skill", name="spectra", operation_id="install")
        search = self.sources.search
        self.assertEqual(len(search(source_id="installed", environment=False)["items"]), 1)
        self.assertEqual(search(source_id="installed", environment=True)["items"], [])
        self.assertEqual(search(source_id="installed", query="missing")["items"], [])
        for key, value in (("kind", []), ("limit", True), ("environment", "false"),
                           ("query", 123), ("source_id", ""), ("cursor", [])):
            with self.subTest(key=key), self.assertRaisesRegex(PackageError, key):
                search(**{"source_id": "installed", key: value})

    def metadata(self, url, **kwargs):
        self.calls.append(url)
        if "/commits/" in url:
            if url.endswith("/release"):
                raise HTTPError(url, 404, "not found", {}, None)
            return {"sha": self.revision}
        self.assertIn("/git/trees/", url)
        return {"tree": [{"path": name, "type": "blob", "mode": "100644"} for name in self.files],
                "truncated": False}

    def raw(self, request, **kwargs):
        self.calls.append(request.full_url)
        path = unquote(urlsplit(request.full_url).path).split("/", 4)[4]
        self.assertNotIn("resources/", path)
        self.assertFalse(path.endswith(".svg"))
        return io.BytesIO(self.files[path].encode())

    def archive(self, url, target):
        self.assertTrue(url.endswith("/" + "a" * 40))
        self.calls.append(url)
        with zipfile.ZipFile(target, "w") as bundle:
            for name, content in self.files.items():
                bundle.writestr("source/" + name, content)

    def skill(self, path, name):
        self.files[path + "/SKILL.md"] = f"---\nname: {name}\ndescription: Research methods\n---\nRead resources."
        self.files[path + "/agents/openai.yaml"] = (
            f'interface:\n  display_name: "{name.title()} Method"\n'
            '  icon_small: "./assets/icon.svg"\n'
        )
        self.files[path + "/assets/icon.svg"] = "<svg/>"
        self.files[path + "/resources/reference.txt"] = "Complete research resource"

    def test_package_metadata_matches_complete_tree_without_reading_implementation(self):
        self.files = {
            "connect/lab/plugin.json": json.dumps({
                "name": "lab", "version": "1.0.0", "skills": ["methods"],
                "mcpServers": ["config/servers.json", "lab.mcpb"],
                "environment": {"resources": [{"kind": "method", "package_path": "methods/model/SKILL.md"}]},
                "extensions": {"publisher-tools": {"description": "Extra tools"}},
            }),
            "connect/lab/skills/default/SKILL.md": "Default method body",
            "connect/lab/methods/model/SKILL.md": "Declared method body",
            "connect/lab/methods/too/deep/SKILL.md": "Not a declared component",
            "connect/lab/.mcp.json": json.dumps({"mcpServers": {
                "local": {"command": "${RESEARCH_PYTHON}", "args": ["${PACKAGE_ROOT}/server.py"],
                          "env": {"ACCESS": "${LAB_ACCESS}"}},
            }}),
            "connect/lab/config/servers.json": json.dumps({"mcpServers": {
                "remote": {"url": "https://example.test/mcp", "headers": {"Authorization": "${REMOTE_KEY}"}},
                "legacy": {"type": "sse", "url": "https://example.test/events"},
            }}),
            "connect/lab/hooks/hooks.json": "{}",
            "connect/lab/.app.json": "{}",
            "connect/lab/server.py": "print('implementation')",
        }
        root = self.store.root / "complete"
        for name, contents in self.files.items():
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(contents)
        expected = package_info(root / "connect/lab")
        with patch.object(self.sources.cache, "_json_url", side_effect=self.metadata), \
                patch("aros_extensions.source_catalog.urlopen", side_effect=self.raw), \
                patch.object(self.sources.cache, "snapshot", side_effect=AssertionError("no repository acquisition")):
            selected = {"repository": "https://github.com/team/lab", "ref": self.revision, "path": "connect/lab"}
            actual = RepositoryCatalog(self.sources.cache).package(selected)
            self.assertEqual(actual, expected)
            selected["declaration"] = {"source": "./", "skills": ["methods/model"]}
            self.assertEqual(RepositoryCatalog(self.sources.cache).package(selected),
                             package_info(root / "connect/lab", selected["declaration"]))
        fetched = [urlsplit(url).path.split("/", 4)[4] for url in self.calls if "raw.githubusercontent.com" in url]
        self.assertEqual(set(fetched), {"connect/lab/plugin.json", "connect/lab/.mcp.json", "connect/lab/config/servers.json"})
        self.assertEqual([field["name"] for field in actual["requirements"]], ["LAB_ACCESS", "REMOTE_KEY"])
        self.assertEqual(actual["components"][:2], [{"kind": "skill", "path": "methods/model/SKILL.md"},
                                                   {"kind": "skill", "path": "skills/default/SKILL.md"}])

    def test_environment_catalogue_is_selected_explicitly_without_installing(self):
        catalogue = {"fields": [{"id": "physics", "directions": [{"id": "waves", "modules": ["solver"]}]}],
                     "modules": [{"id": "solver", "components": ["python"]}], "components": [{"id": "python"}]}
        preparation = {"server": "lab", "installed": "lab_installed", "plan": "lab_plan", "prepare": "lab_prepare"}
        self.files = {
            "plugin.json": json.dumps({"name": "lab", "version": "1.0.0", "mcpServers": {
                "lab": {"command": "${RESEARCH_PYTHON}", "args": ["${PACKAGE_ROOT}/server.py"]}},
                "environment": {"preparation": preparation, "resources": [{"kind": "catalogue",
                    "repository_path": "data/modules.json", "package_path": "data/modules.json"}]}}),
            "data/modules.json": json.dumps(catalogue),
            "server.py": "raise RuntimeError('Browsing must not execute the environment')",
        }
        sid = self.sources.add("https://github.com/team/lab")["source"]["source_id"]
        with patch.object(self.sources.cache, "_json_url", side_effect=self.metadata), \
                patch("aros_extensions.source_catalog.urlopen", side_effect=self.raw), \
                patch.object(self.sources.cache, "snapshot", side_effect=AssertionError("no repository acquisition")):
            entry = self.sources.search(source_id=sid, environment=True)["items"][0]
            detail = self.sources.inspect(entry_id=entry["entry_id"])
            self.assertNotIn("catalogue", detail)
            self.assertEqual(detail["environment"]["preparation"], preparation)
            self.assertFalse(any(url.endswith("data/modules.json") for url in self.calls))
            detail = self.sources.inspect(entry_id=entry["entry_id"], include_catalogue=True)
            self.assertEqual(detail["catalogue"], catalogue)
            reads = list(self.calls)
            self.sources.inspect(entry_id=entry["entry_id"], include_catalogue=True)
            self.assertEqual(self.calls, reads)
            self.assertEqual(len([url for url in reads if url.endswith("data/modules.json")]), 1)
            self.assertFalse(any(url.endswith("server.py") for url in reads))
            self.assertFalse(self.store.discover(kind="plugin")["items"])
            with self.assertRaisesRegex(PackageError, "include_catalogue must"):
                self.sources.inspect(entry_id=entry["entry_id"], include_catalogue="false")

    def test_cold_metadata_cached_browse_then_exact_complete_install(self):
        self.skill("skills/.curated/paper", "paper")
        self.skill("skills/.curated/data", "data")
        sid = self.sources.add("https://github.com/team/methods/tree/release/methods/skills/.curated")["source"]["source_id"]
        with patch.object(self.sources.cache, "_json_url", side_effect=self.metadata), \
                patch("aros_extensions.source_catalog.urlopen", side_effect=self.raw), \
                patch.object(self.sources.cache, "_download", side_effect=AssertionError("browse must not fetch ZIP")):
            first = self.sources.search(kind="skill", source_id=sid, limit=1)
            self.assertEqual(len([url for url in self.calls if "raw.githubusercontent" in url]), 2)
            self.assertFalse(any("/paper/" in url for url in self.calls))
            second = self.sources.search(kind="skill", source_id=sid, limit=1, cursor=first["next_cursor"])
            cold_calls = len(self.calls)
            self.sources.search(kind="skill", source_id=sid, limit=1)
            self.assertEqual(len(self.calls), cold_calls)
            self.assertEqual({first["items"][0]["name"], second["items"][0]["name"]}, {"paper", "data"})
            entry = second["items"][0]
            self.assertEqual(entry["display_name"], "Paper Method")
            self.assertEqual(entry["icon_url"], f"https://raw.githubusercontent.com/team/methods/{self.revision}/skills/.curated/paper/assets/icon.svg")
            # The earlier product cached this same selection before artwork was
            # projected. Refresh it without losing its already resolved identity.
            old = self.sources._entry(entry["entry_id"])
            old.pop("display_name")
            old.pop("icon_url")
            old["_resolved"] = old["entry_id"]
            self.store.db.execute("UPDATE extension_source_entries SET value=? WHERE entry_id=?", (json.dumps(old), old["entry_id"]))
            self.store.db.execute("UPDATE extension_sources SET fetched=0 WHERE source_id=?", (sid,))
            refreshed = self.sources.search(kind="skill", source_id=sid, limit=2)["items"][1]
            self.assertEqual(refreshed["entry_id"], entry["entry_id"])
            self.assertEqual(refreshed["icon_url"], entry["icon_url"])
            self.assertEqual(self.sources._entry(entry["entry_id"])["_resolved"], entry["entry_id"])
            self.assertEqual(len(self.calls), cold_calls)
        self.revision = "b" * 40
        with patch.object(self.sources.cache, "_json_url", side_effect=AssertionError("selected commit must not resolve HEAD")), \
                patch.object(self.sources.cache, "_download", side_effect=self.archive):
            receipt = self.sources.install(entry["entry_id"], "install-selected")
        self.assertEqual(self.store.read("skill", "paper", "resources/reference.txt")["text"], "Complete research resource")
        self.assertEqual(self.store.read("skill", "paper", "assets/icon.svg")["text"], "<svg/>")
        self.assertEqual(receipt["name"], "paper")

    def test_marketplace_metadata_preserves_root_selections_and_kind_cache(self):
        self.skill("skills/first", "first")
        self.skill("skills/second", "second")
        self.files[".claude-plugin/marketplace.json"] = json.dumps({"plugins": [
            {"name": "first-package", "displayName": "First Method", "source": "./", "skills": ["skills/first"],
             "author": {"name": "Research Group"}, "homepage": "https://example.test/method"},
            {"name": "second-package", "source": "./", "skills": ["skills/second"]},
            {"name": "remote-package", "source": {"source": "github", "repo": "other/methods", "ref": "stable"}},
        ]})
        sid = self.sources.add("https://github.com/team/methods")["source"]["source_id"]
        with patch.object(self.sources.cache, "_json_url", side_effect=self.metadata), \
                patch("aros_extensions.source_catalog.urlopen", side_effect=self.raw), \
                patch.object(self.sources.cache, "_download", side_effect=AssertionError("no full archive at discovery")):
            plugins = self.sources.search(kind="plugin", source_id=sid)
            self.assertEqual(len(plugins["items"]), 3)
            self.assertEqual(len([url for url in self.calls if "raw.githubusercontent" in url]), 1)
            first = plugins["items"][0]
            self.assertEqual(first["publisher"], "Research Group")
            self.assertEqual(self.sources._entry(first["entry_id"])["_locator"]["declaration"]["skills"], ["skills/first"])
            remote = self.sources._entry(plugins["items"][2]["entry_id"])["_locator"]["remote_source"]
            self.assertEqual(remote, {"source": "github", "repo": "other/methods", "ref": "stable"})
            skills = self.sources.search(kind="skill", source_id=sid)
            self.assertEqual(len(skills["items"]), 2)
            row = self.store.db.execute("SELECT catalog FROM extension_sources WHERE source_id=?", (sid,)).fetchone()
            catalog = json.loads(row[0])
            skill_fetched = catalog["skill"]["fetched"]
            catalog["plugin"]["fetched"] = 0
            self.store.db.execute("UPDATE extension_sources SET catalog=? WHERE source_id=?", (json.dumps(catalog), sid))
            calls = len(self.calls)
            self.sources.search(kind="plugin", source_id=sid)
            self.assertEqual(len(self.calls), calls)
            current = json.loads(self.store.db.execute("SELECT catalog FROM extension_sources WHERE source_id=?", (sid,)).fetchone()[0])
            self.assertEqual(current["skill"]["fetched"], skill_fetched)
        with patch.object(self.sources.cache, "_download", side_effect=self.archive):
            self.sources.install(first["entry_id"], "install-root-selection")
        self.assertEqual([item["capability_name"] for item in self.store.catalog(kind="skill")["items"]], ["first"])
        self.assertEqual(self.store.read("plugin", "first-package", "skills/second/resources/reference.txt")["text"], "Complete research resource")

    def test_refresh_enumerates_new_metadata_and_preserves_installed_selection(self):
        self.skill("skills/first", "first")
        sid = self.sources.add("https://github.com/team/methods")["source"]["source_id"]
        with patch.object(self.sources.cache, "_json_url", side_effect=self.metadata), \
                patch("aros_extensions.source_catalog.urlopen", side_effect=self.raw), \
                patch.object(self.sources.cache, "_download", side_effect=self.archive):
            original = self.sources.search(kind="skill", source_id=sid)["items"][0]
            installed = self.sources.install(original["entry_id"], "install-original")
            original_text = self.store.read("skill", "first", "SKILL.md", run_id="research")["text"]
            self.skill("skills/second", "second")
            self.revision = "b" * 40
            cached = self.sources.search(kind="skill", source_id=sid)
            self.assertEqual([item["name"] for item in cached["items"]], ["first"])
            self.calls.clear()
            page = self.sources.search(kind="skill", source_id=sid, refresh=True, limit=1)
            following = self.sources.search(kind="skill", source_id=sid, cursor=page["next_cursor"], limit=1)
            self.assertEqual([item["name"] for item in page["items"] + following["items"]], ["first", "second"])
            self.assertNotEqual(page["items"][0]["entry_id"], original["entry_id"])
            self.assertEqual(len([url for url in self.calls if "/commits/" in url]), 1)
            self.assertEqual(self.store.current("skill", "first"), installed)
            self.assertEqual(self.store.read("skill", "first", "SKILL.md", run_id="research")["text"], original_text)
            self.assertEqual(self.sources.install(original["entry_id"], "install-original"), installed)
            fixed = self.sources.add("https://github.com/team/methods/tree/" + "a" * 40)["source"]["source_id"]
            fixed_page = self.sources.search(kind="skill", source_id=fixed, refresh=True)
            self.assertEqual([item["name"] for item in fixed_page["items"]], ["first"])

    def test_refresh_continues_across_sources_and_retains_failed_source_cache(self):
        self.skill("skills/first", "first")
        for source in self.sources.list()["sources"]:
            if source["kind"] != "installed":
                self.sources.remove(source["source_id"])
        healthy = self.sources.add("https://github.com/team/healthy")["source"]["source_id"]
        failing = self.sources.add("https://github.com/team/failing")["source"]["source_id"]
        with patch.object(self.sources.cache, "_json_url", side_effect=self.metadata), \
                patch("aros_extensions.source_catalog.urlopen", side_effect=self.raw):
            self.sources.search(kind="skill", source_id=healthy)
            self.sources.search(kind="skill", source_id=failing)
        self.skill("skills/second", "second")
        self.revision = "b" * 40

        def updated(url, **kwargs):
            if "/team/failing/" in url:
                raise ValueError("Publisher temporarily unavailable")
            return self.metadata(url, **kwargs)

        with patch.object(self.sources.cache, "_json_url", side_effect=updated), \
                patch("aros_extensions.source_catalog.urlopen", side_effect=self.raw):
            page = self.sources.search(kind="skill", refresh=True, limit=1)
            items, errors = list(page["items"]), list(page.get("errors", []))
            while page.get("next_cursor"):
                page = self.sources.search(kind="skill", cursor=page["next_cursor"], limit=1)
                items.extend(page["items"])
                errors.extend(page.get("errors", []))
        self.assertEqual({(item["source"]["source_id"], item["name"]) for item in items},
                         {(healthy, "first"), (healthy, "second"), (failing, "first")})
        self.assertEqual(errors, [{"source_id": failing, "error": "Publisher temporarily unavailable"}])

    def test_refresh_registry_http_cache_and_keep_results_on_source_failure(self):
        count, requests = 1, []

        def registry(url):
            requests.append(url)
            return {"servers": [{"server": {"name": f"org.example/server-{i}", "version": "1"}}
                                for i in range(count)]}

        with patch("aros_extensions.sources._fetch_json", side_effect=registry):
            original = self.sources.search(kind="mcp", source_id="mcp-registry")
            count = 3
            self.assertEqual(self.sources.search(kind="mcp", source_id="mcp-registry"), original)
            page = self.sources.search(kind="mcp", source_id="mcp-registry", refresh=True, limit=1)
            following = self.sources.search(kind="mcp", source_id="mcp-registry", cursor=page["next_cursor"])
            self.assertEqual(len(page["items"] + following["items"]), 3)
            self.assertEqual(len(requests), 2)
        with patch("aros_extensions.sources._fetch_json", side_effect=PackageError("Registry unavailable")):
            retained = self.sources.search(kind="mcp", source_id="mcp-registry", refresh=True)
        self.assertEqual(len(retained["items"]), 3)
        self.assertEqual(retained["errors"], [{"source_id": "mcp-registry", "error": "Registry unavailable"}])

    def test_registry_fixed_page_and_source_boundary_avoid_unrelated_network(self):
        requests = []
        def registry(url):
            requests.append(url)
            self.assertEqual(parse_qs(urlsplit(url).query)["limit"], ["100"])
            return {"servers": [{"server": {"name": f"org.example/server-{i}", "description": "Research",
                                            "version": "1", "title": f"Server {i}"}} for i in range(5)]}
        with patch("aros_extensions.sources._fetch_json", side_effect=registry), \
                patch.object(self.sources, "_catalog", side_effect=AssertionError("unrelated sources must wait for pagination")):
            first = self.sources.search(kind="mcp", limit=2)
            second = self.sources.search(kind="mcp", limit=3, cursor=first["next_cursor"])
            smaller = self.sources.search(kind="mcp", limit=1)
            self.assertEqual(len(requests), 1)
            self.assertEqual(len(first["items"]), 2)
            self.assertEqual(len(second["items"]), 3)
            self.assertEqual(smaller["items"][0]["display_name"], "Server 0")
            self.assertTrue(second["next_cursor"])
            self.sources.remove("openai-skills")
            with self.assertRaisesRegex(PackageError, "search again"):
                self.sources.search(kind="mcp", cursor=second["next_cursor"])


if __name__ == "__main__":
    unittest.main()
