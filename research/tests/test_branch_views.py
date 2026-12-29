"""Branch navigation keeps large inherited histories and result bodies off the wire."""
from tempfile import TemporaryDirectory
from unittest import TestCase

from aros_research.api import ResearchApplication
from aros_research.core.store import encode
from aros_research.support_results import register


class BranchViewsTests(TestCase):
    def setUp(self):
        root = self.enterContext(TemporaryDirectory())
        self.app = ResearchApplication(root, None, user_id="u")
        with self.app.service() as service:
            self.sid = service.create_session("Compare measurements.", scope={"user_id": "u", "workspace_id": "w"},
                workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False)["id"]

    def get(self, path):
        return self.app.dispatch("GET", f"/v1/research/sessions/{self.sid}/{path}")

    def test_origin_summary_keeps_the_actual_last_ordinal_and_legacy_full_read(self):
        self.assertIsNone(self.get("origin?view=summary"))
        origin = {"session_id": "source", "step_id": "last", "snapshot_id": "snapshot"}
        payload = {"origin": origin, "steps": [{"ordinal": 4}, {"ordinal": 19}], "conversation": ["message"]}
        native = {"last": {"events": ["record"]}}
        with self.app.service() as service:
            service.db.execute("""INSERT INTO research_inherited_context(session_id,payload,native)
                VALUES(:id,:payload,:native)""", {"id": self.sid, "payload": encode(payload), "native": encode(native)})
        self.assertEqual(self.get("origin?view=summary&native=1"), {"origin": origin, "ordinal": 19})
        self.assertEqual(self.get("origin"), payload)
        self.assertEqual(self.get("origin?native=1"), {**payload, "native": native})
        legacy = {"origin": origin, "steps": [{"ordinal": 19, "source_record": {"details": "old\x00text"}}]}
        for saved, expected in ((legacy, {"origin": origin, "ordinal": 19}),
                                ({"origin": origin, "steps": []}, {"origin": origin, "ordinal": None}),
                                ({"steps": [{"id": "prior"}]}, None)):
            with self.app.service() as service:
                service.db.execute("UPDATE research_inherited_context SET payload=:payload WHERE session_id=:id",
                    {"id": self.sid, "payload": encode(saved)})
            self.assertEqual(self.get("origin?view=summary"), expected)

    def test_latest_results_continue_backwards_across_a_timestamp_tie(self):
        with self.app.service() as service:
            work = register(service, "knowledge", "sample", session_id=self.sid)
            for key, day in (("z", 1), ("a", 2), ("b", 2)):
                service.db.execute("""INSERT INTO research_support_results(id,work_id,source_version,created_at,result)
                    VALUES(:id,:work,:id,:at,:result)""", {"id": key, "work": work["id"],
                    "at": f"2026-01-0{day}", "result": encode({"answer": key})})
        latest = "support-results?view=summary&kind=knowledge&order=desc&limit=1"
        path = latest
        for key, more in (("b", True), ("a", True), ("z", False)):
            page = self.get(path)
            row, = page["items"]
            self.assertEqual((row["id"], page["next_after"], page["has_more"]), (key, key, more))
            self.assertNotIn("result", row)
            path = latest + "&after=" + page["next_after"]
        self.assertEqual(self.get(path), {"items": [], "has_more": False, "next_after": "z"})
        self.assertEqual([row["result"]["answer"] for row in self.get("support-results")["items"]], ["z", "a", "b"])
        self.assertEqual([row["id"] for row in self.get("support-results?view=summary&after=z")["items"]], ["a", "b"])
