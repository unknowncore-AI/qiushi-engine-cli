"""Source metadata, continuations and real stdio/Host boundaries; no model calls."""
import asyncio
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import importlib.util
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import io
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit
from urllib.request import Request, urlopen

PACKAGE = Path(__file__).resolve().parents[1] / "aros_extensions/bundled/mcp/research-sources"
spec = importlib.util.spec_from_file_location("research_sources", PACKAGE / "sources.py")
sources = importlib.util.module_from_spec(spec)
spec.loader.exec_module(sources)

WORK = {"DOI": "10.1234/example", "title": ["Measured <i>signals</i>"],
        "author": [{"given": "Ada", "family": "Lovelace", "ORCID": "https://orcid.org/example"}, {"name": "Observatory"}],
        "published": {"date-parts": [[2024]]}, "URL": "https://publisher.example/paper", "container-title": ["Journal"],
        "abstract": "<jats:p>First <jats:italic>result</jats:italic>.</jats:p>"}
ATOM = b'''<feed xmlns="http://www.w3.org/2005/Atom" xmlns:o="http://a9.com/-/spec/opensearch/1.1/" xmlns:x="http://arxiv.org/schemas/atom">
<o:totalResults>2</o:totalResults><entry><id>http://arxiv.org/abs/1234.5678v2</id>
<title> A preprint\n result </title><author><name>A. Researcher</name></author>
<published>2024-01-02T00:00:00Z</published><summary>Actual source summary.</summary>
<link rel="alternate" href="https://arxiv.org/abs/1234.5678v2"/>
<link title="pdf" href="https://arxiv.org/pdf/1234.5678v2"/><x:doi>10.1234/example</x:doi></entry></feed>'''


def connection(workspace, base):
    path = workspace / "System/connections/research-sources.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps({"version": 1, "crossref": {"base_url": base, "mailto": "reader@example.org"},
                               "arxiv": {"base_url": base + "/arxiv"}, "user_agent": "ResearchSources/1.0"}), encoding="utf-8")
    return path


@contextmanager
def upstream(*, arxiv_release=None):
    received = []
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass
        def do_GET(self):
            parsed = urlsplit(self.path)
            query = parse_qs(parsed.query)
            received.append((parsed.path, query, time.monotonic(), self.headers.get("User-Agent")))
            if parsed.path == "/limited/works":
                self.send_response(429)
                self.send_header("Retry-After", "7")
                self.end_headers()
                return
            if parsed.path == "/broken":
                body = b"invalid XML"
            elif parsed.path == "/arxiv":
                if arxiv_release is not None and not arxiv_release.wait(5):
                    self.send_error(504)
                    return
                body = ATOM
            elif parsed.path.startswith("/works/"):
                body = json.dumps({"message": WORK}).encode()
            else:
                body = json.dumps({"message": {"items": [WORK], "total-results": 2, "next-cursor": "page+two/="}}).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_port}", received
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def load_server():
    spec = importlib.util.spec_from_file_location("sources_server", PACKAGE / "server.py")
    server = importlib.util.module_from_spec(spec)
    with patch.object(sys, "path", sys.path.copy()):
        spec.loader.exec_module(server)
    return server


