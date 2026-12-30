"""Compare each runnable scope once, instead of every task at every admission."""
from collections import defaultdict
from heapq import heapify, heappop


class WorkQueue:
    def __init__(self, ready, scopes, *, lane, demanded, requested, work_at, active, owners):
        self.scopes, self.lane, self.demanded = scopes, lane, demanded
        self.queues = defaultdict(list)
        # Trace writers take one file lock per target session. Leave siblings ready
        # for the next scheduling pass instead of sending them to a busy lock.
        writing = {(owners.get(key) or {}).get("trace_session_id")
                   for key in active if key[0] == "trace_export"}
        exports = {}
        for key in ready:
            entry = (work_at[key], key not in requested, key)
            if key[0] == "trace_export":
                session = (owners.get(key) or {}).get("trace_session_id")
                if session is not None:
                    if session not in writing and (session not in exports or entry < exports[session]):
                        exports[session] = entry
                    continue
            self.queues[self._group(key)].append(entry)
        for entry in exports.values():
            self.queues[self._group(entry[2])].append(entry)
        for queue in self.queues.values():
            heapify(queue)

    def _group(self, key):
        return self.lane(key), self.scopes[key], key in self.demanded

    def heads(self, available):
        return [queue[0][2] for (lane, _, _), queue in self.queues.items()
                if available[lane] > 0]

    def remove(self, key):
        group = self._group(key)
        queue = self.queues[group]
        selected = heappop(queue)[2]
        assert selected == key
        if not queue:
            del self.queues[group]
        return not queue
