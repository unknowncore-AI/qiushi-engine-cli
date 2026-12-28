from unittest import TestCase
from unittest.mock import patch
from urllib.error import URLError

from aros_research.client import HttpHarnessClient, LocalHostRefused
from aros_research.worker import retry_delay


class HostRestartTests(TestCase):
    def test_only_a_refused_local_connection_gets_the_short_retry(self):
        for url, reason, immediate in (
            ("http://127.0.0.1:8780", ConnectionRefusedError(), True),
            ("http://[::1]:8780", ConnectionRefusedError(), True),
            ("http://localhost:8780", TimeoutError(), False),
            ("https://remote.example", ConnectionRefusedError(), False),
        ):
            client = HttpHarnessClient(url)
            with self.subTest(url=url), patch.object(client._opener, "open", side_effect=URLError(reason)) as send:
                with self.assertRaises(URLError) as failure:
                    client.capabilities()
                send.assert_called_once()
                local = isinstance(failure.exception, LocalHostRefused)
                self.assertEqual(local, immediate)
                self.assertIs(failure.exception.reason, reason)
                with patch("aros_research.worker.random.uniform", side_effect=lambda low, high: high):
                    self.assertEqual(retry_delay(1, local_refusal=local), 1 if immediate else 30)
                    self.assertEqual(retry_delay(20, local_refusal=local), 300)