class ResearchSourcesTests(unittest.TestCase):
    def test_stdio_control_works_while_network_executor_is_saturated(self):
        server = load_server()
        called, release = [], threading.Event()

        def tool(**arguments):
            called.append(arguments)
            return {"source": "fixture", "items": []}

        async def scenario():
            loop = asyncio.get_running_loop()
            loop.set_default_executor(ThreadPoolExecutor(max_workers=1))
            occupied = loop.run_in_executor(None, release.wait)
            read_fd, write_fd = os.pipe()
            with os.fdopen(read_fd, "rb") as reader, os.fdopen(write_fd, "wb", buffering=0) as writer:
                output = io.BytesIO()
                fake = SimpleNamespace(**{item["name"]: tool for item in server.TOOLS})
                streams = SimpleNamespace(stdin=SimpleNamespace(buffer=reader), stdout=SimpleNamespace(buffer=output))
                with patch.object(server, "Sources", return_value=fake), patch.object(server, "sys", streams):
                    task = asyncio.create_task(server.serve(Path(".")))
                    for message in (
                        {"id": 1, "method": "tools/call", "params": {"name": "crossref_search", "arguments": {"query": "queued"}}},
                        {"id": 2, "method": "ping"},
                        {"method": "notifications/cancelled", "params": {"requestId": 1}},
                        {"id": 3, "method": "ping"},
                    ):
                        writer.write(json.dumps(message).encode() + b"\n")
                    try:
                        async def pings():
                            while {item["id"] for item in map(json.loads, output.getvalue().splitlines())} != {2, 3}:
                                await asyncio.sleep(.01)
                        await asyncio.wait_for(pings(), timeout=1)
                        release.set()
                        await occupied
                        await asyncio.sleep(.01)
                        self.assertEqual(called, [], "cancelled queued tool must not start")
                    finally:
                        release.set()
                        writer.close()
                        await asyncio.wait_for(task, timeout=2)
        asyncio.run(scenario())

    def test_queued_arxiv_calls_preserve_order_and_leave_crossref_available(self):
        server = load_server()
        release = threading.Event()

        async def scenario(workspace, received):
            asyncio.get_running_loop().set_default_executor(ThreadPoolExecutor(max_workers=2))
            read_fd, write_fd = os.pipe()
            with os.fdopen(read_fd, "rb") as reader, os.fdopen(write_fd, "wb", buffering=0) as writer:
                output = io.BytesIO()
                streams = SimpleNamespace(stdin=SimpleNamespace(buffer=reader), stdout=SimpleNamespace(buffer=output))

                def send(message):
                    writer.write(json.dumps(message).encode() + b"\n")

                async def wait_until(ready):
                    while not ready():
                        await asyncio.sleep(.01)

                def replies():
                    return [json.loads(line) for line in output.getvalue().splitlines()]

                with patch.object(server, "sys", streams):
                    task = asyncio.create_task(server.serve(workspace))
                    try:
                        for ident in range(1, 5):
                            send({"id": ident, "method": "tools/call", "params": {
                                "name": "arxiv_search", "arguments": {"query": str(ident)}}})
                        await asyncio.wait_for(wait_until(lambda: received), timeout=1)
                        send({"id": 5, "method": "tools/call", "params": {
                            "name": "crossref_search", "arguments": {"query": "independent"}}})
                        await asyncio.wait_for(wait_until(replies), timeout=1)
                        self.assertEqual(replies()[0]["result"]["structuredContent"]["source"], "crossref")
                        for ident in (1, 2):
                            send({"method": "notifications/cancelled", "params": {"requestId": ident}})
                        send({"id": 6, "method": "ping"})
                        await asyncio.wait_for(wait_until(lambda: len(replies()) == 2), timeout=1)
                        release.set()
                        await asyncio.wait_for(wait_until(lambda: len(replies()) >= 4), timeout=8)
                    finally:
                        release.set()
                        writer.close()
                        await asyncio.wait_for(task, timeout=2)
                self.assertEqual([reply["id"] for reply in replies()], [5, 6, 3, 4])
                self.assertEqual([reply["result"]["structuredContent"]["query"] for reply in replies()[2:]], ["3", "4"])
                arxiv = [entry for entry in received if entry[0] == "/arxiv"]
                self.assertEqual([entry[1]["search_query"] for entry in arxiv], [["1"], ["3"], ["4"]])
                for first, second in zip(arxiv, arxiv[1:]):
                    self.assertGreaterEqual(second[2] - first[2], 2.95)

        with tempfile.TemporaryDirectory() as temporary, upstream(arxiv_release=release) as (base, received):
            workspace = Path(temporary)
            connection(workspace, base)
            asyncio.run(scenario(workspace, received))

    def test_crossref_records_exact_continuation_and_live_connection(self):
        with tempfile.TemporaryDirectory() as temporary, upstream() as (base, received):
            workspace = Path(temporary)
            path = connection(workspace, base)
            reader = sources.Sources(workspace)
            first = reader.crossref_search("measured signals", limit=1)
            item = first["items"][0]
            self.assertEqual((item["title"], item["published"]), ("Measured signals", "2024"))
            self.assertEqual(item["authors"][1], {"name": "Observatory"})
            self.assertNotIn("abstract", item)
            reader.crossref_search(**first["next"])
            self.assertEqual(received[1][1]["cursor"], ["page+two/="])
            self.assertEqual(received[0][1]["mailto"], ["reader@example.org"])
            doi = reader.crossref_doi("https://doi.org/10.1234/example", include_abstract=True)
            self.assertEqual(doi["items"][0]["abstract"], "First result.")
            self.assertIsNone(doi["next"])
            before = len(received)
            config = json.loads(path.read_text())
            config["crossref"]["base_url"] = base + "/limited"
            path.write_text(json.dumps(config))
            with self.assertRaises(sources.SourceError) as raised:
                reader.crossref_search("limit")
            self.assertEqual(raised.exception.error["http_status"], 429)
            self.assertEqual(raised.exception.error["retry_after"], "7")
            self.assertEqual(len(received), before + 1)  # No automatic second request.

    def test_arxiv_versions_paging_spacing_and_invalid_feed(self):
        with tempfile.TemporaryDirectory() as temporary, upstream() as (base, received):
            workspace = Path(temporary)
            path = connection(workspace, base)
            reader = sources.Sources(workspace)
            page = reader.arxiv_search("ti:result", limit=1, include_abstract=True)
            self.assertEqual(page["items"][0]["arxiv_id"], "1234.5678v2")
            self.assertEqual(page["items"][0]["abstract"], "Actual source summary.")
            self.assertEqual(page["next"]["start"], 1)
            second = reader.arxiv_search(**page["next"])
            self.assertIsNone(second["next"])
            self.assertGreaterEqual(received[1][2] - received[0][2], 2.95)
            self.assertEqual(received[1][1]["start"], ["1"])
            config = json.loads(path.read_text())
            config["arxiv"]["base_url"] = base + "/broken"
            path.write_text(json.dumps(config))
            with self.assertRaises(sources.SourceError) as raised:
                sources.Sources(workspace).arxiv_search("ti:result")
            self.assertEqual(raised.exception.error["code"], "invalid_response")

    def test_stdio_discovery_is_offline_and_missing_connection_is_tool_error(self):
        with tempfile.TemporaryDirectory() as temporary, upstream() as (base, received):
            workspace = Path(temporary)
            process = subprocess.Popen([sys.executable, "-B", str(PACKAGE / "server.py"), "--workspace", str(workspace)],
                                       stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, encoding="utf-8")
            try:
                def call(ident, method, params=None):
                    process.stdin.write(json.dumps({"jsonrpc": "2.0", "id": ident, "method": method, "params": params or {}}) + "\n")
                    process.stdin.flush()
                    response = json.loads(process.stdout.readline())
                    self.assertEqual(response["id"], ident)
                    return response["result"]
                self.assertEqual(call(1, "initialize")["serverInfo"]["name"], "research-sources")
                self.assertEqual({item["name"] for item in call(2, "tools/list")["tools"]},
                                 {"crossref_search", "crossref_doi", "arxiv_search"})
                failed = call(3, "tools/call", {"name": "crossref_search", "arguments": {"query": "signals"}})
                self.assertTrue(failed["isError"])
                self.assertEqual(failed["structuredContent"]["error"]["code"], "configuration")
                self.assertLess(len(failed["content"][0]["text"]), 100)
                self.assertNotIn("System/connections", failed["content"][0]["text"])
                self.assertEqual(list(workspace.iterdir()), [])
                connection(workspace, base)
                result = call(4, "tools/call", {"name": "crossref_doi", "arguments": {"doi": "10.1234/example"}})
                self.assertFalse(result["isError"])
                self.assertEqual(result["structuredContent"]["items"][0]["title"], "Measured signals")
                self.assertLess(len(result["content"][0]["text"]), 100)
                self.assertNotIn("Measured signals", result["content"][0]["text"])
                self.assertEqual(len(received), 1)
            finally:
                process.stdin.close()
                process.wait(timeout=10)
                process.stdout.close()
                process.stderr.close()


