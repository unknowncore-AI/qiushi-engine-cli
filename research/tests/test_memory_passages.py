import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import Mock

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
