"""The installed plugin supplies a real MCP tool and portable source files."""
from contextlib import closing
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

from aros_extensions import ExtensionStore


PACKAGE = Path(__file__).resolve().parents[1] / "aros_extensions/bundled/plugins/research-library"
RECORDS = [
    {"source": "crossref", "id": "10.1234/example", "title": "A [material] | study & 10%",
     "authors": [{"name": "Zoë Li", "family": "Li", "given": "Zoë", "orcid": "0000-0000-0000-0000"}],
     "published": "2024-03-15", "doi": "10.1234/example", "url": "https://example.org/paper?a=1&b=2",
     "container_title": "Journal of Examples", "volume": "2", "issue": "4", "pages": "10–20",
     "abstract": "Original <abstract> text."},
    {"source": "arxiv", "id": "2401.01234v2", "arxiv_id": "2401.01234v2", "title": "另一份资料",
     "authors": [{"name": "Research Team"}], "published": "2025-02-01", "url": "https://arxiv.org/abs/2401.01234v2"},
    {"source": "notes", "id": "local:3", "title": "Undated </script><script>bad()</script>", "authors": ["A collective"],
     "published": "forthcoming", "original_extra": {"statement": "kept verbatim", "values": [1, None, 3]}}
]


class ResearchLibrary(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.workspace = Path(temporary.name)
        with closing(ExtensionStore(self.workspace / "System/state/extensions", working_root=self.workspace)) as store:
            self.receipt = store.install(PACKAGE, kind="plugin", name="research-library", operation_id="library")
            self.skill = next(item for item in store.catalog(kind="skill")["items"]
                              if item["ref"]["kind"] == "plugin")
        self.installed = self.workspace / "System/plugins/research-library"
        manifest = json.loads((self.installed / "plugin.json").read_text())
        definition = manifest["mcpServers"]["library"]
        self.assertEqual(definition["command"], "${RESEARCH_PYTHON}")
        arguments = [arg.replace("${PACKAGE_ROOT}", str(self.installed)) for arg in definition["args"]]
        self.process = subprocess.Popen([sys.executable, *arguments], cwd=self.workspace,
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.addCleanup(self.close_process)
        self.ordinal = 0

    def close_process(self):
        self.process.stdin.close()
        try:
            self.process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait(timeout=5)
        self.process.stdout.close()
        self.process.stderr.close()

    def request(self, method, params=None):
        self.ordinal += 1
        message = {"jsonrpc": "2.0", "id": self.ordinal, "method": method}
        if params is not None:
            message["params"] = params
        self.process.stdin.write(json.dumps(message, ensure_ascii=False).encode() + b"\n")
        self.process.stdin.flush()
        response = json.loads(self.process.stdout.readline())
        self.assertEqual(response["id"], self.ordinal)
        return response

    def render(self, format, records=RECORDS):
        result = self.request("tools/call", {"name": "library_render", "arguments": {
            "records": records, "format": format, "title": "Research sources · 资料"}})["result"]
        self.assertFalse(result["isError"], result)
        return result["structuredContent"]

    def test_installed_package_exposes_guide_and_callable_tool_without_writing_workspace(self):
        self.assertEqual(self.skill["entrypoint"], "skills/library/SKILL.md")
        self.assertFalse((self.workspace / "Skills/library").exists())
        before = {str(path.relative_to(self.workspace)): path.read_bytes()
                  for path in self.workspace.rglob("*") if path.is_file()}
        initialized = self.request("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                                                  "clientInfo": {"name": "test", "version": "1"}})["result"]
        self.assertEqual(initialized["serverInfo"]["name"], "research-library")
        tools = self.request("tools/list")["result"]["tools"]
        self.assertEqual([tool["name"] for tool in tools], ["library_render"])
        for format, filename in (("markdown", "sources.md"), ("bibtex", "sources.bib"), ("html", "sources.html")):
            output = self.render(format)
            self.assertEqual((output["record_count"], output["filename"]), (3, filename))
        after = {str(path.relative_to(self.workspace)): path.read_bytes()
                 for path in self.workspace.rglob("*") if path.is_file()}
        self.assertEqual(before, after)

    def test_exports_keep_supplied_metadata_unknown_dates_and_exact_original_records(self):
        markdown = self.render("markdown")["content"]
        self.assertIn(r"A \[material\] &#124; study &amp; 10%", markdown)
        self.assertIn("Zoë Li", markdown)
        self.assertIn("forthcoming", markdown)
        bib = self.render("bibtex")["content"]
        self.assertIn("@article{ref1,", bib)
        self.assertIn("author = {Li, Zoë}", bib)
        self.assertIn(r"\& 10\%", bib)
        self.assertIn("number = {4}", bib)
        self.assertIn("eprint = {2401.01234v2}", bib)
        self.assertNotIn("year =", bib.split("@misc{ref3,", 1)[1])
        self.assertIn("published: forthcoming", bib)
        html = self.render("html")["content"]
        embedded = re.search(r'<script type="application/json" id="library-data">(.*?)</script>', html, re.S).group(1)
        self.assertEqual(json.loads(embedded)["records"], RECORDS)
        self.assertNotIn("</script>", embedded)
        self.assertEqual(self.render("html", [])["record_count"], 0)

    def test_bad_call_returns_tool_error_and_server_accepts_next_call(self):
        failure = self.request("tools/call", {"name": "library_render", "arguments": {
            "records": [{"doi": "10.1234/example"}], "format": "html"}})["result"]
        self.assertTrue(failure["isError"])
        self.assertIn("nonempty title", failure["content"][0]["text"])
        self.assertEqual(self.render("markdown")["record_count"], 3)


if __name__ == "__main__":
    unittest.main()
