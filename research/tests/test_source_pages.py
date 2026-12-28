from base64 import b64decode, b64encode
from types import SimpleNamespace
import unittest

from aros_research.knowledge.service import KnowledgeService


class SourcePages(unittest.TestCase):
    def test_next_page_starts_at_the_character_boundary_only_for_text(self):
        content = "x温度".encode()
        ref = {"origin": "lab", "object_id": "sample", "version_id": "first"}

        def read(_, *, offset, limit, scope):
            chunk = content[offset:offset + limit]
            end = offset + len(chunk)
            return {"ref": ref, "object": {"ref": ref, "media_type": media},
                    "text": None, "data_base64": b64encode(chunk).decode(),
                    "offset": offset, "next_offset": end if end < len(content) else None}

        service = SimpleNamespace(universe=SimpleNamespace(read=read),
                                  annotate_files=lambda page: page,
                                  annotate_overviews=lambda page, scope: page)
        for media, end, text in (("text/plain; charset=utf-8", 1, "x"), ("application/octet-stream", 3, None)):
            page = KnowledgeService.read_source(service, ref, scope={}, limit=3)
            self.assertEqual(page["next_offset"], end)
            self.assertEqual(page["text"], text)
            self.assertEqual(b64decode(page["data_base64"]), content[:end])
