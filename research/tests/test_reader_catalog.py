from copy import deepcopy
from types import SimpleNamespace
from unittest import TestCase

from aros_research.api import ResearchApplication
from aros_research.external_tools import external_names, pending_tools
from aros_research.long_memory.agent import public_tools
from aros_research.observers.runs import read_tools
from aros_research.source_tools import call_arguments, name
from aros_research.support_api import SupportAPI
from aros_research.tools import ResearchTools


class ReaderCatalogTests(TestCase):
    def catalog(self, native, universe=False):
        gateway = SimpleNamespace(capabilities=lambda: {"tools": native})
        app = SimpleNamespace(gateway=gateway, universe_executable=universe)
        return ResearchApplication.default_tools(app)

    def test_sources_share_read_without_changing_host_or_observer_access(self):
        native = [{"name": "read", "input_schema": {"properties": {
            "path": {"type": "string"}, "format": {"enum": ["text", "image"]}}, "required": ["path"]}},
            {"name": "grep"}, {"name": "glob"}]
        original = deepcopy(native)
        for universe in (False, True):
            main = self.catalog(native, universe)
            inquiry = SupportAPI(None).support_profile({"tools": main})
            self.assertIn("read", inquiry["external_tools"])
            for tools in (main, ResearchTools._child_tools({"tools": main}), inquiry["tools"], public_tools(main)):
                self.assertEqual(name(tools), "read")
                self.assertIn("read", external_names(tools))
                self.assertNotIn("read_source", [tool["name"] for tool in tools])
                reader, = [tool for tool in tools if tool["name"] == "read"]
                schema = reader["input_schema"]
                self.assertNotIn("path", schema.get("required", []))
                self.assertEqual("pointer" in schema["properties"], universe)
            side = read_tools(SimpleNamespace(tool_catalog=lambda: main))
            self.assertCountEqual([tool["name"] for tool in side], ["read", "grep", "glob"])
            self.assertNotIn("ref", side[0]["input_schema"]["properties"])
            self.assertIn("ref", main[0]["input_schema"]["properties"])
        self.assertEqual(native, original)

    def test_only_saved_reads_wait_for_research_on_current_and_old_runs(self):
        old = self.catalog([{"name": "read"}, {"name": "search"}, {"name": "image"}])
        self.assertEqual(name(old), "read_source")
        self.assertNotIn("read", external_names(old))
        ref = {"kind": "native_observation", "run_id": "run0", "revision": 4, "message_id": "line"}
        live = {"tool_call_id": "live", "name": "read", "arguments": {"path": "ref.txt"}}
        for reader in ("read_source", "read"):
            saved = {"tool_call_id": "archive", "name": reader, "arguments": {"ref": ref}}
            messages = [{"role": "assistant", "tool_calls": [live, saved]}]
            run = {"spec": {"external_tools": [reader]}, "messages": messages}
            self.assertEqual(pending_tools(run), [saved])
            self.assertEqual(call_arguments(saved), {"action": "read", "ref": ref})
            messages.append({"role": "tool", "tool_call_id": "archive"})
            self.assertEqual(pending_tools(run), [])

    def test_incomplete_result_refs_identify_the_missing_fields(self):
        with self.assertRaisesRegex(ValueError, "source_run_id, section in ref"):
            call_arguments({"name": "read", "arguments": {"ref": {"kind": "knowledge_result", "task_id": "t"}}})
