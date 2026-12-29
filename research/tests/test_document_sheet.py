"""Worksheet reads use the retained workbook and its existing byte cursors."""
from importlib.util import find_spec
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from aros_research.knowledge.document import read_document


@unittest.skipUnless(find_spec("openpyxl"), "Requires the knowledge extra")
class WorksheetReads(unittest.TestCase):
    def setUp(self):
        from openpyxl import Workbook

        root = TemporaryDirectory()
        self.addCleanup(root.cleanup)
        self.cache = Path(root.name) / "cache"
        self.source = Path(root.name) / "results.xlsx"
        book = Workbook()
        book.active.title = "Run"
        book.active["A1"] = "first"
        trial = book.create_sheet("Run β")
        trial.append(["Δ", 41])
        trial.append(["=B1+1", 42])
        book.create_sheet("Empty")
        book.save(self.source)
        book.close()

    def test_sheet_survives_byte_pages_row_windows_and_replaced_path(self):
        first = read_document(self.source, self.cache, sheet="Run β", max_extract_units=1, limit=4)
        self.assertEqual(first["text"], "Δ\t4")
        self.source.write_bytes(b"replacement")
        cursor = first["next_cursor"]
        wrong = read_document(output_dir=self.cache, cursor=cursor, sheet="Run")
        self.assertEqual(wrong["error"]["code"], "cursor_sheet_mismatch")
        rest = read_document(output_dir=self.cache, cursor=cursor)
        second = read_document(output_dir=self.cache, cursor=rest["next_cursor"])
        self.assertEqual(rest["text"], "1")
        self.assertEqual(second["text"], "=B1+1\t42")
        self.assertEqual(second["units"][0]["locator"], "sheet:Run β/row:2")
        self.assertIsNone(second["next_cursor"])
        self.assertEqual(first["source"]["id"], second["source"]["id"])
        self.assertEqual(second["parser"]["sheet"], "Run β")

        whole = read_document(output_dir=self.cache, source_id=first["source"]["id"])
        self.assertTrue(whole["coverage"]["document_complete"])
        self.assertEqual(whole["text"], "first\n\nΔ\t41\n\n=B1+1\t42")

    def test_missing_and_empty_sheets_are_distinct(self):
        empty = read_document(self.source, self.cache, sheet="Empty")
        self.assertEqual(empty["status"], "empty")
        self.assertTrue(empty["coverage"]["representation_complete"])
        self.assertFalse(empty["coverage"]["document_complete"])
        absent = read_document(self.source, self.cache, sheet="Missing")
        self.assertEqual(absent["error"]["code"], "sheet_not_found")
        text = self.source.with_suffix(".txt")
        text.write_text("data", encoding="utf-8")
        wrong = read_document(text, self.cache, sheet="Run")
        self.assertEqual(wrong["error"]["code"], "sheet_requires_xlsx")
