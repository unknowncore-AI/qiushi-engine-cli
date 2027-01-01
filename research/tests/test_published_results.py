import unittest
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit

from aros_research.client import HttpHarnessClient
from aros_research.results import ResearchResults


class PublishedResultsTests(unittest.TestCase):
    def setUp(self):
        self.host = HttpHarnessClient(bearer_token="")
        self.results = ResearchResults(self.host)

    def test_publication_identity_and_page_continuation(self):
        first = {"session_id": "s", "id": "message+1", "seq": 2}
        last = {"session_id": "s", "id": "message+2", "seq": 7}
        with patch.object(self.host, "_json", side_effect=[
            {"items": [first], "has_more": True, "next_after": 2},
            {"items": [last], "has_more": False},
            {"items": [first]}, {"items": []}
        ]) as request:
            self.assertEqual(list(self.results.messages("s", page_size=1)), [first, last])
            self.assertEqual(self.results.message("s", "message+1"), first)
            with self.assertRaises(LookupError):
                self.results.message("s", "missing")
        targets = [urlsplit(call.args[0]) for call in request.call_args_list]
        self.assertEqual({target.path for target in targets}, {"/v1/research/sessions/s/messages"})
        self.assertEqual([parse_qs(t.query) for t in targets], [
            {"after": ["0"], "limit": ["1"], "file_errors": ["1"]},
            {"after": ["2"], "limit": ["1"], "file_errors": ["1"]},
            {"message_ids": ["message+1"], "file_errors": ["1"]},
            {"message_ids": ["missing"], "file_errors": ["1"]}])

    def test_step_is_selected_by_number_and_run_before_downloading(self):
        first = {"ordinal": 1, "id": "st/1", "run_id": "r1", "status": "committed"}
        last = dict(first, ordinal=3, id="st3", run_id="r3")
        session = {"id": "s", "steps": [first, last, dict(last, status="prepared", ordinal=4)]}
        with patch.object(self.host, "_json", side_effect=[
            session, dict(last, session_id="s"), session, dict(first, session_id="s"),
            session, session, session, dict(last, session_id="s", run_id="different"),
        ]) as read:
            self.assertEqual(self.results.step("s")["ordinal"], 3)
            self.assertEqual(self.results.step("s", 1)["id"], "st/1")
            self.assertEqual(read.call_args.args[0], "/v1/research/sessions/s/steps/st%2F1?view=record")
            for number in (2, 4):
                with self.assertRaises(LookupError):
                    self.results.step("s", number)
            for number in (True, 0, -1):
                with self.assertRaises(ValueError):
                    self.results.step("s", number)
            with self.assertRaisesRegex(ValueError, "step changed"):
                self.results.step("s", 3)
            self.assertEqual(read.call_count, 8)

    def test_unavailable_snapshot_does_not_read_the_current_file(self):
        current = {"mode": "current", "path": "Runs/current/试验 %20.csv"}
        saved = dict(current, mode="snapshot", snapshot_id="version A+B", snapshot_path="试验 %20.csv")
        with patch.object(self.host, "_open", side_effect=OSError("unavailable")) as stream:
            with self.assertRaises(ValueError):
                self.results.open_file(dict(saved, snapshot_path=None))
            with self.assertRaises(OSError):
                self.results.open_file(saved)
            stream.assert_called_once()
            with self.assertRaises(OSError):
                self.results.open_file(current)
        self.assertEqual([parse_qs(urlsplit(c.args[0]).query) for c in stream.call_args_list], [
            {"snapshot_id": ["version A+B"], "path": ["试验 %20.csv"]},
            {"path": ["Runs/current/试验 %20.csv"]}])


if __name__ == "__main__":
    unittest.main()
