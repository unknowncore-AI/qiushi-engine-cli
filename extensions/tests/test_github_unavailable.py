"""Public package installation remains usable when GitHub metadata is unavailable."""
import io
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch
from urllib.error import HTTPError, URLError
import zipfile

from aros_extensions import ExtensionStore, PackageError
from aros_extensions.sources import ExtensionSources
from aros_extensions.release_packages import public_release, release_asset
from aros_extensions.research_software import resolve
from aros_extensions.source_catalog import RepositoryCatalog
from aros_extensions.source_repositories import RepositoryCache


class GithubUnavailableTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.store = ExtensionStore(self.root / 'store')
        self.addCleanup(self.store.close)
        self.sources = ExtensionSources(self.store)
        self.revision = 'b' * 40

    def unavailable(self, url, **kwargs):
        raise HTTPError(url, 403, 'API rate limit exceeded', {}, None)

    def download(self, url, target):
        self.assertTrue(url.startswith('https://codeload.github.com/'))
        with zipfile.ZipFile(target, 'w') as bundle:
            bundle.comment = self.revision.encode()
            bundle.writestr('source/plugin.json', json.dumps({'name': 'sample', 'skills': ['skills/research']}))
            bundle.writestr('source/skills/research/SKILL.md', '---\nname: research\ndescription: Research method\n---\nRead resources.')
            bundle.writestr('source/skills/research/data.csv', 'x,y\n1,2\n')

    def test_rate_limited_discovery_installs_complete_frozen_version_without_git(self):
        sid = self.sources.add('https://github.com/example/tools')['source']['source_id']
        with patch.object(self.sources.cache, '_json_url', side_effect=self.unavailable), patch.object(
                self.sources.cache, '_download', side_effect=self.download), patch.object(
                self.sources.cache, '_git', side_effect=AssertionError('Git is not required')):
            page = self.sources.search(kind='plugin', source_id=sid)
            self.assertFalse(page.get('errors'))
            item = page['items'][0]
            selected = self.sources._entry(item['entry_id'])['_locator']
            self.assertEqual(selected['ref'], self.revision)
            self.revision = 'c' * 40
            result = self.sources.install(item['entry_id'], 'install')
        self.assertEqual(result['name'], 'sample')
        self.assertEqual(self.store.read('plugin', 'sample', 'skills/research/data.csv')['text'], 'x,y\n1,2\n')
        self.assertEqual(selected['ref'], 'b' * 40)

    def test_slash_branch_and_directory_keep_the_source_commit(self):
        cache = self.sources.cache
        locator = cache.resolve('https://github.com/example/tools/tree/release/optics/skills/research')
        urls = []
        def download(url, target):
            urls.append(url)
            if url.endswith('/release'):
                raise HTTPError(url, 404, 'Not found', {}, None)
            self.download(url, target)
        with patch.object(cache, '_json_url', side_effect=self.unavailable), patch.object(cache, '_download', side_effect=download):
            result = cache.snapshot(locator)
        self.assertEqual(result['path'], 'skills/research')
        self.assertEqual(result['revision'], self.revision)
        self.assertTrue(urls[1].endswith('/release%2Foptics'))

    def test_fixed_commit_download_does_not_use_github_api(self):
        cache = self.sources.cache
        with patch.object(cache, '_json_url', side_effect=AssertionError('no API')), patch.object(cache, '_download', side_effect=self.download):
            result = cache.snapshot({'repository': 'https://github.com/example/tools', 'revision': self.revision})
        self.assertEqual(result['revision'], self.revision)

    def test_missing_repository_does_not_use_fallback(self):
        with patch.object(self.sources.cache, '_json_url', side_effect=HTTPError('url', 404, 'Not found', {}, None)), patch.object(
                self.sources.cache, '_download', side_effect=AssertionError('not a transport failure')):
            with self.assertRaisesRegex(PackageError, '404'):
                self.sources.cache.snapshot(self.sources.cache.resolve('https://github.com/example/absent'))

    def test_archive_without_commit_is_not_cached_as_a_version(self):
        def incomplete(url, target):
            with zipfile.ZipFile(target, 'w') as bundle:
                bundle.writestr('source/plugin.json', '{}')
        with patch.object(self.sources.cache, '_json_url', side_effect=self.unavailable), patch.object(
                self.sources.cache, '_download', side_effect=incomplete):
            with self.assertRaisesRegex(PackageError, 'source commit'):
                self.sources.cache.snapshot(self.sources.cache.resolve('https://github.com/example/tools'))

    def test_tree_service_failure_uses_archive_after_version_resolution(self):
        def metadata(url, **kwargs):
            if '/commits/' in url:
                return {'sha': self.revision}
            raise URLError('GitHub API connection failed')
        sid = self.sources.add('https://github.com/example/tools')['source']['source_id']
        with patch.object(self.sources.cache, '_json_url', side_effect=metadata), patch.object(
                self.sources.cache, '_download', side_effect=self.download):
            self.assertEqual(self.sources.search(kind='plugin', source_id=sid)['items'][0]['name'], 'sample')

    def test_named_environment_is_described_when_the_metadata_api_refuses(self):
        environment = {'presentation': {'en': {'summary': 'Research design, sources and analysis.'}}}
        manifest = {'name': 'hss-research', 'version': '0.1.0', 'environment': environment, 'skills': ['skills'],
                    'mcpServers': {'hss': {'command': '${RESEARCH_PYTHON}', 'args': ['${PACKAGE_ROOT}/server.py']}}}

        def download(url, target):
            with zipfile.ZipFile(target, 'w') as bundle:
                bundle.comment = self.revision.encode()
                bundle.writestr('source/plugin.json', json.dumps(manifest))
                bundle.writestr('source/pyproject.toml', '[project]\nversion = "0.1.0"\n')
                bundle.writestr('source/skills/research/SKILL.md', '---\nname: research\ndescription: Method\n---\n')

        with patch.object(self.sources.cache, '_json_url', side_effect=self.unavailable), patch.object(
                self.sources.cache, '_download', side_effect=download):
            page = self.sources.search(kind='plugin', source_id='hss-research', environment=True, refresh=True)
            self.assertNotIn('errors', page)
            self.assertEqual(page['items'][0]['environment']['presentation'], environment['presentation'])
            detail = self.sources.inspect(entry_id=page['items'][0]['entry_id'])
        self.assertEqual(detail['entry']['version'], '0.1.0')
        self.assertEqual(sorted(detail['components']), ['mcp', 'skill'])

    def test_catalogue_fallback_retains_the_resolved_revision(self):
        commits = []

        def metadata(url, **kwargs):
            if '/commits/' in url:
                commits.append(url)
                return {'sha': self.revision if len(commits) == 1 else 'c' * 40}
            raise URLError('metadata service unavailable')

        def download(url, target):
            self.assertTrue(url.endswith('/' + self.revision))
            self.download(url, target)

        catalog = RepositoryCatalog(self.sources.cache)
        with patch.object(self.sources.cache, '_json_url', side_effect=metadata), patch.object(
                self.sources.cache, '_download', side_effect=download):
            result = catalog.files({'repository': 'https://github.com/example/tools'}, ['plugin.json'])
        self.assertEqual(result['revision'], self.revision)
        self.assertEqual(json.loads(result['files']['plugin.json'])['name'], 'sample')
        self.assertEqual(len(commits), 1)

    def test_raw_metadata_failure_reads_the_same_package_from_its_snapshot(self):
        def metadata(url, **kwargs):
            if '/commits/' in url:
                return {'sha': self.revision}
            return {'tree': [{'path': path, 'type': 'blob'}
                             for path in ['plugin.json', 'skills/research/SKILL.md']]}

        with patch.object(self.sources.cache, '_json_url', side_effect=metadata), patch(
                'aros_extensions.source_catalog.urlopen', side_effect=self.unavailable), patch.object(
                self.sources.cache, '_download', side_effect=self.download):
            result = RepositoryCatalog(self.sources.cache).package({'repository': 'https://github.com/example/tools'})
        self.assertEqual(result['name'], 'sample')
        self.assertEqual(result['components'], [{'kind': 'skill', 'path': 'skills/research/SKILL.md'}])

    @unittest.skipUnless(shutil.which('git'), 'Git fixture needs Git')
    def test_git_fallback_uses_the_selected_version_for_each_download_path(self):
        repository = self.root / 'repository'
        repository.mkdir()

        def git(*args):
            return subprocess.run(['git', '-c', 'user.name=Example', '-c', 'user.email=example@test.invalid',
                                   *args], cwd=repository, check=True, capture_output=True).stdout.decode().strip()

        git('init', '--quiet')
        (repository / 'plugin.json').write_text('{"name":"selected"}')
        git('add', '.')
        git('commit', '--quiet', '-m', 'Selected package')
        selected = git('rev-parse', 'HEAD')
        (repository / 'plugin.json').write_text('{"name":"newer"}')
        git('commit', '--quiet', '-am', 'Newer package')
        latest = git('rev-parse', 'HEAD')
        for mode in ('fixed', 'resolved', 'unavailable'):
            with self.subTest(mode=mode):
                cache = RepositoryCache(self.root / mode)
                original_git = cache._git
                requested = []

                def local_git(arguments, cwd, **kwargs):
                    if arguments[0] == 'fetch':
                        requested.append(arguments[-1])
                        arguments = [repository.as_uri() if arg == 'https://github.com/example/tools' else arg
                                     for arg in arguments]
                    return original_git(arguments, cwd, **kwargs)

                locator = {'repository': 'https://github.com/example/tools'}
                if mode == 'fixed':
                    locator['revision'] = selected
                expected = latest if mode == 'unavailable' else selected
                with patch.object(cache, '_json_url', return_value={'sha': selected},
                                  side_effect=self.unavailable if mode == 'unavailable' else None), patch.object(
                        cache, '_download', side_effect=lambda url, target: self.unavailable(url)), patch.object(
                        cache, '_git', side_effect=local_git):
                    result = cache.snapshot(locator)
                self.assertEqual(result['revision'], expected)
                self.assertEqual(requested, ['HEAD' if mode == 'unavailable' else selected])
                self.assertEqual(json.loads((result['root'] / 'plugin.json').read_text())['name'],
                                 'newer' if mode == 'unavailable' else 'selected')

    def test_versioned_asset_can_download_without_metadata_api(self):
        url = 'https://github.com/example/tools/releases/download/v1.0.0/tools.zip'
        self.assertEqual(release_asset(url, self.unavailable), {'type': 'archive', 'url': url, 'version': 'v1.0.0'})

    def test_public_release_follows_latest_and_only_reads_attached_assets(self):
        page = io.BytesIO()
        page.geturl = lambda: 'https://github.com/example/tools/releases/tag/v1.2.0'
        assets = io.BytesIO(b'<a href="/example/tools/releases/download/v1.2.0/tools.zip">Download</a>'
                           b'<a href="/example/tools/archive/refs/tags/v1.2.0.zip">Source code</a>'
                           b'<a href="https://other.test/unrelated.zip">Other</a>')
        with patch('aros_extensions.release_packages.urlopen', side_effect=[page, assets]):
            release = public_release('example/tools')
        self.assertEqual(release['tag_name'], 'v1.2.0')
        self.assertEqual(release['assets'], [{'name': 'tools.zip', 'browser_download_url': 'https://github.com/example/tools/releases/download/v1.2.0/tools.zip'}])

    def test_both_research_systems_resolve_public_release_when_api_is_limited(self):
        for software, prefix in [('iop-lab', 'iop-v'), ('optics-photonics', 'optics-v')]:
            with self.subTest(software=software), patch('aros_extensions.research_software.public_release', return_value={
                    'tag_name': prefix + '1.2.3', 'assets': [{'name': 'package.zip', 'browser_download_url': 'https://github.com/example/download/package.zip'}]}):
                result = resolve({'software': software}, self.unavailable)
                self.assertEqual(result['version'], '1.2.3')
                self.assertIn('package.zip', result['assets'])

    def test_manually_added_source_migrates_without_losing_its_identity(self):
        self.store.db.execute("UPDATE extension_sources SET source_id='my-instruments',kind='repository',builtin=0,label='My instruments',"
                              "url='https://github.com/Cherish0925/AI4Instruments' WHERE source_id='iop-lab'")
        self.store.db.commit()
        migrated = ExtensionSources(self.store)
        with patch('aros_extensions.sources._fetch_json', side_effect=AssertionError('discovery is offline')):
            items = migrated.search(kind='plugin', source_id='my-instruments')['items']
        self.assertEqual(items[0]['name'], 'iop-lab')
        self.assertEqual(items[0]['source']['label'], 'My instruments')
        self.assertEqual(len([source for source in migrated.list()['sources'] if source['url'] == 'https://github.com/EnvFoundry/IOP']), 1)
        migrated.remove('my-instruments')
        self.assertNotIn('my-instruments', [source['source_id'] for source in ExtensionSources(self.store).list()['sources']])

    def test_adding_optics_repository_selects_complete_research_software(self):
        source = self.sources.add('https://github.com/Cherish0925/optics-photonics')['source']
        self.assertEqual(source['kind'], 'research_software')
        with patch('aros_extensions.sources._fetch_json', side_effect=AssertionError('discovery is offline')):
            item = self.sources.search(kind='plugin', source_id=source['source_id'])['items'][0]
        self.assertEqual(item['name'], 'optics-photonics')


if __name__ == '__main__':
    unittest.main()
