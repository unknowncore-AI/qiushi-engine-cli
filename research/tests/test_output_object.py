import json
from unittest import TestCase
from unittest.mock import patch

from aros_research.context.meta_trace import output_object


class ResearchOutputTests(TestCase):
    def test_plain_object_keeps_authored_content_without_searching_for_fragments(self):
        report = {"summary": 'Text with a } and a quoted {"result": 0}.', "phases": []}
        source = json.dumps({**report, "_meta_trace_field_normalization": 1,
                             "_meta_trace_syntax_normalization": {"kind": "claimed"}})
        with patch("aros_research.context.meta_trace._object_spans", side_effect=AssertionError):
            self.assertEqual(output_object("\n" + source + " "), report)
            duplicate = '{"outer": {"x": 0, "x": 1}}'
            self.assertEqual(output_object(duplicate), {"outer": {"x": 1}})
            with self.assertRaisesRegex(ValueError, "Duplicate research JSON field: x"):
                output_object(duplicate, require_unique_keys=True)

    def test_selection_still_considers_the_entire_response(self):
        response = {"Method": "Spirit-Response", "message": "finished"}
        selected = json.dumps(response)
        self.assertEqual(output_object('{"example": 1}\n' + selected), response)
        self.assertEqual(output_object("Answer\n" + selected), response)
        with self.assertRaisesRegex(ValueError, "Multiple research output objects"):
            output_object(selected + "\n" + selected)
