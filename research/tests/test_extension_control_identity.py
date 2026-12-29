import json
from pathlib import Path
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import Mock

from aros_research import extension_api
from aros_research.extension_actions import handle_extension_call
from unittest.mock import patch


class ExtensionControlIdentityTests(unittest.TestCase):
    def test_package_and_service_discovery_follow_host_and_run_capabilities(self):
        from aros_research.extension_actions import catalog as extension_catalog
        from aros_research.tool_scope import catalog

        service = {"name": "mcp", "input_schema": {"properties": {
            "server": {"type": "string"}, "kind": {"enum": ["tool", "prompt"]},
            "method": {"enum": ["tools/call"]}, "params": {"type": "object"},
        }}}
        host = {"tools": [service]}
        legacy = extension_catalog(host["tools"], services=host.get("extension_services", False))
        self.assertEqual([tool["name"] for tool in legacy], ["mcp", "extensions"])
        old = legacy[1]["input_schema"]["properties"]
        host["extension_services"] = True
        combined, = extension_catalog(host["tools"], services=host.get("extension_services", False))
        scoped, = catalog({"write_scope": {"roots": ["contribution"]}}, [combined])
        fields = scoped["input_schema"]["properties"]
        actions = fields["action"]["enum"]
        self.assertTrue({"discover", "capabilities", "call", "receipt"} <= set(actions))
        self.assertNotIn("activate", actions)
        self.assertNotIn("source_path", fields)
        self.assertEqual(fields["method"]["enum"], ["tools/call"])
        self.assertTrue({"tool", "plugin"} <= set(fields["kind"]["enum"]))
        self.assertNotIn("call", old["action"]["enum"])
        self.assertNotIn("tool", old["kind"]["enum"])
        self.assertNotIn("server", old)

    def test_inspection_returns_one_environment_and_keeps_installation_handles(self):
        environment = {"resources": [
            {"title": "Experiment data", "path": "workspace:///Knowledge/optical%20data.csv"},
            {"kind": "data", "uri": "ssh://laboratory/srv/data"},
            {"kind": "knowledge", "ref": {"object_id": "method", "version_id": "edition-2"}},
        ]}
        original = {"entry": {"entry_id": "selected-source", "name": "method", "kind": "plugin",
                              "description": "Read the original sha256 field in this scientific method.",
                              "environment": environment, "publisher": {"icon": "card-only"}},
                    "environment": environment, "action": "install", "requirements": [], "components": ["mcp"]}
        with tempfile.TemporaryDirectory() as root, patch('aros_research.extension_actions.extensions.source_action', return_value=original):
            directory = "Sessions/optics/workspace"
            cwd = Path(root) / directory
            cwd.mkdir(parents=True)
            data = Path(root) / "Knowledge/optical data.csv"
            data.parent.mkdir()
            data.write_text("wavelength,reflectance\n550,0.04\n")
            result = handle_extension_call({"spec": {"workspace_root": root, "run_id": "main", "working_directory": directory}},
                {"name": "extensions", "tool_call_id": "inspect", "arguments": {"action": "source_inspect", "entry_id": "selected-source"}}, None)
            resources = json.loads(result["content"][0]["text"])["environment"]["resources"]
            self.assertEqual((cwd / resources[0]["path"]).read_text(), data.read_text())
        value = json.loads(result["content"][0]["text"])
        self.assertEqual(resources[0]["path"], "../../../Knowledge/optical data.csv")
        self.assertEqual(resources[1:], environment["resources"][1:])
        self.assertEqual(environment["resources"][0]["path"], "workspace:///Knowledge/optical%20data.csv")
        self.assertNotIn("environment", value["entry"])
        self.assertNotIn("publisher", value["entry"])
        self.assertEqual(value["entry"]["entry_id"], "selected-source")
        self.assertIn("sha256", value["entry"]["description"])
        self.assertIn("environment", original["entry"])

    def test_environment_search_and_inspection_share_model_paths(self):
        entry = {"entry_id": "lab", "name": "lab", "kind": "plugin",
                 "environment": {"resources": [{"kind": "data", "path": "workspace:///System/state/lab"}]},
                 "installed": {"path": "System/env/lab", "relative_to": "workspace", "base_revision": "installed"}}
        with tempfile.TemporaryDirectory() as root:
            run = {"spec": {"workspace_root": root, "run_id": "main", "working_directory": "projects/optics"}}
            for action, response, key in (("source_search", {"items": [entry]}, "items"),
                                          ("source_inspect", {"entry": entry}, "entry")):
                with self.subTest(action=action), patch('aros_research.extension_actions.extensions.source_action', return_value=response):
                    result = handle_extension_call(run, {"name": "extensions", "tool_call_id": action,
                        "arguments": {"action": action}}, None)
                value = json.loads(result["content"][0]["text"])[key]
                selected = value[0] if key == "items" else value
                self.assertEqual(selected["environment"]["resources"][0]["path"], "../../System/state/lab")
                self.assertEqual(selected["installed"]["path"], "../../System/env/lab")
                self.assertEqual(selected["installed"]["base_revision"], "installed")

    def test_main_tool_and_product_api_forward_their_original_command(self):
        gateway = SimpleNamespace(control_extension=Mock(return_value={
            "kind": "plugin", "name": "method", "revision": "selected", "state": "active", "server_ids": [], "errors": {},
        }))
        with tempfile.TemporaryDirectory() as root:
            run = {"spec": {"workspace_root": root, "run_id": "main"}}
            call = {"name": "extensions", "tool_call_id": "activation", "arguments": {
                "action": "activate", "kind": "plugin", "name": "method", "revision": "selected",
            }}
            result = handle_extension_call(run, call, gateway)
            self.assertEqual(json.loads(result["content"][0]["text"])["state"], "active")
            gateway.control_extension.assert_called_with("activate", command_id="main:activation", kind="plugin", name="method", revision="selected")
            extension_api.dispatch(SimpleNamespace(gateway=gateway), root, "POST", {}, call["arguments"], "product-command")
            gateway.control_extension.assert_called_with("activate", command_id="product-command", kind="plugin", name="method", revision="selected")

    def test_service_activation_without_revision_returns_actionable_invalid_request(self):
        gateway = SimpleNamespace(control_extension=Mock())
        with tempfile.TemporaryDirectory() as root:
            run = {"spec": {"workspace_root": root, "run_id": "main"}}
            result = handle_extension_call(run, {
                "name": "extensions", "tool_call_id": "missing-rev",
                "arguments": {"action": "activate", "kind": "mcp", "name": "wolfram"},
            }, gateway)
            self.assertTrue(result["is_error"])
            payload = json.loads(result["content"][0]["text"])
            self.assertEqual(payload["error"], "invalid_request")
            self.assertIn("revision", payload["message"])
            self.assertIn('extensions(action="discover"', payload["message"])
            gateway.control_extension.assert_not_called()
