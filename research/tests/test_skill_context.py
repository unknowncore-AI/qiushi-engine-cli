import unittest
from unittest.mock import patch

from aros_research import extensions


class SkillContextTests(unittest.TestCase):
    @staticmethod
    def catalog_item(status):
        return {"ref": {"kind": "skill", "name": "research-writing"},
                "description": "Write a research document.", "content_status": status,
                "entrypoint": "SKILL.md", "package_path": "skills/research-writing"}

    @patch("aros_research.workspace_layout.model_location", return_value="skills/research-writing/SKILL.md")
    @patch("aros_research.extensions.catalog")
    def test_readable_skills_use_the_read_descriptor_without_repeated_status(self, catalog, _location):
        catalog.return_value = {"items": [self.catalog_item("readable")], "next_offset": None}

        result = extensions.skill_context("/workspace")

        self.assertNotIn("content_status", result["items"][0])
        self.assertEqual(result["items"][0]["read"], {
            "action": "read", "kind": "skill", "name": "research-writing", "path": "SKILL.md"})

    @patch("aros_research.workspace_layout.model_location", return_value="skills/broken/SKILL.md")
    @patch("aros_research.extensions.catalog")
    def test_unavailable_skills_keep_the_status_for_recovery(self, catalog, _location):
        catalog.return_value = {"items": [self.catalog_item("unavailable")], "next_offset": None}

        result = extensions.skill_context("/workspace")

        self.assertEqual(result["items"][0]["content_status"], "unavailable")


if __name__ == "__main__":
    unittest.main()
