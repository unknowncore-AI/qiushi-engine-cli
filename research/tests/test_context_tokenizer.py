from hashlib import sha1
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

from aros_research.context import measurement
from aros_research.support_api import summary_counter


class ContextTokenizerTests(unittest.TestCase):
    def setUp(self):
        measurement._encoding.cache_clear()
        self.addCleanup(measurement._encoding.cache_clear)

    def test_direct_installed_python_uses_its_vocabulary_and_preserves_cache_choices(self):
        key = sha1(b"https://openaipublic.blob.core.windows.net/encodings/o200k_base.tiktoken").hexdigest()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "bin").mkdir()
            binary = root / "bin/origo"
            binary.touch()
            cache = root / "python/tokenizer-cache"
            cache.mkdir(parents=True)
            custom = root / "custom cache"
            custom.mkdir()

            def check(env, expected):
                with self.subTest(env=env), patch.dict(os.environ, env, clear=True), \
                        patch.object(sys, "prefix", str(root / "venv")), \
                        patch("tiktoken.get_encoding") as load:
                    measurement._encoding.cache_clear()
                    load.side_effect = lambda name: os.environ.get("TIKTOKEN_CACHE_DIR",
                                                                   os.environ.get("DATA_GYM_CACHE_DIR"))
                    self.assertEqual(measurement._encoding(), str(expected))
                    self.assertIs(summary_counter(), measurement.text_size)
                    load.assert_called_once_with("o200k_base")
                    self.assertEqual(dict(os.environ), env)

            check({}, cache)
            check({"TIKTOKEN_CACHE_DIR": ""}, cache)
            check({"TIKTOKEN_CACHE_DIR": "custom"}, "custom")
            check({"DATA_GYM_CACHE_DIR": "legacy"}, "legacy")
            (cache / key).touch()
            check({"TIKTOKEN_CACHE_DIR": str(custom)}, cache)
            check({"DATA_GYM_CACHE_DIR": "missing"}, cache)
            check({"TIKTOKEN_CACHE_DIR": "", "DATA_GYM_CACHE_DIR": "missing"}, cache)
            (custom / key).touch()
            check({"TIKTOKEN_CACHE_DIR": str(custom)}, custom)
            check({"DATA_GYM_CACHE_DIR": str(custom)}, custom)
            check({"TIKTOKEN_CACHE_DIR": "", "DATA_GYM_CACHE_DIR": str(custom)}, custom)
            binary.rename(root / "bin/origo.exe")
            check({"TIKTOKEN_CACHE_DIR": "missing"}, cache)

    def test_missing_source_dependency_warns_and_never_reports_bytes_as_summary_tokens(self):
        with patch.dict(sys.modules, tiktoken=None), self.assertWarnsRegex(RuntimeWarning, "history"):
            self.assertEqual(measurement.text_size("温度"), 6)
            self.assertEqual(measurement.measure({})["measure"], "utf8_byte_estimate")
            self.assertIsNone(summary_counter())
