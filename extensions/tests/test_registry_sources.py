"""Registry metadata reaches the existing installer without executing packages."""
from contextlib import closing
from pathlib import Path
import json
import tempfile
import unittest
from urllib.parse import parse_qs, urlsplit

from aros_extensions import ExtensionStore
from aros_extensions.layout import STORE_PATH
from aros_extensions.packages import PackageError
from aros_extensions.registry import (
    RegistrySource, direct_remote, inspect_registry_entry, materialize_mcp,
)


class RegistrySourceTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def test_registry_page_uses_latest_and_preserves_opaque_cursor(self):
        calls = []
        server = {"name": "io.github.example/papers", "description": "Read full research papers",
                  "version": "1.2.0", "remotes": [{"type": "streamable-http", "url": "https://papers.example/mcp"}]}
        def fetch(url):
            calls.append(url)
            return {"servers": [
                {"server": server},
                {"server": {**server, "name": "io.github.example/deleted"},
                 "_meta": {"io.modelcontextprotocol.registry/official": {"status": "deleted"}}},
            ], "metadata": {"nextCursor": "next/+?=cursor"}}
        registry = RegistrySource("https://registry.example/v0.1/servers", fetch_json=fetch)
        page = registry.search("papers", cursor="original/+?=", limit=2)
        self.assertEqual(parse_qs(urlsplit(calls[0]).query),
                         {"version": ["latest"], "limit": ["2"], "search": ["papers"], "cursor": ["original/+?="]})
        self.assertEqual(len(page["items"]), 1)
        self.assertEqual(page["next_cursor"], "next/+?=cursor")
        entry = page["items"][0]
        self.assertEqual(entry["_registry"], server)
        self.assertIn("io.github.example%2Fpapers/versions/1.2.0", entry["url"])
        self.assertEqual(entry["entry_id"], registry.entry(server)["entry_id"])

    def test_direct_remote_import_uses_original_package_store(self):
        server = direct_remote("https://learn.microsoft.com/api/mcp")
        inspection = inspect_registry_entry(server)
        self.assertEqual(inspection["components"], ["mcp"])
        self.assertEqual(inspection["requirements"][0]["default"], "none")
        materialize_mcp(server, self.root / "source", "microsoft-learn")
        workspace = self.root / "Research"
        workspace.mkdir()
        with closing(ExtensionStore(workspace / STORE_PATH, working_root=workspace)) as store:
            receipt = store.install(self.root / "source", kind="mcp", name="microsoft-learn", operation_id="external-install")
            manifest = json.loads(store.read("mcp", "microsoft-learn", "manifest.json")["text"])
            self.assertEqual(manifest["mcpServers"]["server"],
                             {"transport": "streamable_http", "url": "https://learn.microsoft.com/api/mcp"})
            self.assertEqual(receipt["name"], "microsoft-learn")
        self.assertNotIn("oauth", manifest["mcpServers"]["server"])

    def test_remote_variables_and_bearer_reference_retain_conditions(self):
        server = {"name": "org.example/research", "version": "3.1", "remotes": [{
            "type": "streamable-http", "url": "https://{region}.example/mcp",
            "variables": {"region": {"description": "Research region", "isRequired": True, "choices": ["eu", "us"]}},
            "headers": [{"name": "Authorization", "value": "Bearer {token}", "variables": {
                "token": {"isSecret": True, "isRequired": True, "description": "Account token"}}},
                {"name": "X-Region", "description": "Service region", "default": "us-east-1", "choices": ["us-east-1", "eu-west-1"]}],
        }]}
        inputs = inspect_registry_entry(server)["requirements"]
        self.assertEqual([item["name"] for item in inputs], ["region", "token", "X-Region"])
        self.assertFalse(inputs[2]["secret"])
        self.assertEqual(inputs[2]["default"], "us-east-1")
        self.assertTrue(inputs[1]["secret"])
        with self.assertRaisesRegex(PackageError, "requires region"):
            materialize_mcp(server, self.root / "missing", "research")
        with self.assertRaisesRegex(PackageError, "credential reference"):
            materialize_mcp(server, self.root / "literal", "research", {"region": "eu", "token": "raw-secret"})
        self.assertFalse((self.root / "literal").exists())
        manifest = materialize_mcp(server, self.root / "valid", "research", {"region": "eu", "token": "env:RESEARCH_TOKEN"})
        self.assertEqual(manifest["mcpServers"]["server"], {
            "transport": "streamable_http", "url": "https://eu.example/mcp",
            "headers": {"Authorization": {"reference": "env:RESEARCH_TOKEN", "prefix": "Bearer "}},
            "static_headers": {"X-Region": "us-east-1"},
        })
        with closing(ExtensionStore(self.root / "store")) as store:
            store.install(self.root / "valid", kind="mcp", name="research", operation_id="header-reference")

    def test_oauth_is_explicit_and_uses_existing_oauth_configuration(self):
        server = direct_remote("https://research.example/mcp")
        manifest = materialize_mcp(server, self.root / "oauth", "research", {"authentication": "oauth"})
        self.assertEqual(manifest["mcpServers"]["server"]["oauth"], {})
        with self.assertRaisesRegex(PackageError, "query or fragment"):
            direct_remote("https://research.example/mcp?api_key=not-a-public-package")

    def test_packaged_stdio_runtime_arguments_pinning_and_docker_environment(self):
        shared = {"transport": {"type": "stdio"}, "version": "2.4.0",
                  "environmentVariables": [{"name": "API_KEY", "isSecret": True, "isRequired": True},
                                             {"name": "REGION", "default": "eu"}],
                  "packageArguments": [{"type": "named", "name": "--workspace", "valueHint": "workspace", "isRequired": True}]}
        packages = [
            {**shared, "registryType": "npm", "identifier": "@example/research", "registryBaseUrl": "https://registry.npmjs.org",
             "runtimeArguments": [{"type": "positional", "value": "--quiet"}]},
            {**shared, "registryType": "pypi", "identifier": "research-mcp", "registryBaseUrl": "https://pypi.org"},
            {**shared, "registryType": "oci", "identifier": "ghcr.io/example/research", "runtimeHint": "docker"},
        ]
        server = {"name": "org.example/research", "version": "2.4.0", "packages": packages}
        configuration = {"API_KEY": "connection:account", "workspace": "Documents/research notes"}
        with self.assertRaisesRegex(PackageError, "credential reference"):
            materialize_mcp(server, self.root / "raw-key", "research", {"API_KEY": "literal-api-key", "workspace": "."})
        self.assertFalse((self.root / "raw-key").exists())
        inputs = inspect_registry_entry(server)["requirements"]
        self.assertEqual(inputs[0]["name"], "connection")
        self.assertEqual(len(inputs[0]["choices"]), 3)
        for choice in inputs[0]["choices"]:
            manifest = materialize_mcp(server, self.root / choice.split(" · ")[0], "research", {**configuration, "connection": choice})
            config = manifest["mcpServers"]["server"]
            with closing(ExtensionStore(self.root / ("store-" + choice.split(" · ")[0]))) as store:
                receipt = store.install(self.root / choice.split(" · ")[0], kind="mcp", name="research", operation_id="registry-install")
                self.assertEqual(receipt["name"], "research")
            self.assertEqual(config["env_refs"]["API_KEY"]["reference"], "connection:account")
            self.assertEqual(config["env"], {"REGION": "eu"})
            self.assertEqual(config["args"][-2:], ["--workspace", "Documents/research notes"])
            if choice.startswith("npm"):
                self.assertEqual(config["command"], "npx")
                self.assertIn("@example/research@2.4.0", config["args"])
                self.assertIn("--quiet", config["args"])
            elif choice.startswith("pypi"):
                self.assertEqual(config["command"], "uvx")
                self.assertIn("research-mcp==2.4.0", config["args"])
                self.assertIn("https://pypi.org/simple", config["args"])
            else:
                self.assertEqual(config["command"], "docker")
                self.assertEqual(config["args"][:3], ["run", "--rm", "-i"])
                self.assertIn("ghcr.io/example/research:2.4.0", config["args"])
                self.assertIn("API_KEY", config["args"])
                self.assertNotIn("connection:account", config["args"])

    def test_remote_preferred_and_unsupported_local_transport_is_not_run(self):
        server = direct_remote("https://research.example/mcp")
        server["packages"] = [{"registryType": "npm", "identifier": "@example/server", "transport": {"type": "streamable-http"}}]
        details = inspect_registry_entry(server)
        self.assertIn("local streamable-http server supervision", details["unsupported_components"][0])
        manifest = materialize_mcp(server, self.root / "remote", "research")
        self.assertEqual(manifest["mcpServers"]["server"]["transport"], "streamable_http")
        with self.assertRaisesRegex(PackageError, "sse"):
            inspect_registry_entry({"remotes": [{"type": "sse", "url": "https://research.example/sse"}]})
        with self.assertRaisesRegex(PackageError, "Secret command argument"):
            materialize_mcp({"packages": [{"registryType": "npm", "identifier": "research", "transport": {"type": "stdio"},
                "packageArguments": [{"type": "named", "name": "--token", "isSecret": True, "isRequired": True}]}]},
                self.root / "unsupported", "research", {"--token": "env:API_TOKEN"})
        self.assertFalse((self.root / "unsupported").exists())


if __name__ == "__main__":
    unittest.main()
