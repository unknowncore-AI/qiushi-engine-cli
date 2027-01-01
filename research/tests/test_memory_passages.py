import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import Mock

from aros_research.context import ContextCompiler
from aros_research.context.history_view import retrieved
from aros_research.core.store import encode
from aros_research.long_memory import LongMemoryService
from aros_research.long_memory_access import read_source


class MemoryPassages(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.scope = {"user_id": "reader", "workspace_id": "lab"}
        self.gateway = Mock()
        self.gateway.budget_group.return_value = {"scope": self.scope}
        self.memory = LongMemoryService(self.root / "long_memory.sqlite", self.gateway, None)
        self.memory.configure("lab", scope=self.scope, goal="Compare samples", model={"model": "local"},
                              workspace_root=str(self.root), budget_group_id="lab")
        self.step = {"id": "one", "ordinal": 1, "role": "Agent3", "phase": "Explore",
                     "artifacts": [{"uri": "workspace:///chart.png", "sha256": "a" * 64}],
                     "meta_trace": {"Deep-Reasoning": "Inspect the samples.",
                                    "Research-Relay": {"tx_task": "Measure", "rx_task": "Compare"}}}

    def test_raw_ranges_do_not_materialize_the_record_or_change_utf8_offsets(self):
        from base64 import b64decode
        from unittest.mock import patch
        from aros_research.long_memory.model_view import reference, reading_reference, record, READING_VIEW

        self.step["meta_trace"]["Deep-Reasoning"] = '光🌐 "Δ"\n' * 12000
        saved, = self.memory.record_steps("lab", [self.step])["sources"]
        original = self.memory.read_source("lab", saved)["record"]
        raw = encode(original).encode()
        pos = raw.index("🌐".encode())
        with patch.object(LongMemoryService, "read_source", side_effect=AssertionError("full record")):
            for offset in (0, pos, pos + 1, len(raw) - 1, len(raw), 2**64):
                result = read_source(self.root, self.gateway, reference(saved), scope=self.scope, offset=offset, limit=4)
                self.assertEqual(result["size_bytes"], len(raw))
                self.assertEqual(b64decode(result["data_base64"]), raw[offset:offset+4])
                self.assertEqual(result["next_offset"], offset + 4 if offset + 4 < len(raw) else None)
                if offset == pos + 1:
                    self.assertIsNone(result["text"])
            with self.assertRaises(ValueError):
                read_source(self.root, self.gateway, {**saved, "wrong": True}, scope=self.scope)
            with self.assertRaises(KeyError):
                read_source(self.root, self.gateway, saved, scope={**self.scope, "user_id": "another"})
        viewed = read_source(self.root, self.gateway, reading_reference(saved), scope=self.scope, limit=101)
        self.assertEqual(b64decode(viewed["data_base64"]), encode(record(original, representation=READING_VIEW)).encode()[:101])

    def test_range_opens_the_quoted_version_through_the_byte_reader(self):
        original = "冷却后取 6.4 V"
        self.step["meta_trace"]["Deep-Reasoning"] = 'Δ "Ω"\n' * 600 + original + ". " * 1000
        self.memory.record_steps("lab", [self.step])
        result = self.memory.select_memory("lab", task="冷却", max_tokens=1800)["retrieved_history"]
        item, = retrieved(result)["items"]
        compact = {key: value for key, value in result["items"][0].items() if key != "byte_range"}
        budget = len(encode({**result, "items": [compact]}).encode())
        narrow = self.memory.select_memory("lab", task="冷却", max_tokens=budget)["retrieved_history"]
        self.assertEqual(narrow["items"], [compact])
        self.assertEqual(retrieved(narrow)["items"][0]["ref"], item["ref"])
        self.step["meta_trace"]["Deep-Reasoning"] = "Revised to 6.2 V."
        self.memory.record_steps("lab", [self.step])
        first, last = item["byte_range"]
        page = read_source(self.root, self.gateway, item["ref"], scope=self.scope, offset=first, limit=last-first)
        self.assertIn(original, page["text"])
        self.assertEqual(page["text"], item["excerpt"])
        full = read_source(self.root, self.gateway, item["ref"], scope=self.scope)["text"]
        self.assertEqual(full[slice(*item["character_range"])], item["excerpt"])
        self.assertEqual(json.loads(full)["id"], self.step["id"])
        self.assertNotIn("6.2 V", full)

    def test_oversized_search_passages_keep_the_corrected_measurement_after_reopen(self):
        trace = self.step["meta_trace"]
        trace["Deep-Reasoning"] = 'Δ "Ω"\n' * 600 + "[A] 冷却后 linewidth 6.4 MHz. " + "测试记录" * 1000
        old, = self.memory.record_steps("lab", [self.step])["sources"]
        trace["Deep-Reasoning"] = trace["Deep-Reasoning"].replace("6.4 MHz", "6.2 MHz")
        current, = self.memory.record_steps("lab", [self.step])["sources"]
        reopened = LongMemoryService(self.memory.path, self.gateway, None)
        for query, budget in (("linewidth", 4096), ("冷却", 850)):
            with self.subTest(query=query):
                result = reopened.select_memory("lab", task=query, max_tokens=budget)["retrieved_history"]
                self.assertLessEqual(len(encode(result).encode("utf-8")), budget)
                item, = retrieved(result)["items"]
                self.assertFalse(item["complete"])
                self.assertEqual(item["ref"]["version_id"], current["version_id"])
                self.assertIn("冷却后 linewidth 6.2 MHz", item["excerpt"])
                first, last = item["byte_range"]
                page = read_source(self.root, self.gateway, item["ref"], scope=self.scope, offset=first, limit=last-first)
                self.assertEqual(page["text"], item["excerpt"])
        self.assertIn("6.4 MHz", read_source(self.root, self.gateway, old, scope=self.scope)["text"])

    def test_search_uses_the_remaining_budget_after_a_complete_step(self):
        self.step["meta_trace"]["Deep-Reasoning"] = "Linewidth. Linewidth 4.8 MHz."
        text = 'Δ "Ω"\n' * 500 + "[A] linewidth 6.2 MHz. " + "instrument calibration " * 400
        second = {**self.step, "id": "two", "ordinal": 2,
                  "meta_trace": {**self.step["meta_trace"], "Deep-Reasoning": text}}
        self.memory.record_steps("lab", [self.step, second])
        full = self.memory.select_memory("lab", task="linewidth")["retrieved_history"]
        self.assertIn("[A] [linewidth] 6.2 MHz", full["items"][1]["excerpt"])
        limited = self.memory.select_memory("lab", task="linewidth", max_tokens=1400)["retrieved_history"]
        self.assertLessEqual(len(encode(limited).encode("utf-8")), 1400)
        first, excerpt = limited["items"]
        self.assertTrue(first["complete"])
        self.assertIn("[A] linewidth 6.2 MHz", excerpt["excerpt"])
        self.assertEqual(excerpt["excerpt_kind"], "source_range")

    def test_spare_room_keeps_the_qualification_on_either_side_of_a_human_match(self):
        qualifier = "At 5 K use 3.8 dB, not 2.7 dB."
        context = "Calibration offset measured. " * 8
        background = 'Δ "Ω"\n' * 1200
        for parts in ((qualifier, context, "Attenuation.", background),
                      (background, "Attenuation.", context, qualifier)):
            note = {"actor": "human", "session_id": "lab", "kind": "communication", "recipient": None,
                    "id": "message_1", "content": [{"type": "text", "text": " ".join(parts)}]}
            self.memory.record_steps("lab", [{**self.step, "human_inputs": [note]}])
            reading = self.memory.select_memory("lab", task="attenuation", max_tokens=1600)["retrieved_history"]
            self.assertLessEqual(len(encode(reading).encode()), 1600)
            item, = retrieved(reading)["items"]
            self.assertIn(qualifier, item["excerpt"])
            self.assertIn("Attenuation.", item["excerpt"])
            first, last = item["byte_range"]
            page = read_source(self.root, self.gateway, item["ref"], scope=self.scope, offset=first, limit=last-first)
            self.assertEqual(page["text"], item["excerpt"])

    def test_full_step_links_only_the_same_visible_human_input_and_reopens_its_sources(self):
        from aros_research.source_tools import session_reader

        condition = "Only dry samples below 3 kHz."
        source = {"ref": {"origin": "store", "object_id": "sample", "version_id": "v1"},
                  "scope": self.scope, "title": "sample.csv"}
        note = {"id": "correction", "actor": "human", "session_id": "lab", "human_user_id": "reader",
                "recipient": None, "kind": "communication", "sources": [source],
                "content": [{"type": "text", "text": "Impedance. " * 140 + condition}]}
        later = {**note, "id": "follow-up", "content": [{"type": "text", "text": "Continue."}]}
        self.memory.record_steps("lab", [{**self.step, "human_inputs": [note, later]}])
        reading = self.memory.select_memory("lab", task="impedance")["retrieved_history"]
        state = {"id": "lab", "mode": "discovery", "goal_revision": 1, "goal": "Measure",
                 "original_goal": "Measure", "steps": [], "budget": {}, "tools": [session_reader()],
                 "model": {"model": "local"}, "conversation": [note, later], "retrieved_history": reading}
        compiler = ContextCompiler()

        def compile_view(actor="Agent1", **changes):
            messages, checkpoint = compiler.compile({**state, **changes}, actor=actor)
            self.assertEqual(checkpoint["retrieved_history"], reading)
            entry = next(m for m in messages if m["message_id"] == "context-retrieved-history")
            item, = json.loads(entry["content"][0]["text"].split("\n", 1)[1])["items"]
            return messages, item

        for actor in ("Agent1", "SessionSpirit"):
            messages, item = compile_view(actor)
            self.assertEqual(encode(messages).count(condition), 1)
            self.assertIn("Session conversation", item["record"]["human_inputs"][0]["content_reference"])
            self.assertEqual(next(m for m in messages if m["message_id"] == note["id"])["content"][1], note["content"][0])
            self.assertEqual(encode(messages).count("sample.csv"), 2)  # One attachment per human message.
            self.assertFalse(item["complete"])
            raw = read_source(self.root, self.gateway, item["ref"], scope=self.scope)
            self.assertEqual(json.loads(raw["text"])["human_inputs"], [note, later])
        revised = {**source, "ref": {**source["ref"], "version_id": "v2"}}
        for changes in ({"id": "other"}, {"session_id": "parent"}, {"human_user_id": "other"},
                        {"recipient": "Agent2"}, {"sources": [revised]}, {"content": later["content"]},
                        {"in_reply_to": {"selected_options": {"question": ["B"]}}}):
            with self.subTest(changes=changes):
                _, item = compile_view(conversation=[{**note, **changes}, later])
                self.assertEqual(item["record"]["human_inputs"][0]["content"], note["content"])
        prior = {"session_id": "lab", "revision": 1, "run_id": "report", "through_event": 8,
                 "source_cut": {"through_message": 1}, "content": {}}
        archived, item = compile_view(spirit_memory=prior, conversation=[dict(note, seq=1), dict(later, seq=2)])
        self.assertNotIn(note["id"], [message["message_id"] for message in archived])
        self.assertEqual(item["record"]["human_inputs"][0]["content"], note["content"])
        _, item = compile_view(tools=[])
        self.assertEqual(item, retrieved(reading)["items"][0])

    def test_a_retained_step_does_not_cover_its_archived_user_message(self):
        condition = "Never extrapolate the impedance beyond 3 kHz."
        text = 'Impedance "α"\n' + "Table. " * 1200 + condition + " See sensor_loss.db. " + " Sample. " * 400
        note = {"actor": "human", "session_id": "lab", "kind": "communication", "recipient": None,
                "id": "message_85b2", "content": [{"type": "text", "text": text}]}
        self.memory.record_steps("lab", [{**self.step, "human_inputs": [note]}])
        later = {**note, "id": "message_f20c", "content": [{"type": "text", "text": "Continue."}]}
        state = {"id": "lab", "mode": "discovery", "goal_revision": 1, "goal": "Measure",
                 "original_goal": "Measure", "steps": [self.step], "budget": {}, "tools": [], "model": {"model": "local"},
                 "conversation": [dict(note, seq=1), dict(later, seq=2)],
                 "spirit_memory": {"session_id": "lab", "revision": 1, "run_id": "report",
                                   "through_event": 8, "source_cut": {"through_message": 2}, "content": {}}}
        reading = self.memory.select_memory("lab", task="impedance", history_state=state, max_tokens=850)
        item, = retrieved(reading["retrieved_history"])["items"]
        self.assertEqual(item["actor"], "human")
        self.assertIn(condition, item["excerpt"])
        first, last = item["byte_range"]
        original = read_source(self.root, self.gateway, item["ref"], scope=self.scope, offset=first, limit=last-first)
        self.assertEqual(original["text"], item["excerpt"])
        for term in ("sensor", "loss"):
            partial = self.memory.select_memory("lab", task=term, history_state=state, max_tokens=850)
            hit, = retrieved(partial["retrieved_history"])["items"]
            self.assertEqual(hit["actor"], "human")
            self.assertEqual(hit["ref"], item["ref"])
            self.assertIn(condition, hit["excerpt"])
            self.assertIn("sensor_loss.db", hit["excerpt"])
        for pending in ([], [note["id"]]):
            session = {**state, **reading, "pending_human_message_ids": pending}
            messages, _ = ContextCompiler().compile(session, actor="Agent1")
            self.assertEqual(json.dumps(messages).count(condition), 1)
            self.assertEqual(json.dumps(messages).count("Inspect the samples."), 1)
        for change in ({"conversation": state["conversation"][:1]}, {"pending_human_message_ids": [note["id"]]},
                       {"spirit_memory": None}):
            kept = self.memory.select_memory("lab", task="impedance", history_state={**state, **change})
            self.assertEqual(kept["retrieved_history"]["items"], [])
        state["conversation"][0]["content"] = [{"type": "text", "text": "Impedance recalibrated."}]
        changed = self.memory.select_memory("lab", task="impedance", history_state=state)
        self.assertEqual(changed["retrieved_history"]["items"], [])
