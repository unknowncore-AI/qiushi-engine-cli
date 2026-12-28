import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase

from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.knowledge.request_tool import KNOWLEDGE_REQUEST_TOOL
from aros_research.long_memory import LongMemoryService
from aros_research.long_memory.agent import execution, public_tools
from aros_research.source_tools import READ_SOURCE_TOOL
from aros_research.spirit.memory import SpiritMemory


class MemoryToolScopeTests(TestCase):
    def test_new_memory_runs_read_sources_and_keep_drafts_separate(self):
        root = Path(self.enterContext(TemporaryDirectory()))
        db = connect(root / "study.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        names = ["read", "write", "edit", "list", "image", "search"]
        others = ["shell", "job", "git", "ttcs", "mcp", "extensions", "remote_compute", "custom"]
        actions = ["find", "asset", "read_pdf", "read_document", "delete", "upload", "download"]
        tools = [{"name": name} for name in names + others]
        tools += [{"name": "files", "input_schema": {"properties": {"action": {"enum": actions}}}},
                  KNOWLEDGE_REQUEST_TOOL, READ_SOURCE_TOOL]
        scope = {"user_id": "owner", "workspace_id": "lab"}
        model = {"model": "fixture"}
        sid = service.create_session("Study a spectrum.", workspace_root=str(root), scope=scope,
                                     model=model, tools=tools, sync_instruction_files=False)["id"]
        session = service.store.require("research_sessions", sid)
        original = session["tools"]
        config = execution(service, session)
        owner = LongMemoryService(root / "memory.sqlite", None, None)
        request = {"plan": {"session_id": sid, "kind": "sparse", "job_id": "task"}, "scope": scope,
                   "config": {**config, "budget_group_id": "study", "budget": {}, "workspace_root": str(root),
                              "model": model, "models": {}, "fallback_models": []}}
        navigator = owner._run_spec(request, "history", {}, 1000)
        spirit = SpiritMemory(service)._plan_request(sid, {"force": True}, None, None, None)["spec"]
        for run in (navigator, spirit):
            catalog = {tool["name"]: tool for tool in run["tools"]}
            self.assertEqual(set(catalog), {*names, "files", "read_source"})
            self.assertEqual(catalog["files"]["input_schema"]["properties"]["action"]["enum"], actions[:4])
            self.assertEqual(run["external_tools"], ["read_source"])
            self.assertEqual(run["write_scope"], {"roots": [run["working_directory"]]})
        self.assertFalse(Path(navigator["working_directory"]).is_relative_to(spirit["working_directory"]))
        self.assertFalse(Path(spirit["working_directory"]).is_relative_to(navigator["working_directory"]))
        self.assertEqual(session["tools"], original)
        self.assertIn("knowledge", {tool["name"] for tool in json.loads(original)})

    def test_legacy_source_read_is_preserved_without_delegation(self):
        legacy = {"name": "knowledge", "input_schema": {"properties": {"action": {"enum": ["read", "save"]}}}}
        self.assertEqual(public_tools([legacy]), [READ_SOURCE_TOOL])
        self.assertEqual(public_tools([legacy, READ_SOURCE_TOOL]), [READ_SOURCE_TOOL])
        self.assertEqual(public_tools([KNOWLEDGE_REQUEST_TOOL]), [])
        self.assertEqual(public_tools([{"name": "files"}]), [])
