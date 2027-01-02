"""Read published research results from a running service."""
from __future__ import annotations

from collections.abc import Iterator
from typing import Any, BinaryIO
from urllib.parse import quote, urlencode

from .client import HttpHarnessClient


class ResearchResults:
    """Read messages, step records and files with the access of an existing Host connection."""

    def __init__(self, host: HttpHarnessClient):
        self._host = host

    @staticmethod
    def _session_path(session_id: str) -> str:
        if session_id in ("", ".", ".."):
            raise ValueError("Expected a session ID")
        return "/v1/research/sessions/" + quote(session_id, safe="")

    def _page(self, session_id: str, **query) -> dict:
        query["file_errors"] = 1
        return self._host._json(self._session_path(session_id) + "/messages?" + urlencode(query))

    def step(self, session_id: str, number: int | None = None, *,
             previous_files: bool = False, files_only: bool = False) -> dict:
        """Read a committed step, defaulting to the latest one.

        With previous_files, a step without files can include trace.previous_files_step.
        Use files_only for downloads that need file bindings and errors without the research history.
        """
        if number is not None and (type(number) is not int or number < 1):
            raise ValueError("Expected a positive step number. Use messages for preparation files.")
        path = self._session_path(session_id)
        query = "?view=workspace&projection=outputs"
        if number is not None:
            query += f"&step={number}"
        # A full record supplies its own hint. Do not search older Steps twice.
        if not (files_only and previous_files):
            query += "&previous_files=0"
        session = self._host._json(path + query)
        if session["id"] != session_id:
            raise ValueError("The service returned a different session")
        step = next((s for s in reversed(session["steps"]) if s["status"] == "committed"
                     and (number is None or s["ordinal"] == number)), None)
        if step is None:
            target = f"Step {number} is missing or uncommitted" if number else "No committed steps"
            raise LookupError(f"{target} in session {session_id}")
        step_id = step["id"]
        if not step_id or step_id in (".", "..") or not step["run_id"]:
            raise ValueError("Missing step or run identity")
        # Older services ignore the projection and return a workspace directory.
        if files_only and "outputs" in step and "session_id" in step:
            if step["session_id"] != session_id:
                raise ValueError("The service returned a step from a different session")
            return step
        query = "?view=record"
        if previous_files and step["ordinal"] > 1:
            query += "&previous_files=1"
        record = self._host._json(path + "/steps/" + quote(step_id, safe="") + query)
        if record["session_id"] != session_id or any(
            record[key] != step[key] for key in ("id", "run_id", "ordinal", "status")
        ):
            raise ValueError("The step changed while reading its publication")
        return record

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
