"""Repeated tool output in context must retain every observation and its owner."""
from copy import deepcopy
import json
from unittest import TestCase
from unittest.mock import patch

from aros_research.context.compiler import ContextCompiler
from aros_research.context.step_events import _run_events


def dialogue(rid, results):
    run = dict(kind="spirit", id=rid, spec={"messages": []})
    messages = []
    for i, (name, value, error) in enumerate(results):
        call = dict(name=name, tool_call_id=str(i), arguments={"path": f"data_{i}.txt"})
        messages.extend([dict(role="assistant", message_id=f"ask_{i}", tool_calls=[call]),
                         dict(role="tool", message_id=f"result_{i}", tool_call_id=str(i), is_error=error,
                              content=[dict(type="text", text=value)])])
    events = _run_events(run, [({}, dict(revision=2, messages=messages))], {}, set())
    header = dict(kind="dialogue_source", session_id="s", run_id=rid, events_available=len(events),
                  runs=[dict(run_id=rid, actor="SessionSpirit", kind="spirit")])
    return header, events


def reading(groups, *, actor="Agent2", max_chars=None, tools=(), conversation=()):
    state = dict(id="s", mode="discovery", model={}, goal="Measure", original_goal="Measure",
                 goal_revision=1, tools=list(tools), conversation=list(conversation),
                 steps=[dict(head, status="committed") for head, _ in groups if head["kind"] == "step_source"],
                 context_dialogues=[head for head, _ in groups if head["kind"] == "dialogue_source"])
    messages, checkpoint = ContextCompiler().compile(state, actor=actor, step_event_source=lambda **kw: groups,
                                                      history_policy={"max_chars": max_chars})
    text = next(m["content"][0]["text"] for m in messages if m["message_id"] == "context-step-events")
    return [json.loads(line) for line in text.splitlines()[1:-1]], checkpoint["step_event_selection"], text


