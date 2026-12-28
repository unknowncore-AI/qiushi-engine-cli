from dataclasses import replace
from email.utils import formatdate
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.parse import parse_qs, urlsplit

from aros_research.knowledge import search_providers
from aros_research.knowledge.search import SearchProvider, SearchService


class SourceRequestTests(TestCase):
    def test_catalog_page_requests_only_the_metadata_it_reads(self):
        source = SearchProvider("datacite")
        request = search_providers.request(source, "phase boundary", 10, "", {})
        query = parse_qs(urlsplit(request.full_url).query)
        self.assertEqual(query["page[size]"], ["10"])
        self.assertEqual(set(query["fields[dois]"][0].split(",")),
                         {"doi", "titles", "descriptions", "creators", "publicationYear", "types"})

    def test_aliases_share_the_latest_recovery_time_without_blocking_another_key(self):
        root = Path(self.enterContext(TemporaryDirectory())) / "knowledge.sqlite"
        source = SearchProvider("exa", api_key="first")
        instant = 1_800_000_000
        wait = formatdate(instant + 20, usegmt=True)

        def limited(*args, **kwargs):
            raise HTTPError(source.endpoint, 429, "Retry later", {"Retry-After": wait}, None)

        def attempt(provider, operation):
            service = SearchService(root, [provider])
            response = service.search("evidence", scope={"user_id": "user", "workspace_id": operation},
                                      operation_id=operation)
            return response["providers"][0]

        with patch("aros_research.knowledge.search.open_request", side_effect=limited) as send, \
                patch("time.time", return_value=instant) as clock:
            self.assertEqual(attempt(source, "a")["error"]["http_status"], 429)
            clock.return_value += 5
            paused = attempt(replace(source, name="alias"), "b")
            self.assertTrue(paused["deferred"])
            self.assertEqual(paused["error"], {"code": "provider_cooldown", "retry_after_seconds": 15})
            self.assertEqual(send.call_count, 1)
            self.assertEqual(attempt(replace(source, api_key="second"), "c")["error"]["http_status"], 429)
            clock.return_value += 15
            self.assertEqual(attempt(source, "d")["error"]["http_status"], 429)
            self.assertEqual(send.call_count, 3)
