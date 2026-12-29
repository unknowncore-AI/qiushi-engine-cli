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
        report, = result_view("search", evidence)["providers"]
        self.assertEqual(report["status"], "partial")
        self.assertEqual(report["merged_results"], 1)
        self.assertEqual(report["dropped_results"], 3)
        self.assertEqual(report["drop_reasons"], {"invalid_record": 1, "no_valid_url": 1, "missing_title": 1})