@unittest.skipUnless(os.environ.get("AROS_HOST_BINARY") and os.environ.get("AROS_TEST_PUBLIC_SOURCES"),
                     "explicit actual Host + public API check")
class NativeSourcesTests(unittest.TestCase):
    def test_installed_stdio_mcp_calls_public_crossref_and_arxiv(self):
        from aros_extensions import ExtensionStore, workspace_store
        with tempfile.TemporaryDirectory(prefix="research-sources-host-") as temporary:
            workspace = Path(temporary) / "Research"
            workspace.mkdir()
            path = connection(workspace, "https://api.crossref.org")
            config = json.loads(path.read_text())
            config["crossref"].pop("mailto")
            config["arxiv"]["base_url"] = "https://export.arxiv.org/api/query"
            path.write_text(json.dumps(config))
            store = ExtensionStore(workspace_store(workspace), working_root=workspace)
            try:
                installed = store.install(PACKAGE, kind="mcp", name="research-sources", operation_id="install")
            finally:
                store.close()
            with socket.socket() as listener:
                listener.bind(("127.0.0.1", 0))
                port = listener.getsockname()[1]
            environment = {key: value for key, value in os.environ.items() if not key.startswith("AROS_")}
            environment["AROS_RESEARCH_PYTHON"] = sys.executable
            log = (Path(temporary) / "host.log").open("w")
            host = subprocess.Popen([os.environ["AROS_HOST_BINARY"], "--listen", f"127.0.0.1:{port}",
                                     "--data-dir", str(Path(temporary) / "state"), "--workspace", str(workspace)],
                                    env=environment, stdout=log, stderr=log)
            receipts = {}
            def http(path, body=None):
                data = json.dumps(body).encode() if body is not None else None
                with urlopen(Request(f"http://127.0.0.1:{port}" + path, data=data,
                                     headers={"Content-Type": "application/json"}), timeout=40) as response:
                    return json.load(response)
            try:
                for _ in range(100):
                    try:
                        http("/health")
                        break
                    except OSError:
                        self.assertIsNone(host.poll(), (Path(temporary) / "host.log").read_text())
                        time.sleep(.05)
                active = http("/v1/mcp/packages/activate", {"kind": "mcp", "name": "research-sources", "revision": installed["revision"]})
                server = active["server_ids"][0]
                discovered = http(f"/v1/mcp/servers/{server}/discover", {})
                self.assertEqual(len(discovered["registered_tools"]), 3)
                queries = [("crossref_search", {"query": "quantum measurement", "limit": 1}),
                           ("crossref_doi", {"doi": "10.1038/nphys1170"}),
                           ("arxiv_search", {"query": "id:1706.03762", "limit": 1, "include_abstract": True})]
                for name, arguments in queries:
                    receipt = http(f"/v1/mcp/servers/{server}/requests", {"invocation_id": name,
                                   "method": "tools/call", "params": {"name": name, "arguments": arguments}})
                    receipts[name] = receipt
                    self.assertEqual(receipt["status"], "completed", receipt)
                    self.assertFalse(receipt["result"].get("isError"), receipt)
                    record = receipt["result"]["structuredContent"]["items"][0]
                    self.assertTrue(record["title"] and record["authors"] and record["url"], record)
                self.assertEqual(receipts["crossref_doi"]["result"]["structuredContent"]["items"][0]["doi"], "10.1038/nphys1170")
                self.assertIn("Attention", receipts["arxiv_search"]["result"]["structuredContent"]["items"][0]["title"])
                self.assertEqual(http("/v1/runs"), [])
            finally:
                if destination := os.environ.get("AROS_TEST_EVIDENCE"):
                    Path(destination).write_text(json.dumps(receipts, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
                host.terminate()
                host.wait(timeout=15)
                log.close()


if __name__ == "__main__":
    unittest.main()
