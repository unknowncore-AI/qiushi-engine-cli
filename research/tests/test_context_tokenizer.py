from concurrent.futures import ThreadPoolExecutor
from hashlib import sha1
import os
from pathlib import Path
import sys
import tempfile
from threading import Barrier
from time import sleep
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

from aros_research.context import measurement
from aros_research.support_api import summary_counter


class ContextTokenizerTests(unittest.TestCase):
    def setUp(self):
        measurement._encoding.cache_clear()
        self.addCleanup(measurement._encoding.cache_clear)

    def test_simultaneous_sessions_share_one_vocabulary_load(self):
        start = Barrier(8)
        encoder = object()

        def load(module):
            sleep(0.03)  # Let the other readers enter during a cold load.
            return encoder

        def read(_):
            start.wait(timeout=10)
            return measurement._encoding()

        with patch.object(measurement, "_load_vocabulary", side_effect=load) as build, \
                ThreadPoolExecutor(max_workers=8) as pool:
            self.assertEqual(list(pool.map(read, range(8))), [encoder] * 8)
            build.assert_called_once()

    def test_ordinary_counts_match_without_registering_a_second_owner(self):
        import tiktoken
        config = dict(name="fixture", pat_str=r"(?s).+",
                      mergeable_ranks={bytes([i]): i for i in range(256)} | {b"aa": 256},
                      special_tokens={"<|endoftext|>": 257})
        public = tiktoken.Encoding(**config)
        registry = SimpleNamespace(ENCODINGS={}, ENCODING_CONSTRUCTORS={"o200k_base": lambda: config})
        module = SimpleNamespace(registry=registry, Encoding=tiktoken.Encoding,
                                 list_encoding_names=lambda: ["o200k_base"], get_encoding=Mock(return_value=public))
        private = measurement._planning_encoding(module)
        module.get_encoding.assert_not_called()
        self.assertEqual(registry.ENCODINGS, {})
        with patch.object(measurement, "_encoding", return_value=private):
            for text in ("", "aaa", "光路 λ 🔬", "<|endoftext|>", "\ud83d\ude03", "\ud800!"):
                self.assertEqual(measurement.text_size(text), len(public.encode_ordinary(text)))
        registry.ENCODINGS["o200k_base"] = public
        self.assertIs(measurement._planning_encoding(module), public)
        self.assertIs(registry.ENCODINGS["o200k_base"], public)

    def test_offline_history_estimate_does_not_relax_other_limits(self):
        tokenizer = Mock()
        tokenizer.get_encoding.side_effect = OSError("offline")
        with patch.dict(sys.modules, tiktoken=tokenizer), self.assertWarnsRegex(RuntimeWarning, "vocabulary"):
            prose = "Measure the rate at steady state. " * 100
            values = {"messages": [{"content": [{"type": "text", "text": prose}]}]}
            planned = measurement.measure(values, for_history=True)
            raw = measurement.measure(values)
            self.assertEqual(planned["measure"], "history_estimate")
            self.assertLess(planned["tokens"], raw["tokens"])
            self.assertEqual(planned["text_bytes"], raw["tokens"])
            self.assertEqual(raw["measure"], "utf8_byte_estimate")
            self.assertIsNone(summary_counter())
            self.assertGreater(measurement.history_size("0.002, -8.75"), len("0.002, -8.75") // 2)
            self.assertGreater(measurement.history_size("qAzBkCdP"), measurement.history_size("sentence"))
            self.assertGreater(measurement.history_size("温度"), len("温度"))
            self.assertLess(measurement.history_size("温度"), len("温度".encode()))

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
        with patch.dict(sys.modules, tiktoken=None), self.assertWarnsRegex(RuntimeWarning, "history") as missing:
            self.assertEqual(measurement.text_size("温度"), 6)
            self.assertEqual(measurement.measure({})["measure"], "utf8_byte_estimate")
            self.assertIsNone(summary_counter())
        self.assertIn("UTF-8", str(missing.warning))
