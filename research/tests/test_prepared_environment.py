import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from aros_research.environments import PreparationError, prepare_environment


class PreparedEnvironmentTests(unittest.TestCase):
    def test_read_only_publication_requires_the_original_request_and_version(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            saved = directory / "preparation-request.json"
            config = directory / "environment-config.json"
            unavailable = directory / "cache"
            unavailable.write_text("untouched")
            for options, kind in (({"base_python": "python"}, "python"), ({"preset": "research-tex"}, "toolchain")):
                request = dict(options, id="science", version="1", destination=root)
                definition = dict(kind=kind, id="science", version="1", backend_id="local")
                saved.write_text(json.dumps(request))
                config.write_text(json.dumps(definition))
                with patch("aros_research.environments._installation_lock", side_effect=PermissionError):
                    self.assertEqual(prepare_environment(dict(request, cache_dir=str(unavailable))), definition)
                    with self.assertRaisesRegex(ValueError, "different request"):
                        prepare_environment(dict(request, version="2"))
                    config.write_text(json.dumps(dict(definition, version="other")))
                    with self.assertRaises(PreparationError):
                        prepare_environment(request)
                    config.unlink()
                    with self.assertRaises(PermissionError):
                        prepare_environment(request)
            self.assertEqual(unavailable.read_text(), "untouched")
