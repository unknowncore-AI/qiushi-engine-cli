from contextlib import closing
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase

import sqlalchemy as sa

from aros_research.database import connect, migrate


class ResearchHistoryTests(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))

    def test_merge_preserves_pending_runs_and_recognizes_both_import_histories(self):
        for head in ("research_0042_poll", "research_0043", "research_0044", "research_0045"):
            path = self.root / (head + ".sqlite")
            with self.subTest(head=head), closing(connect(path)) as db, db.session():
                migrate(db, head)
                self.assertEqual(db.execute("SELECT version_num FROM alembic_version").fetchone()[0], head)
                db.execute("""INSERT INTO research_sessions
                    (id,original_goal,goal_revision,scope,workspace_root,model,tools,mode,instructions,paused,created_at)
                    VALUES('s','Measure drift',1,'{}',:root,'{}','[]','discovery','',1,'then')""",
                    {"root": str(self.root)})
                db.execute("""INSERT INTO research_runs
                    (id,session_id,actor,kind,spec,status,consumed,usage,created_at)
                    VALUES('r','s','SessionSpirit','spirit','{}','completed',0,:usage,'then')""",
                    {"usage": '{"total_tokens":17}'})
                run = dict(db.execute("SELECT * FROM research_runs").fetchone())
                migrate(db, "research_0046")
                # A retry of a frozen transfer still asks for its original revision.
                migrate(db, head)
                self.assertEqual([row[0] for row in db.execute("SELECT version_num FROM alembic_version")],
                                 ["research_0046"])
                self.assertEqual(db.execute("SELECT paused FROM research_sessions").fetchone()[0], 1)
                self.assertEqual([dict(row) for row in db.execute("SELECT * FROM research_runs")], [run])
                inspector = sa.inspect(db.connection)
                indexes = {i["name"]: i["column_names"] for i in inspector.get_indexes("research_runs")}
                expected = ["step_id", "parent_run_id"]
                if db.dialect == "sqlite":
                    expected.append("created_at")
                self.assertEqual(indexes["research_step_reviews"], expected)
                self.assertEqual(indexes["research_runs_session_consumed"], ["session_id", "consumed"])
                context = inspector.get_indexes("research_context_requests")
                self.assertIn(["run_id", "seq"], [i["column_names"] for i in context])

    def test_unrelated_index_is_not_replaced_on_a_failed_merge(self):
        with closing(connect(self.root / "research.sqlite")) as db, db.session():
            migrate(db, "research_0042_poll")
            db.execute("DROP INDEX research_step_reviews")
            db.execute("""CREATE INDEX research_step_reviews ON research_runs
                (step_id, parent_run_id, created_at, id) WHERE kind='other' AND step_id IS NOT NULL""")
            with self.assertRaisesRegex(RuntimeError, "research_step_reviews"):
                migrate(db, "research_0046")
            self.assertEqual([row[0] for row in db.execute("SELECT version_num FROM alembic_version")],
                             ["research_0042_poll"])
            inspector = sa.inspect(db.connection)
            context = inspector.get_indexes("research_context_requests")
            self.assertNotIn("research_context_run_seq", [i["name"] for i in context])
            review = next(i for i in inspector.get_indexes("research_runs") if i["name"] == "research_step_reviews")
            self.assertIn("'other'", str(review["dialect_options"][f"{db.dialect}_where"]))
            db.execute("DROP INDEX research_step_reviews")
            db.execute("""CREATE INDEX research_step_reviews ON research_runs
                (step_id, parent_run_id, created_at, id) WHERE kind='spirit' AND step_id IS NOT NULL""")
            migrate(db, "research_0046")


