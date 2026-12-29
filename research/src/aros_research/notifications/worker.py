"""Attach to the existing ResearchWorker; delivery does not use a model Run."""
from .service import for_application


def pending(app):
    if not (app.user_id or getattr(app, "personal_user_id", None)):
        return
    with app.service(sql_only=True) as service:
        owner = for_application(app, service)
        projection = owner.pending_sessions(limit=1)
        deliveries = owner.pending_ids()
    if projection:
        yield ("notification_projection", owner.user_id)
    yield from (("notification_delivery", ident) for ident in deliveries)


def advance(app, kind, ident):
    if not (app.user_id or getattr(app, "personal_user_id", None)):
        return
    with app.service() as service:
        owner = for_application(app, service)
        if kind == "notification_projection":
            if ident != owner.user_id:
                raise ValueError("Notification projection account does not match the worker")
            owner.project()
        elif kind == "notification_delivery":
            owner.deliver_one(ident)
        else:
            raise ValueError("Unknown notification work kind")
