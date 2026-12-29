import io
import json
from pathlib import Path
import unittest

from aros_extensions.bundles import bundled_catalog
from aros_extensions.metadata import read_metadata


class LocalizedDescriptionTests(unittest.TestCase):
    def skill(self, text):
        return read_metadata(io.BytesIO(text.encode("utf-8")), "SKILL.md")

    def test_skill_header_keeps_default_description(self):
        result = self.skill('---\nname: method\ndescription: Read data.\ndescriptions:\n  zh-CN: "读取数据。"\n---\n\n# Method\n')
        self.assertEqual(result["description"], "Read data.")
        self.assertEqual(result["descriptions"], {"zh-CN": "读取数据。"})
        self.assertEqual(result["metadata_status"], "available")

    def test_absent_empty_and_invalid_descriptions(self):
        for field in ("", 'descriptions:\n  zh-CN: "  "\n'):
            result = self.skill("---\nname: method\ndescription: Read data.\n" + field + "---\n")
            self.assertNotIn("descriptions", result)
            self.assertEqual(result["metadata_status"], "available")
        self.assertEqual(self.skill("---\nname: method\ndescriptions: 中文\n---\n")["metadata_status"], "invalid")

    def test_plugin_manifest_carries_descriptions(self):
        manifest = {"name": "data", "description": "Read data.", "descriptions": {"zh-CN": "读取数据。"}}
        result = read_metadata(io.BytesIO(json.dumps(manifest).encode("utf-8")), "plugin.json")
        self.assertEqual(result["descriptions"], {"zh-CN": "读取数据。"})

    def test_bundled_packages_include_localized_descriptions(self):
        root = Path(__file__).resolve().parents[1] / "aros_extensions" / "bundled"
        files = [*root.glob("skills/*/SKILL.md"), *root.glob("plugins/*/skills/*/SKILL.md"),
                 *root.glob("plugins/*/plugin.json"), *root.glob("mcp/*/manifest.json")]
        self.assertTrue(files)
        for path in files:
            with self.subTest(path=path), path.open("rb") as stream:
                result = read_metadata(stream, path.name)
                self.assertEqual(result["metadata_status"], "available")
                self.assertTrue(result.get("description"))
                self.assertTrue(result.get("descriptions", {}).get("zh-CN"))

    def test_bundled_catalogue_includes_chinese_descriptions(self):
        for item in bundled_catalog()["items"]:
            with self.subTest(bundle=item["bundle_id"]):
                self.assertTrue(item["descriptions"]["zh-CN"])
                self.assertTrue(item["description"])
