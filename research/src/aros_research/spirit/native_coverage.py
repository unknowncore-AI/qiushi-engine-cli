"""Exact observations supplied to a published Spirit memory and its lineage."""
from collections import defaultdict, deque
from hashlib import sha256
import json

from aros_research.core.store import encode
from aros_research.storage.sql import json_int


def message_digest(message):
    # Snapshot revisions and capture locations can differ for the same message.
    # Text, error state, tool identity/arguments and media references must not.
    value = {"role": message["role"], "content": message.get("content", []),
             "tool_calls": message.get("tool_calls", []), "tool_call_id": message.get("tool_call_id"),
             "is_error": message.get("is_error")}
    return sha256(encode(value).encode("utf-8")).hexdigest()


class NativeCoverage:
    def __init__(self, service, session_id, memory):
        self.service, self.session_id = service, session_id
        self._refs, self.loaded = defaultdict(list), {}
        self._lineage, self._through = deque(), {}
        self._position = 0
        from .memory import published_context
        published = published_context(memory)
        if not published or published["session_id"] != session_id:
            return
        db = service.db
        previous = json_int(db.dialect, "c.source_cut", "previous_revision")
        rows = service.store.all(f"""WITH RECURSIVE chain AS (
            SELECT session_id,revision,job_id,source_cut FROM research_spirit_memory
                WHERE session_id=:session AND revision=:revision AND through_event IS NOT NULL
            UNION ALL
            SELECT p.session_id,p.revision,p.job_id,p.source_cut FROM research_spirit_memory p
                JOIN chain c ON p.session_id=c.session_id AND p.revision={previous}
                WHERE p.revision<c.revision AND p.through_event IS NOT NULL)
            SELECT c.revision,c.job_id,c.source_cut,j.base_revision
            FROM chain c JOIN research_spirit_memory_jobs j
                ON j.id=c.job_id AND j.session_id=c.session_id AND j.published_revision=c.revision
            WHERE j.state='published' ORDER BY c.revision DESC""",
            {"session": session_id, "revision": published["revision"]})
        expected = published["revision"]
        for row in rows:
            cut = json.loads(row["source_cut"])
            if (row["revision"] != expected or cut.get("previous_revision") != row["base_revision"]
                    or (expected == published["revision"] and cut != published["source_cut"])):
                break
            self._lineage.append((row["job_id"], row["revision"], cut))
            for ref in cut.get("native_refs", []):
                if ref.get("run_id"):
                    self._through[ref["run_id"]] = len(self._lineage)
            expected = row["base_revision"]

    @property
    def refs(self):
        self._load_through(self._position + len(self._lineage))
        return self._refs

    def _load_through(self, stop):
        # Cuts index possible matches. Only open large memory jobs down to
        # the oldest relevant cut, checking every intervening link in order.
        while self._position < stop and self._lineage:
            job, revision, cut = self._lineage[0]
            row = self.service.store.one("""SELECT request FROM research_spirit_memory_jobs
                WHERE id=:job AND session_id=:session AND state='published' AND published_revision=:revision""",
                {"job": job, "session": self.session_id, "revision": revision})
            request = json.loads(row["request"]) if row else None
            if not request or cut != request.get("source_cut"):
                # Earlier publications beyond the break cannot cover observations.
                self._lineage.clear()
                break
            supplied = defaultdict(dict)
            for record in request["records"]:
                if record["kind"] != "run_consumed":
                    continue
                native = record["record"]["native_source"]
                key = (native["run_id"], native.get("snapshot_id"), native["revision"])
                for message in record["record"]["new_native_messages"]:
                    supplied[key][(message["message_id"], message_digest(message))] = {
                        "kind": "session_spirit_memory", "session_id": self.session_id,
                        "job_id": job, "revision": revision, "view": "memory"}
            for ref in cut.get("native_refs", []):
                if (ref.get("session_id") == self.session_id and ref.get("job_id") == job
                        and ref.get("snapshot_id") and ref.get("run_id")):
                    self._refs[ref["run_id"]].append((ref, supplied[(ref["run_id"], ref["snapshot_id"], ref["revision"])]))
            self._lineage.popleft()
            self._position += 1

    def _messages(self, run, snapshots):
        self._load_through(self._through[run["id"]])
        result = {}
        # read_steps already loaded these captures from this Session and Run.
        # A continuation can hide a capture of the same revision; in that
        # case consult the exact saved source, never the continuation's spec.
        captures = {(origin["snapshot_id"], snap["revision"]): snap["spec"]
                    for origin, snap in snapshots if "snapshot_id" in origin and "spec" in snap}
        for ref, supplied in self._refs.get(run["id"], []):
            if not supplied:
                continue
            spec = captures.get((ref["snapshot_id"], ref["revision"]))
            if spec is None:
                saved = self.service.store.one("""SELECT snapshot
                    FROM research_native_snapshots WHERE id=:snapshot AND run_id=:run
                        AND session_id=:session AND revision=:revision""",
                    {"snapshot": ref["snapshot_id"], "run": run["id"], "session": self.session_id,
                     "revision": ref["revision"]})
                if not saved:
                    continue
                spec = json.loads(saved["snapshot"])["spec"]
            if spec["domain"].get("session_id") != self.session_id or spec["scope"] != run["spec"]["scope"]:
                continue
            for key, view in supplied.items():
                result.setdefault(key, view)
        return result

    def match(self, run, message, *, snapshots=()):
        if run["id"] not in self._through or run["spec"].get("domain", {}).get("session_id") != self.session_id:
            return None
        key = (run["id"], encode(run["spec"]["scope"]))
        if key not in self.loaded:
            self.loaded[key] = self._messages(run, snapshots)
        if self.loaded[key]:
            return self.loaded[key].get((message["message_id"], message_digest(message)))