class EventReadingTests(TestCase):
    def test_sibling_quotes_link_only_the_exact_receipt_in_the_same_parent(self):
        from aros_research.core.store import encode
        from aros_research.source_tools import READ_SOURCE_TOOL
        from aros_research.spirit.observations import SCHEMA

        def block(text):
            return {"type": "text", "text": text}

        text = "Original measurement Δ \0" * 35 + " valid only below 4 K"
        observation = dict(role="tool", tool_call_id="probe", content=[block(text)], message_id="sample")
        quote = encode({"messages": [dict(role="tool", tool_call_id="call-1", content=[block(text)])]})
        received = dict(message_id="reply-c:b", role="user",
                        content=[block("Session message from Agent1 (branch_result)"), block("Observed\n" + quote)])
        answer = dict(message_id="response", role="assistant", content=[block("I disagree with the calibration.")])
        header, _ = dialogue("parent", [])
        header["runs"] = [dict(run_id="parent", kind="core", actor="Agent1")]
        conversation = [dict(id="reply-" + rid, kind="branch_result", actor="Agent1", session_id="s",
                             source_run_id=rid, content=[block("Answer " + rid)], seq=i)
                        for i, rid in enumerate(("a", "c", "b"), 1)]

        def render(*, first=observation, owner="parent", rows=conversation, tools=(READ_SOURCE_TOOL,)):
            events = []
            for rid, items in [("a", [observation]), ("c", [first]), ("b", [received, answer])]:
                if items[0] is None:
                    continue
                result = dict(schema=SCHEMA, status="completed", run_id=rid, revision=5, messages=items)
                message = dict(role="user", message_id="reply-" + rid, content=[block("Returned\n" + encode(result))])
                run = dict(kind="core", id=owner if rid == "c" else "parent", spec={"messages": []})
                events.extend(_run_events(run, [({"snapshot_id": "cut"}, dict(revision=9, messages=[message]))],
                                          {}, set()))
            saved = deepcopy(events)
            view, _, _ = reading([(header, events)], tools=tools, conversation=rows)
            self.assertEqual(events, saved)
            newest = json.loads(view[-1]["content"][0]["text"].partition("\n")[2])
            self.assertEqual(newest["messages"][1], answer)
            quoted = newest["messages"][0]
            self.assertEqual(quoted["content"][0], received["content"][0])
            return quoted["content"][1]["text"], view

        linked, view = render()
        self.assertEqual(json.loads(linked.partition("\n")[2])["source"], {"read_ref": view[2]["source"]["read_ref"]})
        self.assertEqual(view[2]["source"]["read_ref"]["message_id"], "reply-c")
        for case, variant in {
            "not received": dict(first=None),
            "another parent": dict(owner="another"),
            "no reader": dict(tools=[]),
            "same text from another source": dict(rows=[conversation[0], conversation[2]]),
            "different recipient": dict(rows=[conversation[0], dict(conversation[1], recipient="Agent3"), conversation[2]]),
            "partial": dict(first=dict(observation, selection="reference_only")),
            "updated condition": dict(first=dict(observation, content=[block(text.replace("below", "above"))])),
        }.items():
            with self.subTest(case=case):
                self.assertEqual(render(**variant)[0], "Observed\n" + quote)

    def test_repeated_captures_keep_the_first_request_and_a_successors_own_result(self):
        request = dict(role="assistant", message_id="m", tool_calls=[
            dict(name="read", tool_call_id="probe", arguments={"path": "series.csv"})])
        response = dict(role="tool", message_id="t", tool_call_id="probe",
                        content=[dict(type="text", text="4.7 V")])
        first = dict(kind="core", id="first", spec={"messages": []})
        captures = [({}, dict(revision=i, messages=[request])) for i in range(3)]
        seen = set()
        events = _run_events(first, captures, {}, set(), seen=seen)
        self.assertEqual([item["source"]["revision"] for item in events], [0])
        successor = dict(kind="core", id="next", spec={"messages": [request]})
        result, = _run_events(successor, [({}, dict(revision=4, messages=[request, response]))],
                              {}, set(), seen=seen)
        self.assertEqual(result["call"]["source"]["run_id"], "next")
        self.assertEqual(result["call"]["request"]["arguments"], {"path": "series.csv"})

    def test_independent_runs_in_one_step_may_reuse_message_and_call_ids(self):
        header = dict(kind="step_source", session_id="s", ordinal=1, role="Agent1", runs=[])
        seen, events = set(), []
        for rid in ("first", "other"):
            request = dict(role="assistant", message_id="a", tool_calls=[
                dict(name="read", tool_call_id="t", arguments={"path": rid})])
            result = dict(role="tool", message_id="b", tool_call_id="t", content=[dict(type="text", text="1")])
            run = dict(kind="core", id=rid, spec={"messages": []})
            header["runs"].append(dict(run_id=rid, actor="Agent1", kind="core"))
            events.extend(_run_events(run, [({}, dict(revision=2, messages=[request, result]))], {}, set(), seen=seen))
        header["events_available"] = len(events)
        rows, _, _ = reading([(header, events)])
        self.assertEqual([row["source"]["read_ref"]["run_id"] for row in rows[1:]],
                         ["first", "first", "other", "other"])
        self.assertEqual([row["tool_calls"][0]["arguments"]["path"] for row in rows[1::2]], ["first", "other"])
        self.assertEqual([row["tool_call_id"] for row in rows[2::2]], ["call-1", "call-2"])
        self.assertTrue(all(row["content"][0]["text"] == "1" for row in rows[2::2]))

    def test_both_sides_fit_when_the_original_request_replaces_arguments_in_the_result(self):
        group = dialogue("r", [("write", "saved", False)])
        request, result = group[1]
        body = "sample data " * 300
        request["tool_calls"][0]["arguments"]["content"] = body
        request["content"] = [{"type": "text", "text": "Use the calibrated series."}]
        full, _, reference = reading([group])
        rows, checkpoint, text = reading([group], max_chars=len(reference) + 1)
        self.assertEqual(rows, full)
        self.assertEqual(text.count(body), 1)
        self.assertEqual(rows[1]["content"], request["content"])
        self.assertEqual(rows[2]["content"], result["content"])
        self.assertNotIn("call", rows[2])
        self.assertEqual([item["selection"] for item in checkpoint["dialogues"][0]["selected"]],
                         ["complete", "complete"])

    def test_a_request_that_still_does_not_fit_leaves_its_arguments_on_the_result(self):
        group = dialogue("r", [("read", "sample", False)])
        request, result = group[1]
        request["content"] = [{"type": "text", "text": "reason " * 2000}]
        rows, _, text = reading([group], max_chars=2300)
        self.assertLessEqual(len(text), 2300)
        self.assertEqual(rows[-1]["call"]["request"]["arguments"], result["call"]["request"]["arguments"])
        self.assertEqual(rows[-1]["content"], result["content"])
        self.assertNotIn("reason", text)

    def test_oversized_history_keeps_errors_and_sources_without_tokenizing_every_body(self):
        from aros_research.context import step_events
        condition = "Below 7 K only."
        report = "measurement failed " + "0123456789" * 3250
        readable = "start" + " " * 4000 + "end"
        group = dialogue("r", [("read", condition, False), ("read", report, True), ("read", readable, False)])
        _, base, _ = reading([dialogue("r", [])])
        target = base["base_input_estimate"] + 2600
        with patch("aros_research.core.context_policy.initial_input_limit", return_value=(target, target)), \
                patch.object(step_events, "history_size", wraps=step_events.history_size) as measured:
            rows, _, _ = reading([group])
        first, failed, last = [row for row in rows if row["kind"] == "tool_result"]
        self.assertEqual([row["content"][0]["text"] for row in (first, last)], [condition, readable])
        self.assertTrue(failed["is_error"])
        self.assertEqual(failed["selection"], "reference_only")
        self.assertEqual(failed["source"]["read_ref"]["message_id"], "result_1")
        self.assertFalse(any(report in call.args[0] for call in measured.call_args_list))

    def test_parallel_results_release_only_their_own_requests_under_a_token_limit(self):
        calls = [dict(name="write", tool_call_id=str(i), arguments={"text": f"sample {i} " * 500})
                 for i in range(2)]
        native = [dict(role="assistant", message_id="parallel", tool_calls=calls)]
        native.extend(dict(role="tool", message_id=f"result_{i}", tool_call_id=str(i),
                           content=[dict(type="text", text="ok")]) for i in range(2))
        run = dict(kind="spirit", id="r", spec={"messages": []})
        header, _ = dialogue("r", [])
        events = _run_events(run, [({}, dict(revision=1, messages=native))], {}, set())
        header["events_available"] = len(events)
        groups = [(header, events)]
        full, checkpoint, _ = reading(groups)
        target = checkpoint["base_input_estimate"] + checkpoint["selected_estimate"] + 32
        with patch("aros_research.core.context_policy.initial_input_limit", return_value=(target, target)):
            rows, selected, _ = reading(groups)
        self.assertLessEqual(selected["selected_estimate"], selected["available_estimate"])
        self.assertEqual(rows, full)
        self.assertEqual([item["arguments"] for item in rows[1]["tool_calls"]], [c["arguments"] for c in calls])
        self.assertFalse(any("call" in item for item in rows[2:]))
        self.assertEqual(rows[2]["same_content_as"], rows[3]["tool_call_id"])

    def test_only_equal_successful_text_in_the_same_run_and_tool_is_shared(self):
        text = 'SessionSpirit revision_3  数据 {"sha256": "literal"}'
        groups = [dialogue("new", [("read", text, False), ("read", text, True), ("read", text, False),
                                   ("other", text, False), ("read", text + " ", False)]),
                  dialogue("old", [("read", text, False)])]
        saved = deepcopy(groups)
        for actor in ("SessionSpirit", "Agent3"):
            rows, checkpoint, _ = reading(groups, actor=actor)
            self.assertEqual(rows[0]["runs"][0]["actor"], "Spirit")
            results = [row for row in rows if row["kind"] == "tool_result"]
            self.assertEqual([r.get("same_content_as") for r in results], [None, "call-3", None, None, None, None])
            self.assertEqual([r["content"][0]["text"] for r in results if "content" in r],
                             [text, text, text, text, text + " "])
            self.assertTrue(results[2]["is_error"])
            self.assertNotIn("call", results[1])
            self.assertEqual(results[1]["source"]["read_ref"]["message_id"], "result_0")
            self.assertEqual([len(group["selected"]) for group in checkpoint["dialogues"]], [2, 10])
            self.assertEqual(checkpoint["dialogues"][1]["source"]["runs"][0]["actor"], "SessionSpirit")
        self.assertEqual(saved, groups)

    def test_request_outside_the_cut_stays_with_its_result_and_unprinted_text_cannot_be_reused(self):
        groups = [dialogue("r", [("read", "X" * 6000, False)] * 2)]
        rows, _, text = reading(groups, max_chars=2400)
        self.assertLessEqual(len(text), 2400)
        self.assertNotIn("same_content_as", str(rows))
        self.assertEqual(rows[-1]["selection"], "reference_only")
        groups[0][1][:] = groups[0][1][-1:]
        rows, _, _ = reading(groups)
        self.assertEqual(rows[-1]["call"]["request"]["arguments"], {"path": "data_1.txt"})
        self.assertEqual(rows[-1]["call"]["source"]["read_ref"]["message_id"], "ask_1")
