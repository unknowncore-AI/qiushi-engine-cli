"""Select pending receipts for the existing shared RunBindings observer."""
from aros_research.ttcs._runs import RunBindings, encode, transaction
from aros_research.ttcs.run_projection import pending_projection as pending_run


class PendingRuns(RunBindings):
    """Reuse shared event/usage delivery; only change its indexed row selection."""

    def __init__(self, bindings):
        self.path, self.gateway = bindings.path, bindings.gateway

    def rows(self, owner, *, branches_only=False, observed=()):
        fields = "r.branch_id" if branches_only else "r.run_id,r.branch_id,r.cursor,r.snapshot,r.observations"
        with transaction(self.path) as db:
            # Include branches that settled during refresh in the same ordered
            # read. A branch label is only unique within its owner.
            params, include = {"owner": owner}, ""
            if observed:
                ids = ("SELECT jsonb_array_elements_text(CAST(:ids AS jsonb))" if db.dialect == "postgresql"
                       else "SELECT value FROM json_each(:ids)")
                params["ids"] = encode(list(observed))
                include = f" OR r.branch_id IN ({ids})"
            rows = db.execute(f"""SELECT {fields}
                FROM auxiliary_runs r WHERE r.owner=:owner AND (
                {pending_run(db.dialect, control='r.control_data', cursor='r.cursor')} OR EXISTS(
                    SELECT 1 FROM long_memory_batches b WHERE 'long-memory:'||b.job_id=r.owner
                    AND b.branch_id=r.branch_id AND b.split=0 AND b.output IS NULL AND b.error IS NULL){include})
                ORDER BY r.rowid""", params).fetchall()
        return [dict(row) for row in rows]
