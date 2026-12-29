import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import Mock

from aros_research.context import ContextCompiler
from aros_research.context.history_view import retrieved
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

    def test_range_opens_the_quoted_version_through_the_byte_reader(self):
        original = "冷却后取 6.4 V"
        self.step["meta_trace"]["Deep-Reasoning"] = 'Δ "Ω"\n' * 600 + original + ". " * 1000
        self.memory.record_steps("lab", [self.step])
        result = self.memory.select_memory("lab", task="冷却", max_tokens=1800)["retrieved_history"]
        item, = retrieved(result)["items"]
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

    def test_a_retained_step_does_not_cover_its_archived_user_message(self):
        condition = "Never extrapolate the impedance beyond 3 kHz."
        text = 'Impedance "α"\n' + "Table. " * 1200 + condition + " Sample. " * 400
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
