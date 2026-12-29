"""Offline request failures retain their response and the next usable request."""
from contextlib import contextmanager
import importlib.util
import json
from pathlib import Path
from queue import Queue
import subprocess
import sys
import threading
import unittest
from unittest.mock import patch

BUNDLED = Path(__file__).resolve().parents[1] / "aros_extensions/bundled"


@contextmanager
def peer(package, code, *arguments):
    process = subprocess.Popen([sys.executable, "-B", "-c", code, str(package), *arguments],
                               stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                               text=True, encoding="utf-8")
    responses = Queue()
    def collect():
        for line in process.stdout:
            responses.put(line)
    reader = threading.Thread(target=collect, daemon=True)
    reader.start()

    def call(ident, method, params=None):
        process.stdin.write(json.dumps({"jsonrpc": "2.0", "id": ident, "method": method,
                                       "params": params or {}}) + "\n")
        process.stdin.flush()
        return json.loads(responses.get(timeout=2))

    try:
        yield call
    finally:
        process.terminate()
        try:
            process.wait(timeout=3)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
        reader.join(timeout=2)
        for stream in (process.stdin, process.stdout, process.stderr):
            stream.close()


class McpRequestErrors(unittest.TestCase):
    def test_sources_http_and_unexpected_failures_reply_and_keep_peer_usable(self):
        code = '''import asyncio, io, sys
from http.client import HTTPResponse
from types import SimpleNamespace
sys.path.insert(0, sys.argv[1])
import server, sources
sources.Sources.configuration = lambda *args: ({}, "https://offline.invalid", "Fixture/1.0")
def response(*args, **kwargs):
    if sys.argv[2] == "unexpected":
        raise RuntimeError("offline unexpected failure")
    payload = (b"HTTP/1.1 200 OK\\r\\nTransfer-Encoding: chunked\\r\\n\\r\\n5\\r\\nab"
               if sys.argv[2] == "truncated" else b"invalid-status\\r\\n\\r\\n")
    value = HTTPResponse(SimpleNamespace(makefile=lambda *args: io.BytesIO(payload)))
    value.begin()
    return value
sources.urlopen = response
asyncio.run(server.serve(connection_file="unused"))
'''
        for case, expected in (("truncated", "network_error"), ("status", "network_error"),
                               ("unexpected", "internal_error")):
            with self.subTest(case=case), peer(BUNDLED / "mcp/research-sources", code, case) as call:
                failed = call(1, "tools/call", {"name": "crossref_doi", "arguments": {"doi": "10.1234/offline"}})
                self.assertEqual(failed["id"], 1)
                self.assertTrue(failed["result"]["isError"])
                self.assertEqual(failed["result"]["structuredContent"]["error"]["code"], expected)
                self.assertEqual(call(2, "ping"), {"jsonrpc": "2.0", "id": 2, "result": {}})

    def test_library_unexpected_renderer_failure_does_not_end_peer(self):
        code = '''import sys
sys.path.insert(0, sys.argv[1])
import server
def broken(**kwargs):
    raise RuntimeError("offline renderer failure")
server.render = broken
server.main()
'''
        with peer(BUNDLED / "plugins/research-library", code) as call:
            failed = call(1, "tools/call", {"name": "library_render", "arguments": {
                "records": [{"title": "Fixture"}], "format": "markdown"}})
            self.assertEqual(failed["id"], 1)
            self.assertTrue(failed["result"]["isError"])
            self.assertIn("offline renderer failure", failed["result"]["content"][0]["text"])
            self.assertEqual(call(2, "ping"), {"jsonrpc": "2.0", "id": 2, "result": {}})

    def test_cancelled_arxiv_waiter_does_not_reserve_an_unsent_request(self):
        spec = importlib.util.spec_from_file_location("gate_sources", BUNDLED / "mcp/research-sources/sources.py")
        sources = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(sources)
        source = sources.Sources(connection_file="unused")
        source.arxiv_next = 100.0
        cancelled = threading.Event()
        cancelled.set()
        with patch.object(source, "configuration", return_value=({}, "https://offline.invalid", "Fixture/1.0")), \
             patch.object(sources.time, "monotonic", return_value=99.0), patch.object(sources, "urlopen") as network:
            with self.assertRaises(sources.SourceError) as caught:
                source.request("arxiv", "", {}, cancelled=cancelled)
        self.assertEqual(caught.exception.error["code"], "cancelled")
        self.assertEqual(source.arxiv_next, 100.0)
        self.assertEqual(network.call_count, 0)


if __name__ == "__main__":
    unittest.main()
