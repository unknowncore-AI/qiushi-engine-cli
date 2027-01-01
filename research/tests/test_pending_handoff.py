from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase

from aros_research.core.service import ResearchService
from aros_research.database import connect, migrate


class PendingHandoffTests(TestCase):
    def test_memory_readers_resume_independently_across_unfinished_steps(self):
        from aros_research import capture, long_memory_access
        from aros_research.long_memory.human_inputs import upgrade_capture

        root = Path(self.enterContext(TemporaryDirectory()))
        db = connect(root / "research.sqlite")
        self.addCleanup(db.close)
        migrate(db, "research_token_totals")
        db.execute("""INSERT INTO research_sessions
            (id,original_goal,goal_revision,scope,workspace_root,model,tools,mode,instructions,created_at)
            VALUES('s','Measure drift',1,'{}',:root,'{}','[]','discovery','','now')""", {"root": str(root)})
        db.execute("""INSERT INTO research_loops
            (id,session_id,ordinal,goal_revision,mode,status,next_role,next_phase,created_at)
            VALUES('l','s',1,1,'discovery','active','Agent3','Execute','now')""")
        db.execute("""INSERT INTO research_steps
            (id,session_id,loop_id,ordinal,role,phase,status,checkpoint,created_at)
            VALUES('a','s','l',1,'Agent3','Execute','committed','{}','now'),
                  ('b','s','l',2,'Agent3','Execute','cancelled','{}','now'),
                  ('c','s','l',3,'Agent3','Execute','prepared','{}','now')""")
        service = ResearchService(db, None)
        upgrade_capture(service, "s")
        self.assertEqual(long_memory_access.pending_capture(service), ["s"])
        db.execute("INSERT INTO research_history_cursors(session_id,ordinal) VALUES('s',1)")
        self.assertEqual(long_memory_access.pending_capture(service), [])
        self.assertEqual(capture.pending_sessions(service), ["s"])
        db.execute("UPDATE research_steps SET status='committed' WHERE id='c'")
        db.execute("""INSERT INTO research_memory_publications (step_id,session_id,source_cut)
                      VALUES('c','s','{}')""")
        self.assertEqual(long_memory_access.pending_capture(service), ["s"])
        # The earlier hole in publications is independent of the Navigator cursor.
        self.assertEqual(capture.pending_sessions(service), ["s"])

    def test_upgrade_resumes_only_the_latest_step_of_the_current_loop(self):
        root = Path(self.enterContext(TemporaryDirectory()))
        db = connect(root / "research.sqlite")
        self.addCleanup(db.close)
        migrate(db, "research_0041")
        db.execute("""INSERT INTO research_sessions
            (id,original_goal,goal_revision,scope,workspace_root,model,tools,mode,instructions,
             current_loop,created_at)
            VALUES('s','Compare predictions',1,'{}',:root,'{}','[]','discovery','','l','now')""",
            {"root": str(root)})
        db.execute("""INSERT INTO research_loops
            (id,session_id,ordinal,goal_revision,mode,status,next_role,next_phase,stage,created_at)
            VALUES('l','s',1,1,'discovery','completed','Agent1','Explore','research','now')""")
        db.execute("""INSERT INTO research_steps
            (id,session_id,loop_id,ordinal,role,phase,status,meta_trace,checkpoint,created_at)
            VALUES('prior','s','l',1,'Agent3','Execute','committed','{}','{}','now'),
                  ('latest','s','l',2,'Agent3','Execute','prepared','{}','{}','now')""")
        service = ResearchService(db, None)
        self.assertEqual(service.pending_sessions(), [])
        db.execute("UPDATE research_steps SET status='committed' WHERE id='latest'")
        self.assertEqual(service.pending_sessions(), ["s"])
        db.execute("""INSERT INTO research_runs
            (id,session_id,step_id,actor,kind,spec,snapshot,revision,status,consumed,created_at)
            VALUES('review','s','latest','SessionSpirit','spirit','{}','{}',1,'completed',1,'now')""")
        db.execute("""INSERT INTO research_commands(id,operation,request,result)
            VALUES('spirit-completion:review','spirit_completion','{}',:result)""",
            {"result": '{"status":"complete","goal_revision":1,"next_loop":{"stage":"research"}}'})
        self.assertEqual(service.pending_sessions(), ["s"])
        db.execute("UPDATE research_sessions SET max_steps=2 WHERE id='s'")
        self.assertEqual(service.pending_sessions(), [])
