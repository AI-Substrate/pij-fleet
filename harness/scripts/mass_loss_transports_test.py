import io
import json
import tempfile
import unittest
import urllib.error
from pathlib import Path

from mass_loss_outbox import Alert, RetryAfter
from mass_loss_transports import Outpost, Telegram


class Response:
    def __init__(self, status, data):
        self.status = status
        self.body = json.dumps(data).encode()

    def __enter__(self):
        return self

    def __exit__(self, *args):
        pass

    def read(self, size):
        return self.body[:size]


class TransportTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        root = Path(self.temp.name)
        self.credentials = root / "telegram.env"
        self.credentials.write_text("TELEGRAM_BOT_TOKEN=fake\nTELEGRAM_CHAT_ID=123\n")
        self.header = root / "header"
        self.header.write_text("X-Fake: test")
        self.alert = Alert("incident-1", "detected", ("pij-test-seat",))

    def tearDown(self):
        self.temp.cleanup()

    def test_telegram_receipt_and_repeat(self):
        def fake(request, timeout):
            body = json.loads(request.data)
            self.assertTrue(body["text"].startswith("repeat Fleet incident-1"))
            return Response(200, {"ok": True, "result": {"message_id": 42}})

        self.assertEqual(Telegram(self.credentials, fake).send(self.alert, repeat=True), "42")

    def test_telegram_rejection_and_retry_after(self):
        def fake(request, timeout):
            raise urllib.error.HTTPError(request.full_url, 429, "", {}, io.BytesIO(
                b'{"parameters":{"retry_after":120}}'
            ))

        with self.assertRaises(RetryAfter) as error:
            Telegram(self.credentials, fake).send(self.alert, repeat=False)
        self.assertEqual(error.exception.milliseconds, 120_000)

    def test_outpost_conflict_matches_original_without_recreate(self):
        calls = []

        def fake(request, timeout):
            calls.append(request)
            if request.get_method() == "POST":
                raise urllib.error.HTTPError(request.full_url, 409, "", {}, None)
            return Response(200, {"ok": True, "data": {
                "id": "fleet:incident-1",
                "messages": [{"role": "agent", "text": self.alert.text(repeat=False)}],
            }})

        result = Outpost(self.header, fake).send(self.alert, repeat=False)
        self.assertEqual(result, "fleet:incident-1")
        self.assertEqual([request.get_method() for request in calls], ["POST", "GET"])

    def test_outpost_deleted_thread_does_not_create_new_key(self):
        calls = []

        def fake(request, timeout):
            calls.append(request)
            if request.get_method() == "GET":
                return Response(200, {"ok": True, "data": {
                    "id": "fleet:incident-1", "trashedAt": "deleted",
                }})
            raise AssertionError("must not create a replacement")

        result = Outpost(self.header, fake).send(self.alert, repeat=True)
        self.assertEqual(result, "handled:fleet:incident-1")
        self.assertEqual(len(calls), 1)

    def test_outcome_has_separate_fixed_thread(self):
        def fake(request, timeout):
            body = json.loads(request.data)
            self.assertEqual(body["key"], "fleet:incident-1-outcome")
            return Response(201, {"ok": True, "data": {"id": body["key"]}})

        alert = Alert("incident-1", "outcome", ())
        self.assertEqual(Outpost(self.header, fake).send(alert, repeat=False), "fleet:incident-1-outcome")