class SessionRunPageTests(TestCase):
    def setUp(self):
        from aros_research.api import ResearchApplication
        from aros_research.core.dispatch import admit_step

        root = Path(self.enterContext(TemporaryDirectory()))
        self.service = self.enterContext(ResearchApplication(root, None).service())
        self.sid = self.service.create_session("Measure drift", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=str(root), model={"model": "fixture"}, tools=[], sync_instruction_files=False)["id"]
        self.service.start_loop(self.sid, include_snapshot=False)
        self.main = admit_step(self.service, self.sid, execution_allowed=True)
        self.step = self.service.store.require("research_runs", self.main)["step_id"]

    def test_page_and_activity_read_only_visible_legacy_titles(self):
        from unittest.mock import patch
        from aros_research import trace_history, trace_views, views
        from aros_research.core.store import encode

        service, sid = self.service, self.sid
        with service.store.transaction(sid):
            # Same timestamp on both sides of a batch boundary. None of
            # these older Runs has a saved title or an explicit Step.
            for index in reversed(range(270)):
                task = f"scan-{index:03d}"
                domain = {"kind": "research_task", "id": task, "session_id": sid}
                content = [{"type": "text", "text": encode({"question": task + ' 测量'})}]
                service.db.execute("""INSERT INTO research_runs
                    (id,session_id,actor,kind,parent_run_id,spec,control_data,status,consumed,usage,created_at)
                    VALUES(:id,:sid,'Knowledge','auxiliary',:parent,:spec,:control,'completed',1,:usage,:created)""",
                    {"id": task, "sid": sid, "parent": self.main, "spec": encode({"domain": domain,
                     "messages": [{}, {"content": content}]}), "control": encode({"spec": {"domain": domain},
                     "snapshot": {}}), "usage": encode({"total_tokens": 7}), "created": "2026-01-01T00:00:00Z"})
        with patch.object(trace_views, "spec_projection", wraps=trace_views.spec_projection) as title:
            workspace = views.session_view(service, sid, view="workspace")
            self.assertEqual(workspace["run_history"]["sections"]["knowledge"]["total"], 270)
            self.assertEqual(workspace["usage"]["known_total_tokens"], 270 * 7)
            self.assertEqual([row["id"] for row in workspace["runs"]], [self.main])
            title.assert_not_called()
            page = trace_history.page(service, sid, section="knowledge", around="scan-257", limit=4)
            self.assertEqual(title.call_count, 4)
        self.assertEqual([row["title"] for row in page["items"]], [f"scan-{i} 测量" for i in range(254, 258)])
        self.assertEqual(page["start"], 254)
        self.assertEqual(page["statistics"], {"total": 270, "statuses": {"completed": 270}})
        parent, = page["ancestors"]
        self.assertEqual((parent["id"], parent["location"]), (self.main, {"step": self.step}))
        self.assertNotIn("usage", parent)
        self.assertNotIn("delegations", parent)
        self.assertTrue(all(row["location"] == parent["location"] for row in page["items"]))
        next_page = trace_history.page(service, sid, section="knowledge", after=page["last_id"], limit=4)
        self.assertEqual(next_page["first_id"], "scan-258")
        self.assertEqual(page, trace_history.page(service, sid, section="knowledge",
                                                  before=next_page["first_id"], limit=4))

    def test_review_and_nested_task_keep_the_parent_step_and_core_totals(self):
        from aros_research import trace_history, views
        from aros_research.core.store import encode

        service, sid = self.service, self.sid
        with service.store.transaction(sid):
            for run, actor, kind, parent in [("review", "SessionSpirit", "spirit", None),
                    ("memory", "Memory/Navigator", "auxiliary", "review"),
                    ("reader", "TTCS/Reader", "auxiliary", "memory")]:
                spec = {"domain": {"kind": "research_task", "id": "long-memory:" + run, "session_id": sid}}
                service.db.execute("""INSERT INTO research_runs
                    (id,session_id,actor,kind,parent_run_id,spec,control_data,status,created_at)
                    VALUES(:id,:sid,:actor,:kind,:parent,:spec,:control,'running',:created)""",
                    {"id": run, "sid": sid, "actor": actor, "kind": kind, "parent": parent, "spec": encode(spec),
                     "control": encode({"spec": spec, "snapshot": {"turn_count": 70}}), "created": "2026-01-01T00:00:00Z"})
            service.store.save_run_context("review", {"after_step_id": self.step, "purpose": "review"})
            service.db.execute("UPDATE research_runs SET trace_snapshot=:snapshot,control_data=:control WHERE id=:id",
                {"id": self.main, "snapshot": encode({"turn_count": 5}),
                 "control": encode({"model_queue": {"completed_ms": 83}})})
        workspace = views.session_view(service, sid, view="workspace")
        step, = workspace["steps"]
        self.assertEqual((step["turn_count"], step["model_queue_ms"]), (5, 83))
        self.assertEqual(workspace["run_history"]["sections"]["memory"]["total"], 1)
        related = trace_history.step_runs(service, sid, self.step)
        self.assertEqual({row["id"] for row in related}, {self.main, "review", "memory", "reader"})
        reader = trace_history.page(service, sid, section="scaling", step_id=self.step)
        self.assertEqual(reader["items"][0]["id"], "reader")
        self.assertEqual(reader["ancestors"][0]["owner_ref"]["job_id"], "memory")
