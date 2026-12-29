import json
from io import BytesIO
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit

from aros_research.knowledge.search import SearchProvider, SearchService


class SearchPageTests(TestCase):
    def test_resume_reduces_only_the_oversized_catalog_page_and_keeps_its_interval(self):
        root = Path(self.enterContext(TemporaryDirectory())) / "knowledge.sqlite"
        sources = [SearchProvider("datacite", min_interval=1, max_response_bytes=400),
                   SearchProvider("crossref")]
        scope = {"user_id": "user", "workspace_id": "project"}
        calls = []

        def send(request, **kwargs):
            params = parse_qs(urlsplit(request.full_url).query)
            if "rows" in params:
                calls.append("crossref")
                data = {"message": {"items": [{"DOI": "10.1103/one", "title": ["Reference"]}]}}
            else:
                size = int(params["page[size]"][0])
                calls.append(size)
                data = {"data": [{"id": f"10.1103/data{i}", "attributes": {"titles": [
                    {"title": "Spectral data " + "a" * 90}]}} for i in range(size)]}
            response = BytesIO(json.dumps(data).encode())
            response.status = 200
            return response

        with patch("aros_research.knowledge.search.open_request", side_effect=send), \
                patch("time.time", return_value=1_800_000_000) as now:
            service = SearchService(root, sources)
            service.prepare("spectrum", operation_id="page", limit=8, scope=scope)
            first = service.resume("page", scope=scope)
            self.assertEqual(first["status"], "pending")
            self.assertEqual(first["results"][0]["title"], "Reference")
            self.assertCountEqual(calls, [8, "crossref"])
            for size in (4, 2):
                now.return_value += 1
                result = SearchService(root, sources).resume("page", scope=scope)
                self.assertEqual(calls[-1], size)
            self.assertEqual(result["status"], "partial")
            self.assertEqual(result["providers"][0]["page_sizes"], [8, 4, 2])
            self.assertEqual(len(result["results"]), 3)
            self.assertEqual(SearchService(root, sources).resume("page", scope=scope), result)
            self.assertCountEqual(calls, [8, 4, 2, "crossref"])

    def test_one_oversized_record_stops_and_paid_search_is_not_repeated(self):
        root = Path(self.enterContext(TemporaryDirectory())) / "knowledge.sqlite"
        scope = {"user_id": "user", "workspace_id": "project"}

        def large(*args, **kwargs):
            response = BytesIO(b"x" * 201)
            response.status = 200
            return response

        for source, sizes in [(SearchProvider("datacite", max_response_bytes=200), [5, 2, 1]),
                              (SearchProvider("exa", api_key="fixture", max_response_bytes=200), [5])]:
            with patch("aros_research.knowledge.search.open_request", side_effect=large) as send:
                report = SearchService(root, [source]).search("spectrum", scope=scope, operation_id=source.kind)
                self.assertEqual(report["status"], "failed")
                self.assertEqual(report["providers"][0]["error"]["code"], "response_limit")
                self.assertEqual(send.call_count, len(sizes))
                if len(sizes) > 1:
                    self.assertEqual(report["providers"][0]["page_sizes"], sizes)
