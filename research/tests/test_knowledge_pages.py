"""Read an older publication cut through a moved session and a narrow context."""
import json
import sqlite3
from types import SimpleNamespace
import unittest
from pathlib import Path

from aros_research.context.knowledge_map import message, prepare
from aros_research.context.measurement import text_size
from aros_research.knowledge._storage import encoded, identity
from aros_research.knowledge.maps import read
from aros_research.knowledge.model_view import result_view
from aros_research.source_tools import READ_SOURCE_TOOL, map_handles


class KnowledgePages(unittest.TestCase):
    scope = {"workspace_id": "w", "user_id": "u", "project_id": "initial"}

    def setUp(self):
        db = sqlite3.connect(":memory:", isolation_level=None)
        self.addCleanup(db.close)
        db.row_factory = sqlite3.Row
        db.execute("""CREATE TABLE knowledge_overviews
            (completion_seq INTEGER PRIMARY KEY, status, scope_json, request_json, result_json)""")
        self.service = SimpleNamespace(db=SimpleNamespace(execute=db.execute, dialect="sqlite", in_transaction=False),
                                       universe=self, workspace_root=None, exact_scope=False)
        self.documents = {}
        self.reads = []

    def publish(self, name, *, title="Analysis", summary="Limited to the measured band.", scope=None):
        ref = {"origin": "local", "object_id": name, "version_id": "v1"}
        self.documents[name] = {"ref": ref, "scope": scope or self.scope, "title": title, "sources": [],
            "metadata": {"detail": "normal", "context_key": identity(None), "summary": summary,
                         "coverage": {"status": "partial"}, "material_ref": {**ref, "origin": "material"},
                         "representation_ref": {**ref, "origin": "text"}}}
        self.service.db.execute("INSERT INTO knowledge_overviews VALUES(NULL, 'ready', ?, ?, ?)",
            (encoded(scope or self.scope), encoded({"spec": {"domain": {"session_id": "s"}}}),
             encoded({"overview_ref": ref})))
        return ref

    def read_objects(self, refs, *, scope):
        self.reads.append((scope, refs))
        return [item if (item := self.documents.get(ref["object_id"])) and item["scope"] == scope else None
                for ref in refs]

    def test_session_and_library_handles_keep_their_selection(self):
        from aros_research.source_tools import arguments, knowledge_arguments
        from aros_research.tools import ResearchTools

        visible = arguments({"action": "map"}, [READ_SOURCE_TOOL])
        self.assertEqual(knowledge_arguments(visible)["kind"], "visible")
        run = {"spec": {"domain": {}, "tools": [READ_SOURCE_TOOL]}}
        tools = ResearchTools(Path("."), None, None)
        with self.assertRaisesRegex(ValueError, "visible"):
            tools.read_source(run, {"tool_call_id": "q", "name": "read_source",
                                    "arguments": {"ref": {"kind": "knowledge_map"}}})

    def test_the_model_sees_one_overview_address_without_altering_the_page(self):
        ref = self.publish("observed")
        page = prepare(self.service, scope=self.scope, session_id="s")
        item = page["items"][0]
        item["overview_file"] = {"uri": "workspace:///result.md", "source_ref": ref}
        item["sources"] = [{"ref": item["material_ref"]}, {"ref": item["material_ref"], "page": 2}]
        text = message(page, tools=[READ_SOURCE_TOOL])["content"][0]["text"]
        shown = json.loads(text.split("\n", 1)[1])["items"][0]
        self.assertEqual(shown["read"]["ref"], ref)
        self.assertNotIn("overview_ref", shown)
        self.assertEqual(shown["overview_file"], "workspace:///result.md")
        self.assertEqual(shown["sources"], item["sources"][1:])
        self.assertEqual(item["overview_ref"], ref)

    def test_cursor_tracks_the_selected_session_and_not_later_publications(self):
        original = self.publish("old")
        self.publish("more")
        start = read(self.service, scope=self.scope, session_id="s", limit=1)
        moved = {**self.scope, "project_id": "new"}
        self.publish("new", scope=moved)
        cursor = start["next_cursor"]
        rest = read(self.service, scope=moved, session_id="s", cursor=cursor)
        self.assertEqual([item["overview_ref"] for item in rest["items"]], [original])
        self.assertIsNone(rest["next_cursor"])
        for scope, session in ((moved, "different"), ({**moved, "user_id": "other"}, "s"), (self.scope, None)):
            with self.assertRaises(ValueError):
                read(self.service, scope=scope, session_id=session, cursor=cursor)
        # An old cursor can still be used in the project that issued it.
        legacy = encoded({**json.loads(cursor), "selection": identity(["overview-completion.v1", self.scope, "s"])})
        self.assertEqual(rest["items"], read(self.service, scope=self.scope, session_id="s", cursor=legacy)["items"])
        with self.assertRaisesRegex(ValueError, "without a cursor"):
            read(self.service, scope=moved, session_id="s", cursor=legacy)

    def test_an_omission_can_be_resumed_without_losing_the_end_of_a_summary(self):
        text = "資料Δ🚇" * 145 + " Exclude data taken after replacement."
        expected = [self.publish(str(i), summary=text) for i in range(4)]
        first = prepare(self.service, scope=self.scope, session_id="s", max_chars=910)
        self.assertEqual(len(self.reads), 1)
        self.assertLessEqual(text_size(message(first)["content"][0]["text"]), 2048)
        self.publish("later")
        cursor = first["pages"][0]["read"]["cursor"]
        seen = [item["overview_ref"] for item in first["items"]]
        while cursor:
            data = read(self.service, scope=self.scope, session_id="s", cursor=cursor, item_cursors=True)
            projected = map_handles(result_view("map", data), "session", [READ_SOURCE_TOOL])
            self.assertLessEqual(text_size(json.dumps(projected, ensure_ascii=False)), 2048)
            self.assertTrue(projected["items"])
            for item in projected["items"]:
                self.assertEqual(item["summary"], text)
                self.assertEqual(item["coverage"]["status"], "partial")
                seen.append(item["overview_ref"])
            self.assertLessEqual(len(seen), len(expected))
            cursor = projected["next_cursor"]
        self.assertEqual(seen, expected[::-1])

    def test_title_and_missing_source_do_not_hide_the_qualification(self):
        self.publish("missing")
        self.documents.clear()
        long_title = "Title " * 4500
        ref = self.publish("saved", title=long_title)
        self.documents["saved"]["metadata"]["material_identity"] = {"title": long_title}
        data = read(self.service, scope=self.scope, item_cursors=True)
        self.assertEqual(result_view("map", data, detailed=True)["items"][0]["title"], long_title)
        for view in (prepare(self.service, scope=self.scope), result_view("map", data)):
            item, = view["items"]
            self.assertEqual(item["summary"], "Limited to the measured band.")
            self.assertEqual(item["overview_ref"], ref)
            self.assertNotIn(long_title, encoded(view))
        self.assertEqual(data["unavailable"], 1)
