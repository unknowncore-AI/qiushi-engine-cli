"""Pin selected native observations in the existing archive before they move."""


def preserve(service, session_id, items):
    """Called in the Session transaction; no polling or alternate source store.

    A growing Run replaces its latest snapshot. All selected references from
    one native cut share the existing (run_id, revision) archive, including a
    request and its result. Already archived/organized sources keep their owner.
    """
    saved = {}

    def visit(value):
        if isinstance(value, list):
            for item in value:
                visit(item)
        elif isinstance(value, dict):
            run_id, revision = value.get("run_id"), value.get("revision")
            if (isinstance(run_id, str) and type(revision) is int and
                    not value.get("snapshot_id") and not value.get("continuation_job_id")):
                key = run_id, revision
                if key not in saved:
                    saved[key] = service.store.preserve_native_snapshot(session_id, run_id, revision)
                value["snapshot_id"] = saved[key]
            for item in value.values():
                visit(item)

    for item in items:
        visit(item["ref"])
        visit(item.get("parts", []))
