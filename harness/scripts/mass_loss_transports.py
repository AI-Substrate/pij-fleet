"""Direct HTTP notification adapters; credentials never enter the outbox."""

import json
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

from mass_loss_outbox import Alert, Rejected, RetryAfter, TEST_TEXT


def _json_response(opener, request):
    with opener(request, timeout=15) as response:
        body = response.read(64 * 1024 + 1)
        if len(body) > 64 * 1024:
            raise ValueError("oversized response")
        return response.status, json.loads(body)


def _retry_or_reject(error):
    if error.code == 429:
        try:
            response = json.loads(error.read(64 * 1024))
            seconds = int(response.get("parameters", {}).get("retry_after", 0))
        except (ValueError, TypeError):
            seconds = 0
        raise RetryAfter(max(0, seconds) * 1000) from None
    if 400 <= error.code < 500:
        raise Rejected() from None
    raise OSError("notification unavailable") from None


class Telegram:
    def __init__(self, credential_file: Path, opener=urllib.request.urlopen):
        self.credential_file = credential_file
        self.opener = opener

    def send(self, alert: Alert, *, repeat: bool) -> str:
        config = {}
        for line in self.credential_file.read_text().splitlines():
            key, separator, value = line.partition("=")
            if separator and key.strip() in ("TELEGRAM_BOT_TOKEN", "TELEGRAM_CHAT_ID"):
                config[key.strip()] = value.strip().strip("'\"")
        token = config["TELEGRAM_BOT_TOKEN"]
        chat_id = config["TELEGRAM_CHAT_ID"]
        if not token or not chat_id:
            raise ValueError("missing Telegram configuration")
        request = urllib.request.Request(
            f"https://api.telegram.org/bot{token}/sendMessage",
            data=json.dumps({"chat_id": chat_id, "text": alert.text(repeat=repeat)}).encode(),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        try:
            status, data = _json_response(self.opener, request)
        except urllib.error.HTTPError as error:
            _retry_or_reject(error)
        if status != 200 or data.get("ok") is not True:
            raise OSError("Telegram did not accept alert")
        message_id = data.get("result", {}).get("message_id")
        if type(message_id) is not int:
            raise ValueError("missing Telegram receipt")
        return str(message_id)


class Outpost:
    def __init__(self, header_file: Path, opener=urllib.request.urlopen):
        self.header_file = header_file
        self.opener = opener

    def _lookup(self, key: str, alert: Alert, headers: dict[str, str]):
        encoded = urllib.parse.quote(key, safe="")
        request = urllib.request.Request(
            f"http://127.0.0.1:8765/api/chat/threads/{encoded}?file=%2Fprojects",
            headers=headers,
        )
        try:
            status, data = _json_response(self.opener, request)
        except urllib.error.HTTPError as error:
            if error.code == 404:
                return "absent", None
            _retry_or_reject(error)
        thread = data.get("data", {})
        if status != 200 or data.get("ok") is not True or thread.get("id") != key:
            raise OSError("Outpost thread lookup inconclusive")
        if thread.get("trashedAt"):
            return "handled", f"handled:{key}"
        messages = thread.get("messages")
        if not isinstance(messages, list) or not messages:
            raise OSError("Outpost thread lookup incomplete")
        first = messages[0]
        if (
            isinstance(first, dict)
            and first.get("role") == "agent"
            and isinstance(first.get("text"), str)
            and (first["text"] == TEST_TEXT if alert.stage == "test"
                 else first["text"].startswith(f"Fleet {alert.incident} {alert.stage}:"))
        ):
            return "accepted", key
        return "collision", None

    def send(self, alert: Alert, *, repeat: bool) -> str:
        header = self.header_file.read_text().strip()
        name, separator, value = header.partition(":")
        if not separator or not name.strip() or not value.strip() or "\n" in header or "\r" in header:
            raise ValueError("invalid Outpost header")
        key = f"fleet:{alert.incident}" + (
            f"-{alert.stage}" if alert.stage in ("outcome", "recovery", "late") else "")
        if alert.stage == "test":
            key += f"-{alert.occurred_at_ms}"
        headers = {name.strip(): value.strip()}
        for suffix in ("", "-retry"):
            if repeat or suffix:
                status, found = self._lookup(key + suffix, alert, headers)
                if status in ("accepted", "handled"):
                    return found
                if status == "collision":
                    continue
            request = urllib.request.Request(
                "http://127.0.0.1:8765/api/chat/agent-threads",
                data=json.dumps({
                    "file": "/projects",
                    "title": {"test": "TEST fleet watcher", "recovery": "Fleet recovery",
                              "late": "Fleet recovery"}.get(alert.stage, "Fleet loss"),
                    "text": alert.text(repeat=False),
                    "key": key + suffix,
                }).encode(),
                headers={"Content-Type": "application/json", name.strip(): value.strip()},
                method="POST",
            )
            try:
                status, data = _json_response(self.opener, request)
            except urllib.error.HTTPError as error:
                if error.code != 409:
                    _retry_or_reject(error)
                state, found = self._lookup(key + suffix, alert, headers)
                if state in ("accepted", "handled"):
                    return found
                if state == "absent":
                    raise OSError("Outpost conflict not yet visible")
                continue
            if status != 201 or data.get("ok") is not True:
                raise OSError("Outpost did not accept alert")
            receipt = data.get("data", {}).get("id")
            if receipt != key + suffix:
                raise ValueError("missing Outpost receipt")
            return receipt
        raise OSError("Outpost incident key conflict")
