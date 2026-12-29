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
