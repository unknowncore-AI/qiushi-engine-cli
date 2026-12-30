"""Readable user-level Knowledge Runs, projected from the existing native ledger."""
from __future__ import annotations

import json

from ..database import local_path
from ..storage.locks import operation_lock
from ..storage.sql import json_text
from ..trace_native import project
from ._storage import encoded


def payload(row, *, through_event=None, compact=False):
    # The historical backfill imports this function and keeps its original paths.
    return {"knowledge_task_id": row["task_id"], "native_run_id": row["run_id"],
            **({"directory": f"Knowledge/trace/Run_{row['position']}", "layout": "compact"}
               if compact else {"directory": f"Knowledge/trace/Run-{row['position']:06d}"}),
            "actor": row["actor"], "through_event": through_event}


class KnowledgeTrace:
    """File delivery shares Knowledge's outbox; it never starts or repeats research."""

    def __init__(self, knowledge):
        self.knowledge, self.db = knowledge, knowledge.db

    def observe(self, task_id, snapshot):
        spec = snapshot["spec"]
        if spec["domain"].get("session_id"):
            return  # The Session's Research owner already exports this Run.
        with self.db.transaction(write=True, owner=("knowledge-trace", task_id)):
            scope = json_text(self.db.dialect, "spec_json", "scope")
            domain = json_text(self.db.dialect, "spec_json", "domain")
            row = self.db.execute(f"""SELECT rowid AS position,task_id,run_id,actor,
                {scope} AS saved_scope,{domain} AS saved_domain
                FROM knowledge_tasks WHERE task_id=:task""", {"task": task_id}).fetchone()
            if row is None or row["run_id"] != spec["run_id"]:
                raise ValueError("Knowledge trace must belong to its saved task")
            if any(json.loads(row["saved_" + key]) != spec[key] for key in ("scope", "domain")):
                raise ValueError("Knowledge trace must retain its task scope")
            value = payload(row, through_event=snapshot.get("last_event_seq"), compact=True)
            command_id = f"knowledge-trace:{row['position']}"
            self._queue(command_id, value)

    def observe_cursor(self, task_id, run_id, through_event):
        with self.db.transaction(write=True, owner=("knowledge-trace", task_id)):
            row = self.db.execute("""SELECT rowid AS position,task_id,run_id,actor
                FROM knowledge_tasks WHERE task_id=:task""", {"task": task_id}).fetchone()
            if row is None or row["run_id"] != run_id:
                raise ValueError("Knowledge trace must belong to its saved task")
            self._queue(f"knowledge-trace:{row['position']}", payload(row, through_event=through_event, compact=True))

    def observe_recovery(self, task_id, snapshot, recovery):
        if snapshot["spec"]["domain"].get("session_id"):
            return
        organizer = (recovery or {}).get("organizer") or {}
        if not organizer.get("run_id"):
            return
        if organizer.get("status") == "pending" and not self._admitted(organizer["run_id"]):
            return
        with self.db.transaction(write=True, owner=("knowledge-trace", task_id)):
            row = self.db.execute("""SELECT rowid AS position,task_id,run_id,actor
                FROM knowledge_tasks WHERE task_id=:task""", {"task": task_id}).fetchone()
            if row is None or row["run_id"] != recovery["run_id"]:
                raise ValueError("Context Organizer must belong to its saved Knowledge task")
            main = f"knowledge-trace:{row['position']}"
            command_id = f"{main}:context:{organizer['run_id']}"
            path = json_text(self.db.dialect, "payload", "directory")
            layout = json_text(self.db.dialect, "payload", "layout")
            saved = {entry[0]: dict(entry) for entry in self.db.execute(
                f"""SELECT command_id,{path} AS directory,{layout} AS layout
                    FROM auxiliary_commands WHERE command_id IN (:main,:id)""",
                {"main": main, "id": command_id})}
            parent = saved.get(main) or payload(row, compact=True)
            compact = parent.get("layout") == "compact"
            if command_id in saved:
                directory = saved[command_id]["directory"]
            else:
                number = self.db.execute("""SELECT COUNT(*) FROM auxiliary_commands
                    WHERE branch_id=:task AND operation='trace_export' AND command_id!=:main""",
                    {"task": task_id, "main": main}).fetchone()[0] + 1
                directory = parent["directory"] + (f"/Context_{number}" if compact else f"/Context-{number:03d}")
            value = {**payload(row, compact=compact), "native_run_id": organizer["run_id"], "directory": directory,
                     "actor": "ContextOrganizer", "parent_event": snapshot.get("last_event_seq"),
                     "organizer_event": organizer.get("event_cursor"),
                     "recovery_status": recovery.get("recovery_status", recovery["status"])}
            # Parent stop controls can advance the Organizer after the saved
            # recovery observation. Project its current finite tail as well.
            self._queue(command_id, value)

    def _queue(self, command_id, value):
        saved = self.db.execute("SELECT payload FROM auxiliary_commands WHERE command_id=:id",
                                {"id": command_id}).fetchone()
        if saved:
            previous = json.loads(saved["payload"])
            # A PUT may already have succeeded before its acknowledgement was lost.
            # Reuse the first admission even when no projection has been saved yet.
            value.pop("layout", None)
            value.update({key: previous[key] for key in ("directory", "layout", "projection", "contexts_pending")
                          if key in previous})
            if previous.get("through_event") is not None and value["through_event"] is not None:
                value["through_event"] = max(previous["through_event"], value["through_event"])
            if value != previous:
                self.db.execute("""UPDATE auxiliary_commands SET payload=:payload,delivered=0
                    WHERE command_id=:id""", {"id": command_id, "payload": encoded(value)})
        else:
            from .tasks import KnowledgeTasks
            task_id = value["knowledge_task_id"]
            self.db.execute("""INSERT INTO auxiliary_commands(command_id,owner,branch_id,operation,payload)
                VALUES(:id,:owner,:branch,'trace_export',:payload)""",
                {"id": command_id, "owner": KnowledgeTasks._owner(task_id),
                 "branch": task_id, "payload": encoded(value)})

    def pending(self):
        return [row[0] for row in self.db.execute("""SELECT command_id FROM auxiliary_commands
            WHERE operation='trace_export' AND delivered=0 ORDER BY ordinal""")]

    def _admitted(self, run_id):
        try:
            self.knowledge.gateway.state(run_id)
        except Exception as error:
            if isinstance(error, KeyError) or getattr(error, "status", None) == 404:
                return False
            raise
        return True

    def _restore_contexts(self, admitted, continuation):
        task_id = admitted["knowledge_task_id"]
        row = self.db.execute("SELECT spec_json FROM knowledge_tasks WHERE task_id=:task",
                              {"task": task_id}).fetchone()
        spec = json.loads(row[0])
        for organizer in continuation.organizer_runs(admitted["native_run_id"]):
            if organizer["session_id"] or organizer["scope"] != spec["scope"]:
                raise ValueError("Historical Organizer must retain its Knowledge task scope")
            if not organizer["observed"]:
                # A lost create reply may leave a real Run without a saved
                # observation. Reading it does not replay an admission.
                if not self._admitted(organizer["run_id"]):
                    continue
            self.observe_recovery(task_id, {"spec": spec, "last_event_seq": admitted["through_event"]},
                {"run_id": admitted["native_run_id"], "status": "retained",
                 "organizer": {"run_id": organizer["run_id"], "event_cursor": organizer["cursor"]}})

    def advance(self, command_id, *, continuation=None):
        path = local_path(self.knowledge.state_path)
        with operation_lock(self.knowledge.state_path,
                path.with_name(path.name + ".files") / (command_id.replace(":", "-") + ".lock"),
                "knowledge-trace", command_id) as check:
            command = self.db.execute("""SELECT payload FROM auxiliary_commands
                WHERE command_id=:id AND operation='trace_export' AND delivered=0""",
                {"id": command_id}).fetchone()
            if command is None:
                return
            admitted = json.loads(command["payload"])
            if admitted.get("contexts_pending"):
                if continuation is None:
                    raise ValueError("Knowledge history export requires its continuation owner lookup")
                history = continuation()
                if history is not None:
                    self._restore_contexts(admitted, history)
                with self.db.transaction(write=True, owner=("knowledge-trace", admitted["knowledge_task_id"])):
                    check()
                    current = self.db.execute("SELECT payload FROM auxiliary_commands WHERE command_id=:id",
                                              {"id": command_id}).fetchone()
                    admitted = json.loads(current[0])
                    admitted["contexts_pending"] = False
                    self.db.execute("UPDATE auxiliary_commands SET payload=:payload WHERE command_id=:id",
                                    {"id": command_id, "payload": encoded(admitted)})
            result = project(self.knowledge.gateway, admitted["directory"], admitted["native_run_id"],
                admitted["through_event"], actor=admitted["actor"], check=check,
                previous=admitted.get("projection"), layout=admitted.get("layout", "turns"))
            with self.db.transaction(write=True, owner=("knowledge-trace", admitted["knowledge_task_id"])):
                check()
                current = self.db.execute("SELECT payload FROM auxiliary_commands WHERE command_id=:id",
                                          {"id": command_id}).fetchone()
                value = json.loads(current["payload"])
                value["projection"] = result["index"]
                through = value.get("through_event")
                done = ((through is None and {k: v for k, v in value.items() if k != "projection"}
                         == {k: v for k, v in admitted.items() if k != "projection"})
                        or through is not None and result["through_event"] >= through)
                self.db.execute("""UPDATE auxiliary_commands SET payload=:payload,delivered=:done
                    WHERE command_id=:id""", {"id": command_id, "payload": encoded(value), "done": int(done)})
