from unittest import TestCase
from unittest.mock import patch
from urllib.error import URLError

from aros_research.client import HarnessError, HttpHarnessClient
from aros_research.worker import _host_refused, retry_delay


class HostRestartTests(TestCase):
    def test_connection_refusal_is_distinct_from_timeout_and_remote_failure(self):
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
                local = _host_refused(failure.exception)
                self.assertEqual(local, immediate)
                self.assertIs(failure.exception.reason, reason)
                with patch("aros_research.worker.random.uniform", side_effect=lambda low, high: high):
                    self.assertEqual(retry_delay(1, host_refusal=local), 1 if immediate else 30)
                    self.assertEqual(retry_delay(20, host_refusal=local), 300)

    def test_only_explicit_shutdown_refusal_gets_the_short_retry_on_http_errors(self):
        self.assertTrue(_host_refused(HarnessError(503, {"code": "host_draining"})))
        self.assertFalse(_host_refused(HarnessError(503, {"code": "unavailable"})))
        self.assertFalse(_host_refused(HarnessError(429, {"code": "rate_limit"})))
