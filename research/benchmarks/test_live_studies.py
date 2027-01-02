"""Check study accounting without launching a model or service."""
import json
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import live_studies
import scripted_studies
from scripted import reply


class ScriptedReplies(unittest.TestCase):
    def test_tracer_keeps_step_numbers_languages_and_references(self):
        _, goal, steps = scripted_studies.workloads()[0]
        targets = [dict(ordinal=3, source_id="r1", languages=["auto", "en"]),
                   dict(ordinal=0, source_id="r5", languages=["auto"])]
        messages = [
            dict(role="system", content="You are Tracer, the progress agent."),
            dict(role="user", content=json.dumps({"original_goal": {"text": goal}})),
            dict(role="user", content=json.dumps({"goal": {}, "step_explanations": targets})),
            dict(role="user", content=json.dumps({"fresh": [], "step_explanations": targets})),
        ]
        self.assertEqual(reply(messages, goal, steps)["step_explanations"], [
            dict(source_id="r1", language="auto", text=steps[2]),
            dict(source_id="r1", language="en", text=steps[2]),
            dict(source_id="r5", language="auto", text=goal),
        ])


class StudyAccounting(unittest.TestCase):
    def batch(self, *cases, require_files=False, download=None):
        args = SimpleNamespace(cli="unused", connection=None, max_total_tokens=None,
                               max_steps=4, sessions=len(cases), clients=1, require_files=require_files)

        def study(index, case):
            def stream(command, reader):
                yield json.dumps(dict(type="session", id=case.pop("session", str(index))))
                yield json.dumps(dict(type="result", outcome="completed", **case))
                reader["exit_code"] = 0
            return live_studies.study(index, args, stream, (), download)

        with patch.object(live_studies, "emit") as emit:
            rows = [study(index, case) for index, case in enumerate(cases)]
            status = live_studies.summarize(rows, args, 1, False, ())
            return status, emit.call_args.kwargs, rows

    def test_live_studies_forward_only_requested_limits(self):
        for limits in ([], ["--max-steps", "17"], ["--max-total-tokens", "900000"]):
            with self.subTest(limits=limits), patch("sys.argv", ["study", *limits]):
                args = live_studies.arguments("Study")
                stream = unittest.mock.Mock(return_value=())
                with patch.object(live_studies, "emit"):
                    live_studies.study(0, args, stream, ())
                command = stream.call_args.args[0]
                self.assertEqual(command[command.index("--jsonl") + 1:], limits)

    def test_lost_reply_retains_the_command_and_last_valid_event_including_private_work(self):
        args = SimpleNamespace(cli="unused", connection=None, max_steps=None, max_total_tokens=None, require_files=False)
        with patch.object(live_studies, "emit") as emit:
            def stream(command, reader):
                key = command[command.index("--command-id") + 1]
                self.assertEqual(emit.call_args.args[0], "launch")
                self.assertEqual(emit.call_args.kwargs["command_id"], key)
                self.assertEqual(reader["command_id"], key)
                yield json.dumps(dict(type="session", id="S", after=0))
                for seq, kind in ((23, "step_committed"), (37, "run_consumed")):
                    yield json.dumps(dict(type="event", event=dict(seq=seq, kind=kind, data={})))
                reader["exit_code"] = 1
            row = live_studies.study(0, args, stream, ())
            self.assertEqual((row["id"], row["after"], row["committed"], row["outcome"]),
                             ("S", 37, 1, "stream_lost"))
            self.assertEqual(emit.call_args.kwargs["command_id"], row["command_id"])
            self.assertNotIn("reader_error", row)

    def test_invalid_event_does_not_move_the_recovery_cursor_past_the_gap(self):
        args = SimpleNamespace(cli="unused", connection=None, max_steps=None, max_total_tokens=None, require_files=False)
        with patch.object(live_studies, "emit"):
            def stream(command, reader):
                yield json.dumps(dict(type="session", id="S", after=0))
                for seq in (9, 9, 17):
                    yield json.dumps(dict(type="event", event=dict(seq=seq, kind="run_consumed", data={})))
            row = live_studies.study(0, args, stream, ())
            self.assertEqual(row["after"], 9)
            self.assertIn("did not advance", row["reader_error"])

    def test_declarations_and_previous_files_are_not_closing_outputs(self):
        status, totals, rows = self.batch(
            dict(answer="  ", outputs={"artifacts": [{"path": "a"}], "file_errors": [{"code": "missing"}]}),
            dict(previous_files_step=1), dict(outputs={"artifacts": [{"label": "note"}]}),
            dict(unresolved_publication="old"))
        self.assertEqual(status, 1)
        self.assertEqual(totals["completed_with_output"], 0)
        self.assertEqual((totals["file_errors"], totals["unresolved_publications"]), (1, 1))
        self.assertEqual(rows[1]["previous_files_step"], 1)

    def test_attachment_studies_count_only_files_on_the_closing_publication(self):
        with patch("sys.argv", ["study", "--require-files"]):
            args = live_studies.arguments("Study")
        stream = unittest.mock.Mock(return_value=())
        with patch.object(live_studies, "emit"):
            live_studies.study(0, args, stream, ())
        self.assertIn("Attach the data and code", stream.call_args.args[0][2])
        attached = {"outputs": {"files": [{"mode": "current", "path": "observations.csv"}]}}
        reply = {"answer": "See the attached CSV.", "previous_files_step": 1}
        for required in (False, True):
            status, totals, _ = self.batch(reply, attached, require_files=required, download=lambda command: 0)
            self.assertEqual(status, int(required))
            self.assertEqual(totals["completed_with_output"], 2)
            self.assertEqual(totals["completed_with_files"], 1)
            self.assertEqual(totals["answers_without_files"], 1)
        self.assertEqual(self.batch(attached, require_files=True, download=lambda command: 0)[0], 0)

    def test_required_transfers_preserve_versions_and_count_partial_results(self):
        download = unittest.mock.Mock(side_effect=[0, 1, OSError("not started")])
        attached = {"outputs": {"files": [
            dict(mode="snapshot", path="live.csv", snapshot_id="saved", snapshot_path="-测量.csv"),
            dict(mode="current", path="live.csv"),
            dict(mode="snapshot", path="live.csv", snapshot_id="old"),
            dict(mode="current", path="empty.log"),
        ]}}
        self.assertEqual(self.batch(attached, download=download)[0], 0)
        download.assert_not_called()
        status, totals, rows = self.batch(attached, require_files=True, download=download)
        self.assertEqual([call.args[0] for call in download.call_args_list], [
            ["unused", "files", "download", "--snapshot-id=saved", "--", "-测量.csv", "-"],
            ["unused", "files", "download", "--", "live.csv", "-"],
            ["unused", "files", "download", "--", "empty.log", "-"],
        ])
        self.assertEqual((status, totals["completed_with_files"], rows[0]["files"]), (1, 1, 4))
        for result in (totals, rows[0]):
            self.assertEqual((result["files_read"], result["file_read_errors"], result["files_unverified"]),
                             (1, 1, 2))

    def test_a_successful_part_does_not_hide_a_failed_file(self):
        for errors in ([], [{"code": "not_file"}]):
            status, totals, _ = self.batch(dict(answer="Answer"),
                dict(outputs={"files": [{"path": "a"}], "file_errors": errors}))
            self.assertEqual(totals["completed_with_output"], 2)
            self.assertEqual(status, int(bool(errors)))

    def test_result_cannot_change_the_study_or_count_one_twice(self):
        status, totals, rows = self.batch(dict(id="other", answer="A"),
            dict(session="shared", answer="B"), dict(session="shared", answer="C"))
        self.assertEqual(status, 1)
        self.assertEqual(totals["reader_errors"], 1)
        self.assertEqual(totals["duplicate_sessions"], 1)
        self.assertEqual(totals["completed_with_output"], 0)
        self.assertEqual(rows[0]["id"], "0")


if __name__ == "__main__":
    unittest.main()
