import unittest

from aros_research.context.history_selection import HistoryCapacityError, history_step_digest, select_history


class InheritedRevisions(unittest.TestCase):
    def setUp(self):
        step = {"id": "s", "ordinal": 1, "role": "Agent3", "phase": "Explore", "artifacts": [],
                "meta_trace": {"Deep-Reasoning": "Recorded at 8 V.",
                               "Research-Relay": {"tx_task": "Measure", "rx_task": "Interpret"}}}
        self.publication = {
            "session_id": "lab", "ref": {"object_id": "notes", "version_id": "v2"},
            "coverage": [{"step_id": "s", "ordinal": 1, "sha256": history_step_digest(step)}],
            "dense": {"evidence": "Old calibration"}, "sparse": {"evidence": "Use 6 V.", "history": "Trial A"}}
        self.session = {"id": "followup", "inherited_context": {
            "origin": {"session_id": "lab", "step_id": "s", "snapshot_id": "bench"}, "steps": [step],
            "checkpoint": {"history_selection": {"published_memory": self.publication}}}}

    def test_recent_original_and_later_revision_are_both_needed(self):
        self.assertNotIn("Use 6 V.", select_history(self.session, actor="Agent2").render())
        self.publication["amendment"] = {"revision": 1, "source": {"kind": "file"},
                                         "modules": {"evidence": "Use 6 V."}}
        view = select_history(self.session, actor="Agent2")
        self.assertIn("Recorded at 8 V.", view.render())
        self.assertEqual(view.render().count("Use 6 V."), 1)
        self.assertNotIn("Old calibration", view.render())
        with self.assertRaises(HistoryCapacityError):
            select_history(self.session, actor="Agent2", policy={"max_chars": len(view.render()) - 1})
        child_step = {**self.session["inherited_context"]["steps"][0], "id": "c",
                      "meta_trace": {"Deep-Reasoning": "Independent calibration",
                                     "Research-Relay": {"tx_task": "Check", "rx_task": "Revise"}}}
        self.session["steps"] = [child_step]
        self.session["published_memory"] = {
            "session_id": "followup", "ref": {"object_id": "child", "version_id": "v1"},
            "coverage": [{"step_id": "c", "ordinal": 1, "sha256": history_step_digest(child_step)}],
            "dense": {"evidence": "Use 5 V."}, "sparse": {},
            "amendment": {"revision": 1, "source": {"kind": "human"}, "modules": {"evidence": "Use 5 V."}}}
        updated = select_history(self.session, actor="Agent2")
        self.assertIn("Use 5 V.", updated.render())
        self.assertNotIn("Use 6 V.", updated.render())
        self.assertIn("Trial A", updated.render())
        self.assertEqual(updated.checkpoint["inherited_publications"], [self.publication])

    def test_rebuilt_publication_keeps_its_authored_input_only_for_matching_steps(self):
        self.publication.update(authored_revision=1, authored_ref={"object_id": "edit", "version_id": "v1"})
        self.assertIn("Use 6 V.", select_history(self.session, actor="SessionSpirit").render())
        self.session["inherited_context"]["steps"][0]["meta_trace"]["Deep-Reasoning"] = "Another trial"
        self.assertNotIn("Use 6 V.", select_history(self.session, actor="SessionSpirit").render())
