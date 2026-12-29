"""Repository selection retains complete source versions independently of Git."""
import io
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
import zipfile

from aros_extensions.packages import PackageError
from aros_extensions.source_repositories import RepositoryCache, fetch_archive


class RepositorySourcesTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.cache = RepositoryCache(self.root / "cache")

    def git(self, *arguments):
        return subprocess.check_output(["git", *arguments], cwd=self.repository,
                                       stderr=subprocess.PIPE).decode().strip()

    def commit(self, text):
        (self.repository / "skills/paper/SKILL.md").write_text(text)
        self.git("add", ".")
        self.git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                 "commit", "-qm", text)
        return self.git("rev-parse", "HEAD")

    @unittest.skipUnless(shutil.which("git"), "Git fixture needs Git")
    def test_ref_refresh_preserves_complete_previous_version_and_offline_selection(self):
        self.repository = self.root / "repo with spaces"
        (self.repository / "skills/paper/resources").mkdir(parents=True)
        self.git("init", "-q")
        (self.repository / "skills/paper/resources/table.csv").write_text("x,y\n1,2\n")
        first = self.commit("First method")
        locator = self.cache.resolve((self.repository / "skills/paper").as_uri())
        before = self.cache.snapshot(locator)
        self.assertEqual(before["revision"], first)
        self.assertEqual(before["repository"], self.repository.as_uri())
        self.assertEqual(before["path"], "skills/paper")
        self.assertEqual((before["root"] / before["path"] / "resources/table.csv").read_text(), "x,y\n1,2\n")
        self.assertFalse((before["root"] / ".git").exists())
        second = self.commit("Second method")
        self.assertEqual(self.cache.snapshot(locator)["revision"], first)
        after = self.cache.snapshot(locator, refresh=True)
        self.assertEqual(after["revision"], second)
        frozen = {"repository": before["repository"], "revision": first, "path": before["path"]}
        with patch.object(self.cache, "_git", side_effect=AssertionError("offline version must not fetch")):
            retained = self.cache.snapshot(frozen)
        self.assertEqual((retained["root"] / retained["path"] / "SKILL.md").read_text(), "First method")
        shutil.rmtree(retained["root"])
        rebuilt = self.cache.snapshot(frozen)
        self.assertEqual(rebuilt["path"], "skills/paper")
        self.assertEqual((rebuilt["root"] / rebuilt["path"] / "SKILL.md").read_text(), "First method")

    @staticmethod
    def archive(entries):
        content = io.BytesIO()
        with zipfile.ZipFile(content, "w") as bundle:
            for name, text in entries.items():
                bundle.writestr(name, text)
        return content.getvalue()

    def test_github_ref_with_slashes_and_blob_resource_works_without_git(self):
        revision = "a" * 40
        locator = self.cache.resolve("https://github.com/team/methods/tree/feature/deep/skills/paper")
        archive = self.archive({"team-methods-aaaa/skills/paper/SKILL.md": "Method",
                                "team-methods-aaaa/skills/paper/resources/readme.md": "Resource"})
        calls = []

        def metadata(url, **_options):
            calls.append(url)
            if url.endswith("/feature%2Fdeep"):
                return {"sha": revision}
            raise HTTPError(url, 404, "Not found", {}, None)

        with patch.object(self.cache, "_json_url", side_effect=metadata), \
                patch.object(self.cache, "_download", side_effect=lambda url, target: target.write_bytes(archive)), \
                patch.object(self.cache, "_git", side_effect=AssertionError("GitHub must not require Git")):
            result = self.cache.snapshot(locator)
        self.assertEqual(len(calls), 2)
        self.assertEqual(result["path"], "skills/paper")
        self.assertEqual(result["revision"], revision)
        self.assertTrue((result["root"] / result["path"] / "resources/readme.md").is_file())
        blob = self.cache.resolve(f"https://github.com/team/methods/blob/{revision}/skills/paper/SKILL.md")
        with patch.object(self.cache, "_json_url", side_effect=AssertionError("cached immutable version")):
            selected = self.cache.snapshot(blob)
        self.assertEqual(selected["path"], "skills/paper")
        self.assertEqual(selected["root"], result["root"])

    def test_github_refresh_reuses_unchanged_content_and_retains_previous_selection(self):
        first, second = "a" * 40, "b" * 40
        locator = self.cache.resolve("https://github.com/team/methods/tree/main/skills/paper")
        archives = {revision: self.archive({f"methods-{revision}/skills/paper/SKILL.md": text})
                    for revision, text in ((first, "First method"), (second, "Second method"))}

        def download(url, target):
            target.write_bytes(archives[url.rsplit("/", 1)[-1]])

        with patch.object(self.cache, "_json_url", side_effect=[{"sha": first}, {"sha": first}, {"sha": second}]), \
                patch.object(self.cache, "_download", side_effect=download) as fetch:
            original = self.cache.snapshot(locator)
            unchanged = self.cache.snapshot(locator, refresh=True)
            self.assertEqual(fetch.call_count, 1)
            self.assertEqual(unchanged["root"], original["root"])
            updated = self.cache.snapshot(locator, refresh=True)
            self.assertEqual(fetch.call_count, 2)
        self.assertEqual(updated["revision"], second)
        self.assertEqual((updated["root"] / "skills/paper/SKILL.md").read_text(), "Second method")
        with patch.object(self.cache, "_download", side_effect=AssertionError("selected version is offline")):
            retained = self.cache.snapshot({**locator, "ref": first})
        self.assertEqual((retained["root"] / "skills/paper/SKILL.md").read_text(), "First method")

    def test_archive_cannot_write_outside_cache_or_expand_beyond_size_limit(self):
        locator = self.cache.resolve("https://github.com/team/methods")
        for entries, limit, message in [({"repo/../../outside.txt": "escape"}, 1000, "inside"),
                                         ({"repo/SKILL.md": "x" * 1024}, 100, "size limit")]:
            with self.subTest(message=message):
                self.cache.max_bytes = limit
                archive = self.archive(entries)
                with patch.object(self.cache, "_json_url", return_value={"sha": "b" * 40}), \
                        patch.object(self.cache, "_download", side_effect=lambda url, target: target.write_bytes(archive)):
                    with self.assertRaisesRegex(PackageError, message):
                        self.cache.snapshot(locator)
        self.assertFalse((self.root / "outside.txt").exists())

    def test_parse_keeps_remote_ref_and_rejects_path_escape(self):
        value = self.cache.resolve("https://gitlab.com/lab/tools.git#release/2")
        self.assertEqual(value["repository"], "https://gitlab.com/lab/tools.git")
        self.assertEqual(value["ref"], "release/2")
        with self.assertRaisesRegex(PackageError, "inside"):
            self.cache.snapshot({**value, "path": "../outside"})

    def test_download_npm_style_tar_keeps_resources_without_running_scripts(self):
        archive = self.root / "package.tgz"
        with tarfile.open(archive, "w:gz") as bundle:
            for name, text in {"package/package.json": '{"scripts":{"install":"exit 1"}}',
                               "package/skills/paper/SKILL.md": "Method",
                               "package/skills/paper/data.csv": "1,2"}.items():
                content = text.encode()
                info = tarfile.TarInfo(name)
                info.size = len(content)
                bundle.addfile(info, io.BytesIO(content))
        tree = fetch_archive(archive.as_uri(), self.root / "unpacked")
        self.assertEqual(tree, self.root / "unpacked")
        self.assertEqual((tree / "skills/paper/data.csv").read_text(), "1,2")
        self.assertIn("exit 1", (tree / "package.json").read_text())
        with tarfile.open(archive, "w:gz") as bundle:
            info = tarfile.TarInfo("../escaped")
            bundle.addfile(info, io.BytesIO())
        with self.assertRaisesRegex(PackageError, "inside"):
            fetch_archive(archive.as_uri(), self.root / "rejected")


if __name__ == "__main__":
    unittest.main()
