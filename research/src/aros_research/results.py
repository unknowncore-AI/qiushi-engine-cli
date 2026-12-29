"""Read published research results from a running service."""
from __future__ import annotations

from collections.abc import Iterator
from typing import Any, BinaryIO
from urllib.parse import quote, urlencode

from .client import HttpHarnessClient


class ResearchResults:
    """Read messages and files with the access of an existing Host connection."""

    def __init__(self, host: HttpHarnessClient):
        self._host = host

    def _page(self, session_id: str, **query) -> dict:
        if session_id in ("", ".", ".."):
            raise ValueError("Expected a session ID")
        path = "/v1/research/sessions/" + quote(session_id, safe="") + "/messages"
        return self._host._json(path + "?" + urlencode(query))

    def messages(self, session_id: str, *, after: int = 0, page_size: int = 80) -> Iterator[dict]:
        """Read in sequence order. Save the last processed seq to continue later."""
        while True:
            page = self._page(session_id, after=after, limit=page_size)
            yield from page["items"]
            if not page["has_more"]:
                return
            after = page["next_after"]

    def message(self, session_id: str, message_id: str) -> dict:
        """Look up a full message ID, including a reply published before any research step."""
        if not message_id:
            raise ValueError("Expected a message ID")
        rows = self._page(session_id, message_ids=message_id)["items"]
        if not rows:
            raise LookupError(f"Message {message_id} was not found in session {session_id}")
        row, = rows
        if row["id"] != message_id or row["session_id"] != session_id:
            raise ValueError("The service returned a different message")
        return row

    def open_file(self, file: dict[str, Any]) -> BinaryIO:
        """Stream an outputs.files entry. Use a context manager to close it."""
        if file["mode"] == "current":
            return self._host.open_file(file["path"])
        if file["mode"] == "snapshot" and file.get("snapshot_id") and file.get("snapshot_path"):
            return self._host.open_file(file["snapshot_path"], snapshot_id=file["snapshot_id"])
        raise ValueError("Expected a current file or a snapshot with its ID and path")
