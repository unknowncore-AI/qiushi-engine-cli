"""Connection lifecycle with a subprocess Connect fixture, without real instruments."""
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch

from aros_extensions import ExtensionStore, PackageConflict
from aros_extensions.sources import ExtensionSources


CONNECT_INSTALLER = '''
import argparse, json, shutil
from pathlib import Path
p = argparse.ArgumentParser()
for name in ("name", "output", "iop-python", "ssh", "remote-iop", "lab-home", "remote", "token-env"):
    p.add_argument("--" + name)
p.add_argument("--local", action="store_true")
a = p.parse_args()
root = Path(a.output) / a.name
root.mkdir(parents=True)
if a.remote:
    profile = {"mode": "remote", "endpoint": a.remote, "python": a.iop_python, "credential": {"env": a.token_env}}
else:
    profile = {"mode": "local" if a.local else "ssh", "home": a.lab_home}
    profile.update({"python": a.iop_python} if a.local else {"host": a.ssh, "remote_iop": a.remote_iop})
(root / "connection.json").write_text(json.dumps(profile))
shutil.copyfile(Path(__file__).with_name("bridge.py"), root / "bridge.py")
(root / "plugin.json").write_text(json.dumps({"name": a.name,
    "version": Path(__file__).with_name("version").read_text(), "mcpServers": {"lab": {
        "command": "${RESEARCH_PYTHON}", "args": ["${PACKAGE_ROOT}/bridge.py"],
        "env": {a.token_env: "${" + a.token_env + "}"} if a.remote else {}}}}))
print(json.dumps({"research_os": str(root)}))
'''

CONNECT_BRIDGE = '''
import json, os, subprocess, sys
from pathlib import Path
from urllib.request import Request, urlopen
profile = json.loads(Path(__file__).with_name("connection.json").read_text())
request = json.loads(sys.stdin.readline())
assert request["method"] == "tools/call" and request["params"]["name"] == "observe"
if profile["mode"] == "remote":
    service_request = Request(profile["endpoint"] + "/v1/status",
                              headers={"Authorization": "Bearer " + os.environ[profile["credential"]["env"]]})
    with urlopen(service_request, timeout=5) as response:
        content = response.read().decode()
elif profile["mode"] == "local":
    probe = "import json,os,sys; from pathlib import Path; print(json.dumps({'value': (Path(sys.argv[1]) / 'result.csv').read_text(), 'python': sys.executable, 'cwd': os.getcwd()}))"
    argv = [profile["python"], "-c", probe, profile["home"]]
else:
    argv = [sys.executable, os.environ["IOP_TEST_TRANSPORT"], profile["host"], profile["remote_iop"], profile["home"]]
if profile["mode"] != "remote":
    result = subprocess.run(argv, check=True, capture_output=True, text=True)
    content = result.stdout.strip()
print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": {
    "content": [{"type": "text", "text": content}]}}))
'''


class IopConnectionLifecycleTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.workspace = self.root / "Research"
        self.workspace.mkdir()
        self.store = None
        self.reopen()
        self.addCleanup(lambda: self.store.close())
        self.lab = self.root / "existing measurements"
        self.lab.mkdir()
        (self.lab / "result.csv").write_text("value\n42\n")
        (self.lab / "config.json").write_text('{"instrument":"simulator","port":45123}')

    def reopen(self):
        if self.store:
            self.store.close()
        self.store = ExtensionStore(self.workspace / "System/state/extensions", working_root=self.workspace)
        self.sources = ExtensionSources(self.store)

    def release(self, version):
        connector = self.root / ("connect-" + version)
        connector.mkdir()
        (connector / "install.py").write_text(CONNECT_INSTALLER)
        (connector / "bridge.py").write_text(CONNECT_BRIDGE)
        (connector / "version").write_text(version)
        release = {"tag_name": "iop-v" + version, "draft": False, "prerelease": False,
                   "assets": [{"name": "IOP-Connect-" + version + ".zip", "browser_download_url": str(connector)}]}
        return patch.object(self.sources, "_cached_json", return_value=[release])

    def observe(self, receipt, *, env=None):
        package = self.workspace / receipt["path"]
        manifest = json.loads((package / "plugin.json").read_text())
        server = manifest["mcpServers"]["lab"]
        def expand(value):
            return value.replace("${RESEARCH_PYTHON}", sys.executable).replace("${PACKAGE_ROOT}", str(package))
        environment = {**os.environ, **server["env"], **(env or {})}
        for key, credential in server.get("env_refs", {}).items():
            self.assertEqual(credential["prefix"], "")
            self.assertTrue(credential["reference"].startswith("env:"))
            environment[key] = environment[credential["reference"].removeprefix("env:")]
        reply = subprocess.run([expand(server["command"]), *(expand(value) for value in server["args"])],
                               input=json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                                 "params": {"name": "observe"}}) + "\n",
                               cwd=self.workspace, env=environment,
                               capture_output=True, text=True, check=True, timeout=10)
        return json.loads(json.loads(reply.stdout)["result"]["content"][0]["text"])

    def exercise_upgrade(self, configuration, *, env=None):
        before = {path.name: path.read_bytes() for path in self.lab.iterdir()}
        with patch("aros_extensions.iop_deployment.archive_root", side_effect=lambda cache, asset: Path(asset["url"])), patch(
                "aros_extensions.iop_deployment.prepare_runtime", side_effect=AssertionError("reuse must not deploy a runtime")), patch(
                "aros_extensions.source_catalog.RepositoryCatalog.files", return_value={"files": {}}), patch(
                "aros_extensions.iop_deployment.shutil.which", return_value=sys.executable):
            with self.release("0.8.5"):
                card = self.sources.search(kind="plugin", source_id="iop-lab")["items"][0]
                selected = self.sources.inspect(entry_id=card["entry_id"])["entry"]
                first = self.sources.install(selected["entry_id"], "original", name="retained-lab", configuration=configuration)
            profile = (self.workspace / first["path"] / "connection.json").read_bytes()
            if configuration["deployment"] == "remote":
                manifest = json.loads((self.workspace / first["path"] / "plugin.json").read_text())
                self.assertEqual(manifest["mcpServers"]["lab"]["env_refs"]["IOP_TOKEN"],
                                 {"reference": configuration["IOP_TOKEN"], "prefix": ""})
                self.assertNotIn("IOP_TOKEN", manifest["mcpServers"]["lab"]["env"])
                self.assertIn({"kind": "service", "uri": configuration["endpoint"]}, manifest["environment"]["resources"])
            observed = self.observe(first, env=env)
            self.reopen()
            with self.release("0.8.6"):
                installed = self.sources.search(kind="plugin", source_id="installed", query="retained-lab")["items"][0]
                detail = self.sources.inspect(entry_id=installed["entry_id"])
                selected = detail["entry"]
                self.assertEqual(selected["installed"]["ref"]["name"], "retained-lab")
                if configuration["deployment"] == "remote":
                    self.assertEqual({field["name"]: field["default"] for field in detail["requirements"]}, configuration)
                with self.assertRaisesRegex(PackageConflict, "expected_revision"):
                    self.sources.install(selected["entry_id"], "missing-revision")
                updated = self.sources.install(selected["entry_id"], "upgrade", expected_revision=first["revision"])
                self.assertEqual(updated["path"], first["path"])
                self.assertNotEqual(updated["revision"], first["revision"])
                self.assertEqual((self.workspace / updated["path"] / "connection.json").read_bytes(), profile)
                self.assertEqual(self.observe(updated, env=env), observed)
                self.assertIsNone(self.store.current("plugin", "iop-lab"))
                second = self.sources.install(selected["entry_id"], "second", name="second-lab", configuration=configuration)
                self.assertEqual(self.store.current("plugin", "retained-lab"), updated)
                self.store.uninstall(kind="plugin", name="retained-lab", operation_id="remove", expected_revision=updated["revision"])
                self.assertEqual(self.sources.install(selected["entry_id"], "upgrade", expected_revision=first["revision"]), updated)
                self.assertIsNone(self.store.current("plugin", "retained-lab"))
                self.assertEqual(self.store.current("plugin", "second-lab"), second)
        self.assertEqual({path.name: path.read_bytes() for path in self.lab.iterdir()}, before)
        self.assertFalse((self.workspace / "System/software/iop").exists())
        return observed

    def test_existing_interpreter_and_lab_survive_reopen_and_unnamed_upgrade(self):
        observed = self.exercise_upgrade({"deployment": "existing", "iop_python": sys.executable, "lab_home": str(self.lab)})
        self.assertEqual(observed, {"value": "value\n42\n", "python": sys.executable, "cwd": str(self.workspace)})

    def test_ssh_profile_survives_unnamed_upgrade_with_simulated_transport(self):
        transport = self.root / "ssh_transport.py"
        transport.write_text("import json,sys\nfrom pathlib import Path\n"
                             "assert sys.argv[1:] == ['scientist@lab-alias', '/opt/iop/bin/iop', '/srv/measurements']\n"
                             f"print(json.dumps({{'value': Path({str(self.lab / 'result.csv')!r}).read_text(), 'host': sys.argv[1]}}))\n")
        observed = self.exercise_upgrade({"deployment": "ssh", "ssh_host": "scientist@lab-alias",
                                          "remote_iop": "/opt/iop/bin/iop", "lab_home": "/srv/measurements"},
                                         env={"IOP_TEST_TRANSPORT": str(transport)})
        self.assertEqual(observed, {"value": "value\n42\n", "host": "scientist@lab-alias"})

    def test_remote_service_and_credential_reference_survive_reopen_and_upgrade(self):
        calls = []

        class Service(BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path != "/v1/status" or self.headers.get("Authorization") != "Bearer fixture-token":
                    self.send_error(403)
                    return
                calls.append(self.path)
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"service":"retained-laboratory"}')

            def log_message(self, *args):
                pass

        service = ThreadingHTTPServer(("127.0.0.1", 0), Service)
        self.addCleanup(service.server_close)
        worker = threading.Thread(target=service.serve_forever, daemon=True)
        worker.start()
        self.addCleanup(worker.join)
        self.addCleanup(service.shutdown)
        configuration = {"deployment": "remote", "endpoint": f"http://127.0.0.1:{service.server_port}",
                         "iop_python": sys.executable, "IOP_TOKEN": "env:LAB_ACCESS_TOKEN"}
        observed = self.exercise_upgrade(configuration, env={"LAB_ACCESS_TOKEN": "fixture-token"})
        self.assertEqual(observed, {"service": "retained-laboratory"})
        self.assertEqual(calls, ["/v1/status", "/v1/status"])
        self.assertFalse((self.workspace / "System/state/iop").exists())

    def test_remote_client_preparation_does_not_initialize_a_laboratory(self):
        with self.release("0.8.5"), patch(
                "aros_extensions.source_catalog.RepositoryCatalog.files", return_value={"files": {}}), patch(
                "aros_extensions.iop_deployment.archive_root", side_effect=lambda cache, asset: Path(asset["url"])), patch(
                "aros_extensions.iop_deployment.prepare_runtime", return_value=Path(sys.executable)) as prepare, patch(
                "aros_extensions.iop_deployment._command", side_effect=AssertionError("a remote client must not initialize a laboratory")):
            card = self.sources.search(kind="plugin", source_id="iop-lab")["items"][0]
            selected = self.sources.inspect(entry_id=card["entry_id"], connection="remote")["entry"]
            installed = self.sources.install(selected["entry_id"], "client", configuration={
                "deployment": "remote", "endpoint": "https://laboratory.example", "IOP_TOKEN": "connection:lab-service"})
        self.assertEqual(prepare.call_count, 1)
        profile = json.loads((self.workspace / installed["path"] / "connection.json").read_text())
        self.assertEqual(profile["mode"], "remote")
        self.assertNotIn("home", profile)
        self.assertFalse((self.workspace / "System/state/iop").exists())


if __name__ == "__main__":
    unittest.main()
