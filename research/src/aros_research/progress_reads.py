"""Combine overlapping SQLite progress polls before the read transaction starts."""
from concurrent.futures import Future
from threading import Lock

from .storage.sqlite_pool import SQLiteQueue


class ProgressReaders:
    def __init__(self, readers):
        self.slots = SQLiteQueue(readers)
        self.lock = Lock()
        self.waiting = None

    def read(self, app, session_id, after):
        from .core.execution_control import attach_control, attach_controls
        from .views import progress, progress_pages

        with self.lock:
            if self.waiting is None:
                self.waiting = ([], Future())
            requests, result = self.waiting
            index = len(requests)
            requests.append((session_id, after))
            if len(requests) == 16:
                self.waiting = None

        if index == 0:
            try:
                with self.slots.turn():
                    # Seal before opening the snapshot. A later caller might
                    # already have observed a commit that this read cannot see.
                    self._seal(requests)
                    with app.service(sql_only=True) as service:
                        pages = progress_pages(service, requests)
                if len(pages) > 1:
                    unique = {page["id"]: page for page in pages}
                    attach_controls(app.gateway, unique.values())
                    for page in pages:
                        page["execution_control"] = unique[page["id"]].get("execution_control")
                result.set_result(pages)
            except BaseException as exc:
                self._seal(requests)
                result.set_exception(exc)

        try:
            session = result.result()[index]
        except (KeyError, ValueError, OverflowError):
            if len(requests) == 1:
                raise
            # Resolve invalid IDs or cursors independently of unrelated polls.
            with self.slots.turn(), app.service(sql_only=True) as service:
                session = progress(service, session_id, events_after=after)
        if session.get("execution_control") is None:
            attach_control(app.gateway, session)
        return session

    def _seal(self, requests):
        with self.lock:
            if self.waiting is not None and self.waiting[0] is requests:
                self.waiting = None
