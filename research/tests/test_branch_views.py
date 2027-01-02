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
        base = f"/v1/research/sessions/{self.sid}"
        return self.app.dispatch("GET", base + (path if path.startswith("?") else "/" + path))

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

    def test_previous_files_use_the_nearest_visible_committed_step_across_loops(self):
        with self.app.service() as service:
            for loop in (1, 2):
                service.db.execute("""INSERT INTO research_loops
                    (id,session_id,ordinal,goal_revision,mode,status,next_role,next_phase,created_at)
                    VALUES(:id,:session,:ordinal,1,'discovery','completed','Agent1','Explore','now')""",
                    {"id": f"loop{loop}", "session": self.sid, "ordinal": loop})

            issues = [{"artifact_index": 2, "path": "missing.csv", "code": "missing"}]

            def step(number, files, *, legacy=False, stale=False, status="committed"):
                outputs = {"files": [{"mode": mode, "path": "table.csv"} for mode in files]}
                if number in (1, 2, 5, 6):
                    outputs["file_errors"] = issues
                checkpoint = {"outputs": outputs}
                if stale:
                    checkpoint["workspace_capture"] = {"command_id": "step-files:replaced"}
                service.db.execute("""INSERT INTO research_steps
                    (id,session_id,loop_id,ordinal,role,phase,status,run_id,checkpoint,trace_record,created_at)
                    VALUES(:id,:session,:loop,:ordinal,'Agent1','Explore',:status,:run,:saved,:record,'now')""",
                    {"id": f"s{number}", "session": self.sid, "loop": "loop1" if number < 3 else "loop2",
                     "ordinal": number, "status": status, "run": f"run{number}", "saved": encode(checkpoint),
                     "record": None if legacy else encode({"outputs": outputs})})

            step(1, ["snapshot"], legacy=True)
            step(2, ["snapshot"], stale=True)
            step(3, ["current"], status="cancelled")
            step(4, [])
            step(5, ["snapshot", "current"], stale=True)
            step(6, [])

        def previous(number):
            return self.get(f"steps/s{number}?view=record&previous_files=1")

        plain = self.get("steps/s4?view=record")
        hinted = previous(4)
        self.assertEqual(hinted["trace"].pop("previous_files_step"), 1)
        self.assertEqual(hinted, plain)
        self.assertEqual(previous(2)["trace"]["previous_files_step"], 1)
        self.assertEqual(previous(6)["trace"]["previous_files_step"], 5)
        for entry in (previous(1), previous(3), previous(5), self.get("steps/s4?previous_files=1")):
            self.assertNotIn("previous_files_step", entry["trace"])

        def files(suffix):
            data = self.get("?view=workspace&projection=outputs" + suffix)
            self.assertEqual(set(data), {"id", "session_directory", "working_directory", "steps"})
            self.assertEqual(data["id"], self.sid)
            return data["steps"]

        latest, = files("")
        self.assertEqual(latest["outputs"], {"files": [], "file_errors": issues})
        self.assertEqual(files("&step=1")[0]["outputs"]["file_errors"], issues)
        self.assertNotIn("file_errors", files("&step=5")[0]["outputs"])
        self.assertNotIn("file_errors", files("&step=2")[0]["outputs"])
        self.assertEqual((latest["ordinal"], latest["trace"]["previous_files_step"]), (6, 5))
        self.assertEqual(files("&step=4")[0]["trace"]["previous_files_step"], 1)
        self.assertEqual(files("&step=4&previous_files=1")[0]["trace"]["previous_files_step"], 1)
        for suffix in ("", "&step=4"):
            current, = files(suffix + "&previous_files=0")
            self.assertNotIn("previous_files_step", current["trace"])
        for number in (1, 2, 4, 5):
            step, = files(f"&step={number}")
            self.assertEqual(step["outputs"]["files"], previous(number)["outputs"]["files"])
            self.assertNotIn("meta_trace", step)
            self.assertNotIn("runs", step["trace"])
        cancelled, = files("&step=3")
        self.assertEqual(cancelled["status"], "cancelled")
        self.assertNotIn("outputs", cancelled)
        self.assertEqual(files("&step=7"), [])

    def test_previous_files_can_skip_legacy_text_with_escaped_nul(self):
        issues = [{"artifact_index": 1, "path": "lost.txt", "code": "missing"}]
        with self.app.service() as service:
            service.start_loop(self.sid, include_snapshot=False)
            for ordinal in (1, 2, 3):
                saved = {} if ordinal == 3 else {"notes": "old\0text"}
                if ordinal == 1:
                    saved["outputs"] = {"label": "original\0text", "file_errors": issues, "files": [{"mode": "current", "path": "note.md"}]}
                service.db.execute("""INSERT INTO research_steps
                    (id,session_id,loop_id,ordinal,role,phase,status,run_id,checkpoint,created_at)
                    SELECT :id,id,current_loop,:ordinal,'Agent1','Explore','committed',:run,:saved,'now'
                    FROM research_sessions WHERE id=:session""", {"id": f"s{ordinal}", "session": self.sid,
                    "ordinal": ordinal, "run": f"run{ordinal}", "saved": encode(saved)})
        self.assertEqual(self.get("steps/s3?view=record&previous_files=1")["trace"]["previous_files_step"], 1)
        self.assertEqual(self.get("steps/s1?view=record")["outputs"]["label"], "original\0text")
        step, = self.get("?view=workspace&projection=outputs&step=1")["steps"]
        self.assertEqual(step["outputs"], {"files": [{"mode": "current", "path": "note.md"}], "file_errors": issues})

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
