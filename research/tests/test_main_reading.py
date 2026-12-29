import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import Mock

from aros_research.context.history_selection import history_step_digest, select_history
from aros_research.core.service import ResearchService
from aros_research.database import connect, transaction
from aros_research.long_memory import LongMemoryService
from aros_research.long_memory.sources import publication_scope
from aros_research.ttcs._runs import digest


class MainReading(TestCase):
    def setUp(self):
        root = self.enterContext(TemporaryDirectory())
        self.sid = "lab"
        scope = {"user_id": "u", "workspace_id": "lab"}
        gateway = Mock()
        gateway.budget_group.return_value = {"scope": scope}
        self.memory = LongMemoryService(Path(root) / "long_memory.sqlite", gateway, Mock())
        self.memory.configure("lab", scope=scope, goal="Calibrate", model={"model": "fixture"},
                              workspace_root=root, budget_group_id="lab")
        self.steps = [{"id": str(i), "ordinal": i, "role": "Agent2", "phase": "Explore", "artifacts": [],
                       "meta_trace": {"Deep-Reasoning": f"Trial {i} at 8 V",
                                      "Research-Relay": {"tx_task": "Measure", "rx_task": "Explain"}}}
                      for i in range(1, 8)]

    def save(self, layer, end, **extra):
        ident = f"{layer}-{end}"
        coverage = [{"step_id": s["id"], "ordinal": s["ordinal"], "sha256": history_step_digest(s)}
                    for s in self.steps[:end]]
        anchor = self.memory.configuration(self.sid)["dense_job"] if layer == "sparse" else None
        plan = {"coverage": coverage, "coverage_sha256": digest(coverage), "anchor_job": anchor, **extra}
        outputs = {"history": {"text": ident}, "evidence": {"text": "sensor A"},
                   "trajectory": {"text": "initial calibration"}}
        bundle = self.memory._bundle({"session_id": self.sid, "kind": layer,
                                      "request": {"plan": plan}, "outputs": outputs})
        with transaction(self.memory.path, write=True, owner=("long-memory-session", self.sid)) as db:
            db.execute("""INSERT INTO long_memory_jobs
                (job_id,session_id,kind,source_revision,request,status,outputs,publication_request,publication_ref)
                VALUES(:id,:session,:layer,:n,:request,'published',:outputs,:publication,:ref)""",
                {"id": ident, "session": self.sid, "layer": layer, "n": end, "request": json.dumps({"plan": plan}),
                 "outputs": json.dumps(outputs),
                 "publication": json.dumps({"text": json.dumps(bundle)}),
                 "ref": json.dumps({"object_id": layer, "version_id": ident})})
            db.execute(f"""UPDATE long_memory_sessions SET {layer}_job=:id,published_job=:id
                           WHERE session_id=:session""", {"id": ident, "session": self.sid})

    def read(self, inherited=None):
        session = {"id": self.sid, "steps": self.steps, "inherited_context": inherited}
        response = self.memory.select_memory(self.sid, task="Calibrate", history_state=session, max_tokens=1)
        return select_history({**session, "published_memory": response["published_memory"]}, actor="Agent2")

    def edit(self, number, *, source=None, **modules):
        self.memory.publisher.publish_text.side_effect = lambda **kw: {
            "object_id": kw["object_id"], "version_id": str(number)}
        self.memory.revise(self.sid, expected_ref=self.memory.context(self.sid)["ref"],
                           modules=modules, source=source or {"kind": "human"}, command_id=str(number))

    def test_feedback_recovers_an_interrupted_edit_before_a_later_file_edit(self):
        from aros_research.long_memory_access import _revision_feedback
        scope = self.memory.configuration(self.sid)["scope"]
        root = self.memory.path.parent
        db = connect(root / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        service.create_session("Revisit", session_id=self.sid, scope=scope, workspace_root=str(root),
                               model={"model": "fixture"}, sync_instruction_files=False)
        run = service.spirit(self.sid, "Compare readings")
        self.save("sparse", 3)
        self.edit(1, history="Reject sensor C.")
        self.edit(2, source={"kind": "file"}, evidence="Use sensor D.")
        for _ in range(2):
            _revision_feedback(service, self.memory, self.sid)
        rows = service.store.all("""SELECT payload FROM research_outbox WHERE run_id=:run
            AND operation='input' ORDER BY rowid""", {"run": run["id"]})
        changes = [json.loads(json.loads(r["payload"])["content"][0]["text"].split("\n", 1)[1]) for r in rows]
        self.assertEqual([(change["source"]["kind"], change["read"]["ref"]["version_id"])
                          for change in changes], [("human", "1"), ("file", "2")])

    def test_project_changes_keep_each_revision_chain_and_the_forks_selected_edits(self):
        self.save("sparse", 3)
        base = self.memory.configuration(self.sid)["scope"]
        project = {**base, "project_id": "bench"}
        root = self.memory.path.parent
        db = connect(root / "research.sqlite")
        self.addCleanup(db.close)
        research = ResearchService(db, None)
        research.create_session("Revisit", session_id="fork", scope=base, workspace_root=str(root),
                                model={"model": "fixture"}, sync_instruction_files=False)
        publish = self.memory.publisher.publish_text

        def edit(scope, name, module):
            publish.side_effect = lambda **kw: {"origin": "local", "object_id": kw["object_id"], "version_id": name}
            current = self.memory.context(self.sid)["ref"]
            return self.memory.revise(self.sid, scope=scope, modules={module: name}, command_id=name,
                source={"kind": "human"}, expected_ref={k: current[k] for k in ("object_id", "version_id")})["ref"]

        original = edit(base, "initial", "history")
        old = edit(project, "superseded", "evidence")
        choice = edit(project, "chosen", "evidence")
        other = edit(project, "conditions", "trajectory")
        checkpoint = self.read().checkpoint
        with research.store.transaction("fork"):
            db.execute("INSERT INTO research_inherited_context(session_id,payload,native) VALUES('fork',:saved,'{}')",
                       {"saved": json.dumps({"checkpoint": {"history_selection": checkpoint}})})
        later = edit(project, "later", "evidence")
        restored = edit(base, "returned", "history")
        self.assertEqual(restored["object_id"], original["object_id"])
        self.assertNotEqual(choice["object_id"], original["object_id"])
        self.assertEqual([call.kwargs["base_version"] for call in publish.call_args_list],
                         [None, None, "superseded", "chosen", "conditions", "initial"])
        for ref in (choice, other):
            self.assertEqual(publication_scope(research, ref, scope=base, session_id="fork"), project)
        for ref in (old, later, restored):
            self.assertIsNone(publication_scope(research, ref, scope=base, session_id="fork"))

    def test_sparse_keeps_anchor_reference_but_not_dense_body_in_main_checkpoint(self):
        self.save("dense", 4)
        self.save("sparse", 5)
        original = self.memory.context(self.sid)
        self.assertEqual(original["dense"]["history"], "dense-4")
        view = self.read()
        saved = view.checkpoint["published_memory"]
        self.assertNotIn("dense", saved)
        self.assertEqual(saved["dense_ref"], original["dense_ref"])
        self.assertEqual(saved["sparse"], original["sparse"])
        self.assertNotIn("dense", view.payload["published_memory"])
        external = self.memory.select_memory(self.sid, task="Calibrate", max_tokens=1)
        self.assertEqual(external["published_memory"], original)

    def test_navigator_uses_the_actual_author_of_each_module_across_forks(self):
        from aros_research.long_memory.sources import frozen_bundles
        self.save("dense", 3)
        self.edit(1, history="Indoor series", evidence="Limit 8")
        self.edit(2, source={"kind": "file"}, evidence="Limit 6")
        self.memory.record_steps(self.sid, self.steps)
        frozen = self.read().checkpoint
        self.assertEqual({k: v["ref"]["version_id"] for k, v in frozen["published_memory"]["corrections"].items()},
                         {"history": "1", "evidence": "2"})
        self.edit(3, evidence="Not part of this fork")
        root = self.memory.path.parent
        db = connect(root / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        scope = self.memory.configuration(self.sid)["scope"]
        self.memory.inherited_bundles = lambda sid: frozen_bundles(service, sid)
        for child in ("followup", "replication"):
            parent, self.sid = self.sid, child
            service.create_session("Revisit", session_id=child, scope=scope, workspace_root=str(root),
                                   model={"model": "fixture"}, sync_instruction_files=False)
            with service.store.transaction(child):
                db.execute("INSERT INTO research_inherited_context(session_id,payload,native) VALUES(:id,:saved,'{}')",
                           {"id": child, "saved": json.dumps({"checkpoint": {"history_selection": frozen}})})
            self.memory.configure(child, scope=scope, goal="Revisit", model={"model": "fixture"},
                                  workspace_root=str(root), budget_group_id="lab")
            self.memory.record_steps(child, [{**s, "source": {"session_id": parent, "step_id": s["id"]}}
                                             for s in self.steps])
            if child == "followup":
                self.save("dense", 4)
                self.edit(4, trajectory="Repeat at noon")
            plan = self.memory.plan(child, force=True)
            request = {"scope": scope, "plan": plan, "config": self.memory.configuration(child)["config"],
                       "goal": "Revisit"}
            selected = {}
            for row in self.memory._batch_layout(request, {}):
                body = self.memory._batch_body(request, row["module"], row["inputs"], {})
                edit, = body["authored_memory"]
                selected[row["module"]] = (edit["source"]["kind"], edit["ref"]["version_id"], edit["text"])
            self.assertEqual(selected, {"history": ("human", "1", "Indoor series"),
                                        "evidence": ("file", "2", "Limit 6"),
                                        "trajectory": ("human", "4", "Repeat at noon")})
            if child == "followup":
                # The older job format retained only the references, including the ancestor's.
                refs = {k: {"ref": v["ref"], "session_id": v["session_id"]}
                        for k, v in request["inherited_edits"].items()}
                self.save("sparse", 7, applied_edits=refs, authored_revision=1)
                frozen = self.read().checkpoint
                self.assertNotIn("applied_edits", self.read().render())

    def test_legacy_sparse_receipt_proves_only_the_named_amendment(self):
        from aros_research.long_memory.revisions import frozen_edits
        from aros_research.ttcs import NotReady
        self.save("dense", 2)
        self.edit(1, history="Initial protocol")
        self.edit(2, evidence="Reject the outlier")
        self.save("sparse", 5, authored_revision=2)
        saved = self.read().checkpoint["published_memory"]
        saved.pop("applied_edits")  # Recreate the pre-module checkpoint carrying only authored_ref.
        self.edit(3, evidence="Later correction")
        scope = self.memory.configuration(self.sid)["scope"]
        self.assertEqual(frozen_edits(self.memory, scope, [saved]),
                         {"evidence": {"session_id": self.sid, "ref": saved["authored_ref"]}})
        with self.assertRaises(NotReady):
            frozen_edits(self.memory, {**scope, "user_id": "another"}, [saved])

    def test_dense_does_not_replace_steps_or_the_previous_sparse(self):
        self.save("dense", 3)
        self.assertEqual(len(self.read().payload["steps"]), 7)
        self.save("sparse", 3)
        self.edit(1, evidence="sensor B")
        self.save("dense", 6)
        self.edit(2, trajectory="new calibration")
        view = self.read()
        self.assertEqual([s["ordinal"] for s in view.payload["steps"]], [4, 5, 6, 7])
        for expected in ("sparse-3", "sensor B", "new calibration"):
            self.assertEqual(view.render().count(expected), 1)
        self.assertNotIn("dense-6", view.render())
        self.assertNotIn("sensor A", view.render())
        self.assertEqual(self.memory.context(self.sid)["dense"]["history"], "dense-6")
        self.save("sparse", 7, authored_revision=2)
        self.assertNotIn("corrections", self.read().payload["published_memory"])

    def test_edit_before_first_sparse_does_not_claim_coverage(self):
        self.save("dense", 6)
        self.edit(1, evidence="sensor C")
        view = self.read()
        self.assertEqual(len(view.payload["steps"]), 7)
        self.assertIn("sensor C", view.render())
        self.assertNotIn("dense-6", view.render())
        inherited = {"origin": {"session_id": self.sid, "snapshot_id": "cut", "step_id": "7"},
                     "steps": self.steps, "checkpoint": {"history_selection": view.checkpoint}}
        self.edit(2, evidence="sensor D")
        self.assertIn("sensor D", self.read().render())
        fork = select_history({"id": "fork", "inherited_context": inherited}, actor="SessionSpirit")
        self.assertIn("sensor C", fork.render())
        self.assertNotIn("sensor D", fork.render())

    def test_absorbed_module_still_masks_parent_without_hiding_unrelated_edits(self):
        self.save("dense", 4)
        self.edit(1, evidence="parent reading", trajectory="parent procedure")
        inherited = {"origin": {"session_id": self.sid, "snapshot_id": "cut", "step_id": "7"},
                     "steps": self.steps, "checkpoint": {"history_selection": self.read().checkpoint}}
        config = self.memory.configuration(self.sid)
        self.sid = "child"
        self.memory.configure(self.sid, scope=config["scope"], goal="Follow-up", model={"model": "fixture"},
                              workspace_root=config["config"]["workspace_root"], budget_group_id="lab")
        self.save("dense", 5)
        self.edit(1, evidence="sensor A")
        pending = self.read(inherited)
        self.assertNotIn("parent reading", pending.render())
        self.assertIn("parent procedure", pending.render())
        self.save("sparse", 7, authored_revision=1)
        settled = self.read(inherited)
        self.assertNotIn("parent reading", settled.render())
        self.assertIn("parent procedure", settled.render())
        self.assertEqual(settled.render().count("sensor A"), 1)
        self.assertEqual(sorted(settled.checkpoint["published_memory"]["applied_edits"]), ["evidence"])
        self.assertNotIn("incorporated_modules", settled.render())
        self.assertNotIn("corrections", settled.payload["published_memory"])
        self.edit(2, history="revised child history")
        later = self.read(inherited).render()
        self.assertIn("revised child history", later)
        self.assertNotIn("parent reading", later)
        self.assertIn("parent procedure", later)
        self.assertIn("sensor A", later)

    def test_rendered_corrections_exclude_user_file_and_publication_metadata(self):
        self.save("dense", 4)
        self.edit(1, source={"kind": "human", "user_id": "operator-secret"}, evidence="calibrated")
        self.edit(2, source={"kind": "file", "path": "personal-note.md"}, history="repeatable")
        view = self.read()
        edits = view.checkpoint["published_memory"]["corrections"]
        self.assertEqual(edits["evidence"]["source"]["user_id"], "operator-secret")
        self.assertEqual(edits["history"]["source"]["path"], "personal-note.md")
        for private in ("operator-secret", "personal-note.md", edits["history"]["ref"]["object_id"]):
            self.assertNotIn(private, view.render())
        for visible in ("calibrated", "repeatable", "human", "file"):
            self.assertIn(visible, view.render())
