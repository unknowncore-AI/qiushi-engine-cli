import json
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import Mock

from aros_research.client import HarnessError
from aros_research.knowledge.acquisition import AcquisitionService
from aros_research.knowledge.model_view import result_view
from aros_research.knowledge.service import KnowledgeService
from aros_research.knowledge.work import AcquisitionDiscovery


class WorkspaceAcquisitionTests(unittest.TestCase):
    def test_workspace_read_errors_stay_with_the_source_across_restart(self):
        root = Path(self.enterContext(TemporaryDirectory())).resolve()
        scope = {"user_id": "reader", "workspace_id": "notes"}
        universe = Mock(exact_scope=False)
        universe.history.return_value = {"items": []}
        gateway = Mock()
        missing = HarnessError(404, {"code": "not_found", "retryable": False, "message": "Missing input"})
        changing = HarnessError(409, {"code": "snapshot_source_changed", "retryable": True})
        gateway.file_stat.side_effect = [missing, {"kind": "file"}, {"kind": "directory"}, {"kind": "directory"}]
        gateway.observe_files.return_value = {"items": [{"state": "present"}]}
        gateway.open_file.side_effect = missing
        gateway.capture_directory.side_effect = [changing, missing]

        def open_service():
            return AcquisitionService(universe, root / "state.sqlite", workspace_root=root, gateway=gateway)

        options = {"scope": scope, "operation_id": "inputs", "max_workers": 1}
        first = open_service().acquire([str(root / name) for name in ("gone", "moved", "changing")], **options)
        self.assertEqual((first["status"], first["finished"]), ("pending", 2))
        final = open_service().resume(**options)
        self.assertEqual(final["finished"], 3)
        self.assertEqual(open_service().resume(**options), final)
        visible = result_view("acquire", final)["items"]
        self.assertEqual([(i["ordinal"], i["source"]["name"], i["status"], i["error"]["code"]) for i in visible],
                         [(i, name, "download_failed", "not_found") for i, name in enumerate(("gone", "moved", "changing"))])
        self.assertEqual(gateway.file_stat.call_count, 4)
        self.assertEqual(gateway.capture_directory.call_count, 2)
        universe.publish.assert_not_called()

    def test_discovery_uses_the_saved_workspace_without_contacting_the_host(self):
        root = Path(self.enterContext(TemporaryDirectory())).resolve()
        scope = {"user_id": "reader", "workspace_id": "notes"}
        path = root / "state.sqlite"
        AcquisitionService(None, path, workspace_root=root).prepare(
            [str(root / "sample.txt")], scope=scope, operation_id="sample")
        gateway = Mock()
        gateway.capabilities.side_effect = AssertionError("Host is offline")
        service = KnowledgeService(None, state_path=path, gateway=gateway, search_providers=[])
        self.addCleanup(service.close)

        for preferred in ([], [("sample", scope)]):
            item, = AcquisitionDiscovery(1).pending(service, preferred=preferred)
            self.assertEqual(item[0], "acquisition")
            self.assertEqual(json.loads(item[1]), {"operation_id": "sample", "scope": scope, "ordinal": 0})
        gateway.capabilities.assert_not_called()
