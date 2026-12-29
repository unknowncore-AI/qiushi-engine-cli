import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import Mock, patch

from aros_research import support_results
from aros_research.core.service import ResearchService
from aros_research.database import connect


def read(number, *, offset=0, text="segment", failed=False):
    ident = f"read-{number}"
    facts = {"remaining": 500 - number}
    if number == 4:
        facts.update(tool="read", unchanged_calls=4)
    return [{"role": "assistant", "message_id": f"ask-{number}", "tool_calls": [
                {"name": "read", "tool_call_id": ident, "arguments": {"offset": offset}}]},
            {"role": "tool", "message_id": ident, "tool_call_id": ident,
             "content": [{"type": "text", "text": text}, {"type": "text", "text": str(facts)}],
             "provider_extensions": {"is_error": failed, "_aros_runtime_usage": {"content_index": 1, "facts": facts}}}]


class SupportRepetitionTests(TestCase):
    def test_only_a_continuing_repeat_can_wake_the_owner(self):
        root = self.enterContext(TemporaryDirectory())
        db = connect(Path(root) / "session.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        sid = service.create_session(goal="Check the next segment.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        support_results.register(service, "ttcs", "task", session_id=sid)
        self.enterContext(patch("aros_research.ttcs.results.report_origin", return_value=("task", "scan")))
        spec = {"run_id": "r", "domain": {"kind": "research_task", "session_id": sid}}

        def observe(messages, status="running", initial=()):
            snapshot = {"status": status, "messages": messages, "spec": {**spec, "messages": initial}}
            support_results.report_repetition(Mock(), service, snapshot, "TTCS/Generator")
            return support_results.list_results(service, sid)["items"]

        fourth = read(4)
        for status in ("waiting", "paused", "cancelling", "completed"):
            self.assertEqual(observe(fourth, status), [])
        self.assertEqual(observe(fourth, initial=fourth), [])
        for change in (read(5, offset=10), read(5, text="new"), read(5, failed=True),
                       [{"role": "user", "message_id": "feedback", "content": []}]):
            self.assertEqual(observe(fourth + change + read(6)), [])
        notices = observe(fourth + read(5))
        self.assertEqual([row["result"]["tool"] for row in notices], ["read"])
        self.assertEqual(observe(fourth + read(5) + read(6)), notices)

        missing = json.dumps({"error": "No such document\nsource details"})
        timeout = json.dumps({"error": "timeout", "message": "Source read timed out.", "body": "tool details"})
        self.assertEqual(observe(read(4, text=missing)), notices)
        observe(read(4, text=missing, failed=True))
        retry = read(4, text=timeout, failed=True) + read(5, text=timeout, failed=True)
        notices = observe(retry)
        self.assertEqual(observe(retry), notices)
        self.assertCountEqual([row["result"].get("reason") for row in notices],
                              [None, "No such document", "Source read timed out."])
        for row in notices:
            self.assertNotIn("details", json.dumps(row))
        by_reason = {row["result"].get("reason"): row["result"] for row in notices}
        self.assertFalse(support_results._tool_result_matches(
            "ttcs", by_reason["Source read timed out."], by_reason[None], None))
