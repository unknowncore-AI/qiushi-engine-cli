from io import BytesIO
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch

from aros_research.knowledge.model_view import result_view
from aros_research.knowledge.search import SearchProvider, SearchService


class SearchEvidenceTests(TestCase):
    def test_merged_rankings_and_rejected_records_are_distinct(self):
        path = Path(self.enterContext(TemporaryDirectory())) / "knowledge.sqlite"
        scope = {"user_id": "reader", "workspace_id": "project"}
        provider = SearchProvider("crossref", name="catalog")
        rows = [{"DOI": "10.1234/a", "title": ["First"]}, None, {"title": ["No locator"]},
                {"DOI": "10.1234/b"}, {"DOI": "10.1234/a", "title": ["Again"]}]
        reply = BytesIO(json.dumps({"message": {"items": rows}}).encode())
        reply.status = 200
        with patch("aros_research.knowledge.search.open_request", return_value=reply) as send:
            evidence = SearchService(path, [provider]).search("records", scope=scope, operation_id="lookup")
            self.assertEqual(SearchService(path, [provider]).get("lookup", scope=scope), evidence)
            send.assert_called_once()
        item, = evidence["results"]
        self.assertEqual(item["sources"], ["catalog"])
        self.assertEqual([hit["rank"] for hit in item["discovery"]], [1, 5])
        view = result_view("search", evidence)
        report, = view["providers"]
        self.assertEqual(report["status"], "partial")
        self.assertEqual(view["merged_results"], 1)
        self.assertEqual(report["dropped_results"], 3)
        self.assertEqual(report["drop_reasons"], {"invalid_record": 1, "no_valid_url": 1, "missing_title": 1})

    def test_late_first_query_does_not_change_an_existing_provider_receipt(self):
        path = Path(self.enterContext(TemporaryDirectory())) / "knowledge.sqlite"
        scope = {"user_id": "reader", "workspace_id": "project"}
        provider = SearchProvider("crossref")
        service = SearchService(path, [provider])
        service.prepare(queries=["early", "later"], scope=scope, operation_id="sequence")
        attempt = service._attempt

        def defer_first(key, config, request, *, wait):
            if request["query_index"] != 0:
                attempt(key, config, request, wait=wait)

        def respond(*args, **kwargs):
            response = BytesIO(b'{"message":{"items":[{"DOI":"10.1234/a","title":["Entry"]}]}}')
            response.status = 200
            return response

        with patch("aros_research.knowledge.search.open_request", side_effect=respond) as send:
            with patch.object(service, "_attempt", side_effect=defer_first):
                early = service.resume("sequence", scope=scope)
            final = SearchService(path, [provider]).resume("sequence", scope=scope)
        self.assertEqual(send.call_count, 2)
        self.assertEqual(early["status"], "pending")
        self.assertEqual(final["status"], "completed")
        self.assertEqual(early["providers"][1], final["providers"][1])
        self.assertEqual(final["merged_results"], 1)
        self.assertEqual([hit["query_index"] for hit in final["results"][0]["discovery"]], [0, 1])
