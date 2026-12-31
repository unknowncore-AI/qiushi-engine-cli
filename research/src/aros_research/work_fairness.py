"""Share admission between users, then their workspaces and projects."""
from collections import Counter, defaultdict


def groups(scope):
    if scope[0] == "material":
        return scope[:2], scope[:3], scope
    return (scope,)


class WorkFairness:
    def __init__(self):
        self.sequence = 0
        self.served = {}
        self.rounds = {}
        self.last_demanded = set()

    def retain(self, scopes):
        retained = {group for scope in set(scopes) for group in groups(scope)}
        self.last_demanded.intersection_update(retained)
        self.served = {group: self.served.get(group, self.sequence) for group in retained}
        parents = {group[:-1] for group in retained}
        self.rounds = {parent: self.rounds.get(parent, 0) for parent in parents}

    def prepare(self, scopes, occupied):
        return AdmissionOrder(self, scopes, occupied)


class AdmissionOrder:
    """Ranks valid for one pool while its available slots are being filled."""
    def __init__(self, fairness, scopes, occupied):
        self.fairness = fairness
        self.children = defaultdict(set)
        self.waiting = Counter()
        self.rank = {}
        counts = Counter()
        for scope, count in occupied.items():
            for group in groups(scope):
                counts[group] += count
        # Heads in the same user or workspace reference the same rank. Each
        # admission updates that path, without rebuilding every sibling's rank.
        self.order = {}
        for scope in scopes:
            path = groups(scope)
            self.waiting.update(path)
            if scope in self.order:
                continue
            for group in path:
                parent = group[:-1]
                self.children[parent].add(group)
                if group not in self.rank:
                    served = fairness.served[group]
                    self.rank[group] = [served > fairness.rounds[parent], counts[group], served]
            ranks = tuple(self.rank[group] for group in path)
            self.order[scope] = ranks + (ranks[-1],) * (3 - len(ranks))
        for parent in self.children:
            self._next_round(parent)

    def _next_round(self, parent):
        waiting = self.children[parent]
        if waiting and all(self.rank[group][0] for group in waiting):
            self.fairness.rounds[parent] = self.fairness.sequence
            for group in waiting:
                self.rank[group][0] = False

    def admitted(self, scope, *, drained, more, demanded):
        state = self.fairness
        # A global alternation can coincide with project rotation and leave
        # one class of work in a busy project permanently unserved.
        if demanded:
            state.last_demanded.add(scope)
        else:
            state.last_demanded.discard(scope)
        state.sequence += 1
        for group in groups(scope):
            state.served[group] = state.sequence
            if not more:
                continue
            parent = group[:-1]
            rank = self.rank[group]
            rank[:] = [True, rank[1] + 1, state.sequence]
            if drained:
                self.waiting[group] -= 1
                if not self.waiting[group]:
                    self.children[parent].remove(group)
            self._next_round(parent)
