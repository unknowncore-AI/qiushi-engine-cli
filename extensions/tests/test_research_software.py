"""Default software discovery, release installation and upgrade ownership."""
import io
from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import tarfile
import tempfile
import unittest
from unittest.mock import patch
from urllib.parse import unquote, urlsplit

from aros_extensions import ExtensionStore, PackageConflict, PackageError
from aros_extensions.iop_deployment import bundled_windows_python, platform_name, prepare_runtime
from aros_extensions.release_packages import archive_root, release_asset
from aros_extensions.research_software import configuration_defaults, resolve, software_for_url
from aros_extensions.source_catalog import RepositoryCatalog
from aros_extensions.source_packages import package_info
from aros_extensions.source_repositories import RepositoryCache, SourceCacheMiss
from aros_extensions.sources import ExtensionSources


class ResearchSoftwareTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        (self.root / 'Research').mkdir()
        self.store = ExtensionStore(self.root / 'Research/System/state/extensions', working_root=self.root / 'Research')
        self.addCleanup(self.store.close)
        self.sources = ExtensionSources(self.store)

    def card(self, name='optics-photonics'):
        return next(item for item in self.sources.search(kind='plugin', source_id=name)['items'] if item['name'] == name)

    def release(self, version='0.3.0', software='optics'):
        filename = f'Optics-Photonics-{version}-ResearchOS.zip'
        return {'tag_name': f'{software}-v{version}', 'draft': False, 'prerelease': False,
                'assets': [{'name': filename, 'id': version, 'browser_download_url': f'https://example.test/{filename}'}]}

    def package(self, version='0.3.0'):
        root = self.root / ('upstream-' + version)
        (root / 'skills/research').mkdir(parents=True)
        (root / 'skills/research/SKILL.md').write_text('---\nname: research\ndescription: Optical research\n---\nRead the experiment.\n')
        (root / 'plugin.json').write_text(json.dumps({'name': 'optics-photonics', 'version': version,
            'skills': ['skills/research'], 'mcpServers': {'optics': {
                'command': '${RESEARCH_PYTHON}', 'args': ['${PACKAGE_ROOT}/server.py'], 'protocol_version': '2025-11-25'}}}))
        (root / 'server.py').write_text('# complete server distribution\n')
        (root / 'lib').mkdir()
        (root / 'lib/calculation.py').write_text('VALUE = 42\n')
        return root

    @contextmanager
    def published_package(self, root):
        def files(locator, paths, **kwargs):
            path = 'connect/agentic-research-os/plugin.json'
            return {'repository': locator['repository'], 'revision': 'c' * 40,
                    'files': {path: (root / 'plugin.json').read_bytes()} if path in paths else {}}
        with patch('aros_extensions.research_software.optics_root', return_value=root), patch(
                'aros_extensions.source_catalog.RepositoryCatalog.package', side_effect=lambda _: package_info(root)), patch(
                'aros_extensions.source_catalog.RepositoryCatalog.files', side_effect=files):
            yield

    def test_default_cards_are_offline_and_removal_is_persistent(self):
        with patch('aros_extensions.sources._fetch_json', side_effect=AssertionError('browse must be offline')):
            page = self.sources.search(kind='plugin')
        self.assertEqual([item['name'] for item in page['items']], ['seedenv', 'hss-research', 'iop-lab', 'optics-photonics'])
        for item in page['items']:
            summaries = item['environment']['presentation']
            self.assertTrue(item['description'].isascii())
            self.assertEqual(summaries['en'], {'summary': item['description']})
            self.assertFalse(summaries['zh-CN']['summary'].isascii())
        self.sources.remove('iop-lab')
        self.store.db.execute("UPDATE extension_sources SET kind='repository' WHERE source_id IN ('iop-lab','optics-photonics')")
        self.store.db.commit()
        migrated = ExtensionSources(self.store).list()['sources']
        self.assertNotIn('iop-lab', [source['source_id'] for source in migrated])
        self.assertEqual(next(source['kind'] for source in migrated if source['source_id'] == 'optics-photonics'), 'research_software')

    def test_iop_choices_match_input_schema_without_runtime_download(self):
        release = self.release('0.8.5', 'iop')
        release['assets'] = [{'name': 'IOP-Connect-0.8.5.zip',
                              'browser_download_url': 'https://example.test/IOP-Connect-0.8.5.zip'}]
        package = self.root / 'iop-connect'
        (package / 'connector').mkdir(parents=True)
        environment = {'presentation': {'en': {'summary': 'Connect instruments and retain observations.'}},
                       'resources': [{'kind': 'getting-started', 'package_path': 'skills/iop/SKILL.md'}]}
        (package / 'connector/environment.json').write_text(json.dumps(environment))
        selected = {'files': {'src/ai4instruments/iop/connector/environment.json': json.dumps(environment).encode()}}
        with patch.object(self.sources, '_cached_json', return_value=[release]), patch(
                'aros_extensions.source_catalog.RepositoryCatalog.files', return_value=selected), patch(
                'aros_extensions.research_software.archive_root', side_effect=AssertionError('no archive acquisition')), patch(
                'aros_extensions.iop_deployment.prepare_runtime', side_effect=AssertionError('inspection must not deploy')):
            detail = self.sources.inspect(entry_id=self.card('iop-lab')['entry_id'])
        self.assertEqual(detail['components'], ['mcp', 'skill'])
        self.assertEqual(detail['environment'], environment)
        self.assertEqual(detail['entry']['environment'], environment)
        for field in detail['requirements']:
            self.assertIn('secret', field)
        self.assertEqual(detail['requirements'][0]['choices'], ['local', 'existing', 'remote', 'ssh'])

    def test_cached_iop_inspection_keeps_files_and_database_unchanged(self):
        revision = 'c' * 40
        repository = 'https://github.com/EnvFoundry/IOP'
        catalogue = {'modules': [{'id': 'observations', 'components': ['python']}]}
        environment = {'resources': [{'kind': 'catalogue', 'repository_path': 'catalogue.json'}]}
        documents = {'src/ai4instruments/iop/connector/environment.json': json.dumps(environment),
                     'catalogue.json': json.dumps(catalogue)}
        release = {'tag_name': 'iop-v0.8.5', 'draft': False, 'prerelease': False,
                   'assets': [{'name': 'IOP-Connect-0.8.5.zip',
                               'browser_download_url': 'https://example.invalid/IOP-Connect-0.8.5.zip'}]}

        def metadata(url, **kwargs):
            if '/commits/' in url:
                return {'sha': revision}
            return {'tree': [{'path': path, 'type': 'blob'} for path in documents]}

        def raw(request, **kwargs):
            path = unquote(urlsplit(request.full_url).path).split('/', 4)[4]
            return io.BytesIO(documents[path].encode())

        with patch.object(self.sources, '_fetch_json', return_value=[release]), patch.object(
                self.sources.cache, '_json_url', side_effect=metadata), patch(
                'aros_extensions.source_catalog.urlopen', side_effect=raw):
            entry = self.sources.search(source_id='iop-lab', kind='plugin', refresh=True)['items'][0]
            RepositoryCatalog(self.sources.cache).files(
                {'repository': repository, 'ref': release['tag_name']}, ['catalogue.json'])

        def retained_files():
            return {path.relative_to(self.sources.cache.root): (
                path.stat().st_mode, path.stat().st_uid, path.stat().st_gid, path.stat().st_mtime_ns,
                path.read_bytes() if path.is_file() else None)
                for path in self.sources.cache.root.rglob('*')}

        files = retained_files()
        database = tuple(self.store.db.iterdump())
        readonly = ExtensionStore(self.store.root, working_root=self.store.working_root, read_only=True)
        self.addCleanup(readonly.close)
        cached = ExtensionSources(readonly, cache_only=True)
        with patch('aros_extensions.source_catalog.urlopen', side_effect=AssertionError('no network')), patch.object(
                cached.cache, '_json_url', side_effect=AssertionError('no network')):
            self.assertEqual(cached.search(source_id='iop-lab', kind='plugin')['items'][0], entry)
            detail = cached.inspect(entry_id=entry['entry_id'], include_catalogue=True)
        self.assertEqual(detail['catalogue'], catalogue)
        self.assertEqual(detail['environment'], environment)
        self.assertEqual(detail['entry']['entry_id'], entry['entry_id'])
        self.assertEqual(retained_files(), files)
        self.assertEqual(tuple(self.store.db.iterdump()), database)
        self.assertEqual(readonly.db.total_changes, 0)

        document = next(self.sources.cache.root.rglob('environment.json'))
        mode, contents = document.stat().st_mode, document.read_bytes()
        if os.name == 'posix' and os.geteuid() != 0:
            document.chmod(0)
            try:
                with self.assertRaises(PermissionError):
                    cached.inspect(entry_id=entry['entry_id'])
            finally:
                document.chmod(mode)
        document.write_text('{invalid')
        try:
            with self.assertRaises(json.JSONDecodeError):
                cached.inspect(entry_id=entry['entry_id'])
        finally:
            document.write_bytes(contents)

    def test_cache_miss_does_not_create_metadata_directories_or_tables(self):
        root = self.root / 'missing-cache'
        cache = RepositoryCache(root, cache_only=True)
        for reference in ('main', 'a' * 40):
            with self.subTest(reference=reference), self.assertRaises(SourceCacheMiss):
                RepositoryCatalog(cache).files(
                    {'repository': 'https://github.com/EnvFoundry/IOP', 'ref': reference}, ['plugin.json'])
        with self.assertRaises(SourceCacheMiss):
            archive_root(root, {'url': 'https://example.invalid/package.zip'}, cache_only=True)
        self.assertFalse(root.exists())
        empty = ExtensionStore(self.root / 'empty-store')
        self.addCleanup(empty.close)
        database = tuple(empty.db.iterdump())
        with self.assertRaises(SourceCacheMiss):
            ExtensionSources(empty, cache_only=True)
        self.assertEqual(tuple(empty.db.iterdump()), database)
        self.assertFalse((empty.root / '.sources').exists())

    def test_seedenv_inspection_reads_publisher_environment_and_keeps_it_offline(self):
        repository = self.root / 'seedenv-source'
        (repository / 'src/seedenv/data').mkdir(parents=True)
        (repository / 'pyproject.toml').write_text('[project]\nversion = "1.0.0"\n')
        environment = {'presentation': {'en': {'summary': 'Discover and prepare research software.'}},
                       'resources': [{'kind': 'getting-started', 'package_path': 'skills/seedenv/SKILL.md'}]}
        (repository / 'src/seedenv/data/environment.json').write_text(json.dumps(environment))
        selected = {'repository': 'https://github.com/EnvFoundry/SeedEnv', 'revision': 'published-revision',
                    'files': {path: (repository / path).read_bytes() for path in
                              ('pyproject.toml', 'src/seedenv/data/environment.json')}}
        with patch('aros_extensions.source_catalog.RepositoryCatalog.files', return_value=selected), patch.object(
                self.sources.cache, 'snapshot', side_effect=AssertionError('inspection must not acquire repository')):
            page = self.sources.search(kind='plugin', source_id='seedenv', environment=True)
            detail = self.sources.inspect(entry_id=page['items'][0]['entry_id'])
        self.assertNotIn('errors', page)
        self.assertEqual(detail['environment'], environment)
        self.assertEqual(detail['components'], ['mcp', 'skill'])
        with patch.object(self.sources.cache, 'snapshot', side_effect=AssertionError('browse stays offline')):
            retained = self.sources.search(kind='plugin', source_id='seedenv', environment=True)
        self.assertEqual(retained['items'][0]['environment'], environment)
        self.assertIsNone(self.store.current('plugin', 'seedenv'))

    def test_refresh_discovers_all_environment_metadata_without_acquiring_packages(self):
        root = self.package()
        with patch.object(self.sources, '_cached_json', return_value=[self.release()]), self.published_package(root):
            original = self.sources.inspect(entry_id=self.card()['entry_id'])['entry']
            installed = self.sources.install(original['entry_id'], 'keep-installed')
        original_selection = self.sources._entry(original['entry_id'])['_locator']
        retained = self.store.read('plugin', 'optics-photonics', 'lib/calculation.py', run_id='research')
        version, revision, reads = '1.2.0', 'a' * 40, []

        def documents(repository):
            environment = {'presentation': {'en': {'summary': repository + ' ' + version}}}
            files = {'pyproject.toml': '[project]\nversion = "' + version + '"\n'}
            manifest = json.dumps({'name': repository, 'version': version, 'environment': environment,
                                   'description': 'Published ' + repository, 'skills': ['skills/research'],
                                   'mcpServers': {'research': {'command': '${RESEARCH_PYTHON}', 'args': ['${PACKAGE_ROOT}/server.py']}}})
            paths = {'SeedEnv': ('src/seedenv/data/environment.json', json.dumps(environment)),
                     'HSS': ('plugin.json', manifest),
                     'IOP': ('src/ai4instruments/iop/connector/environment.json', json.dumps(environment)),
                     'Optics-Photonics-AI-Lab': ('connect/agentic-research-os/plugin.json', manifest)}
            path, value = paths[repository]
            return {**files, path: value, str(Path(path).parent / 'skills/research/SKILL.md'): 'Research method'}

        def metadata(url, **kwargs):
            if '/commits/' in url:
                return {'sha': revision}
            repository = urlsplit(url).path.split('/')[3]
            self.assertIn('/git/trees/', url)
            return {'tree': [{'path': path, 'type': 'blob'} for path in documents(repository)], 'truncated': False}

        def raw(request, **kwargs):
            _, _, repository, selected, path = unquote(urlsplit(request.full_url).path).split('/', 4)
            self.assertEqual(selected, revision)
            reads.append((repository, path))
            return io.BytesIO(documents(repository)[path].encode())

        def releases(url, **kwargs):
            release = self.release(version, 'iop' if '/IOP/' in url else 'optics')
            if '/IOP/' in url:
                release['assets'] = [{'name': f'IOP-Connect-{version}.zip', 'browser_download_url': 'https://example.test/iop.zip'}]
            return [release]

        with patch.object(self.sources.cache, '_json_url', side_effect=metadata), patch(
                'aros_extensions.source_catalog.urlopen', side_effect=raw), patch.object(
                self.sources, '_cached_json', side_effect=releases), patch.object(
                self.sources.cache, 'snapshot', side_effect=AssertionError('listing must not acquire a repository')), patch(
                'aros_extensions.research_software.archive_root', side_effect=AssertionError('listing must not acquire an archive')):
            first = self.sources.search(kind='plugin', environment=True, refresh=True)
            self.assertNotIn('errors', first)
            first_items = [item for item in first['items'] if item['source']['url'] != 'aros://installed']
            self.assertEqual(len(first_items), 4)
            self.assertEqual({item['version'] for item in first_items}, {'1.2.0'})
            self.assertEqual([item['installed']['base_revision'] for item in first['items']
                              if item['source']['url'] == 'aros://installed'], [installed['revision']])
            self.assertTrue(all(item['environment']['presentation']['en']['summary'].endswith('1.2.0')
                                for item in first_items))
            self.assertEqual(len(reads), 6)
            with patch.object(self.sources, '_cached_json', side_effect=AssertionError('selected details must not resolve latest')):
                details = [self.sources.inspect(entry_id=item['entry_id']) for item in first_items]
            self.assertEqual([detail['entry']['entry_id'] for detail in details], [item['entry_id'] for item in first_items])
            self.assertTrue(all(detail['components'] == ['mcp', 'skill'] for detail in details))
            self.assertTrue(all(detail['environment'] == item['environment'] for detail, item in zip(details, first_items)))
            self.assertEqual(len(reads), 6)
            reads.clear()
            version, revision = '1.3.0', 'b' * 40
            refreshed = self.sources.search(kind='plugin', environment=True, refresh=True)
            self.assertNotIn('errors', refreshed)
            refreshed_items = [item for item in refreshed['items'] if item['source']['url'] != 'aros://installed']
            self.assertEqual({item['version'] for item in refreshed_items}, {'1.3.0'})
            self.assertEqual(len(reads), 6)
            self.assertTrue(all(before['entry_id'] != after['entry_id']
                                for before, after in zip(first_items, refreshed_items)))
            with patch.object(self.sources, '_cached_json', side_effect=AssertionError('older selection must stay pinned')):
                previous = [self.sources.inspect(entry_id=item['entry_id']) for item in first_items]
            self.assertEqual([detail['entry']['version'] for detail in previous], ['1.2.0'] * 4)
            self.assertEqual(len(reads), 6)
            self.assertEqual(self.sources.search(kind='plugin', environment=True)['items'], refreshed['items'])
        with patch.object(self.sources.cache, '_json_url', side_effect=OSError('publisher unavailable')), patch.object(
                self.sources, '_cached_json', side_effect=OSError('publisher unavailable')), patch.object(
                self.sources.cache, 'snapshot', side_effect=AssertionError('no acquisition fallback')):
            offline = self.sources.search(kind='plugin', environment=True)
            unavailable = self.sources.search(kind='plugin', environment=True, refresh=True)
        self.assertEqual(offline['items'], refreshed['items'])
        self.assertEqual(unavailable['items'], refreshed['items'])
        self.assertEqual(len(unavailable['errors']), 4)
        self.assertEqual(self.store.current('plugin', 'optics-photonics'), installed)
        self.assertEqual(self.sources._entry(original['entry_id'])['_locator'], original_selection)
        self.assertEqual(self.store.read('plugin', 'optics-photonics', 'lib/calculation.py', run_id='research'), retained)

    def test_refreshed_publisher_description_survives_offline_browsing(self):
        root = self.package()
        path = root / 'plugin.json'
        manifest = json.loads(path.read_text())
        manifest.update(display_name='Optics from publisher', description='Published description',
                        environment={'presentation': {'zh-CN': {'summary': '来自仓库的介绍'}}})
        path.write_text(json.dumps(manifest))
        with patch.object(self.sources, '_cached_json', return_value=[self.release()]), self.published_package(root):
            detail = self.sources.inspect(entry_id=self.card()['entry_id'])
        with patch('aros_extensions.sources._fetch_json', side_effect=AssertionError('browse stays offline')):
            card = self.card()
        self.assertEqual(card['environment'], detail['environment'])
        self.assertEqual(card['display_name'], 'Optics from publisher')
        self.assertEqual(card['description'], 'Published description')

    def test_default_description_stays_localized_after_installation(self):
        root = self.package()
        with patch.object(self.sources, '_cached_json', return_value=[self.release()]), self.published_package(root):
            entry = self.sources.inspect(entry_id=self.card()['entry_id'])['entry']
            receipt = self.sources.install(entry['entry_id'], 'install-localized')
        manifest = json.loads((self.store.working_root / receipt['path'] / 'plugin.json').read_text())
        with patch('aros_extensions.sources._fetch_json', side_effect=AssertionError('browse stays offline')):
            installed = self.card()['installed']
        self.assertTrue(manifest['description'].isascii())
        summaries = installed['environment']['presentation']
        self.assertEqual(summaries['en']['summary'], manifest['description'])
        self.assertEqual(summaries['zh-CN']['summary'], manifest['descriptions']['zh-CN'])

    def test_latest_release_uses_numeric_version_not_api_order(self):
        releases = [self.release('0.9.0', 'iop'), self.release('0.10.0', 'iop'),
                    {**self.release('0.11.0', 'iop'), 'prerelease': True},
                    {**self.release('0.12.0', 'iop'), 'draft': True}]
        selected = resolve({'type': 'research_software', 'software': 'iop-lab'}, lambda _: releases)
        self.assertEqual(selected['version'], '0.10.0')
        self.assertEqual(resolve(selected, lambda _: self.fail('a selected version must stay fixed')), selected)

    def test_publisher_rename_keeps_subscriptions_and_explicit_removal(self):
        self.store.db.execute("UPDATE extension_sources SET url=?,kind='repository',label='My instruments',enabled=0 WHERE source_id='iop-lab'",
                              ('https://github.com/Cherish0925/AI4Instruments',))
        self.store.db.execute("UPDATE extension_sources SET url=?,kind='repository' WHERE source_id='optics-photonics'",
                              ('https://github.com/Cherish0925/optics-photonics/tree/main/connect/agentic-research-os',))
        self.store.db.commit()
        sources = ExtensionSources(self.store)
        self.assertNotIn('iop-lab', [item['source_id'] for item in sources.list()['sources']])
        added = sources.add('https://github.com/Cherish0925/IOP')['source']
        self.assertEqual((added['source_id'], added['label']), ('iop-lab', 'My instruments'))
        self.assertEqual(sources.add('https://github.com/Cherish0925/AI4Instruments')['source']['source_id'], 'iop-lab')
        page = sources.search(kind='plugin', environment=True)
        self.assertEqual([item['name'] for item in page['items']], ['seedenv', 'hss-research', 'iop-lab', 'optics-photonics'])
        self.assertEqual([item['url'] for item in page['items']], [
            'https://github.com/EnvFoundry/SeedEnv', 'https://github.com/EnvFoundry/HSS', 'https://github.com/EnvFoundry/IOP',
            'https://github.com/EnvFoundry/Optics-Photonics-AI-Lab'])
        for url in ('https://github.com/Cherish0925/optics-photonics',
                    'https://github.com/Cherish0925/Optics-Photonics-AI-Lab.git'):
            self.assertEqual(software_for_url(url), 'optics-photonics')

    def test_user_legacy_source_migrates_without_losing_subscription_identity(self):
        self.store.db.execute("DELETE FROM extension_sources WHERE source_id='iop-lab'")
        self.store.db.execute("INSERT INTO extension_sources(source_id,url,label,kind,enabled,builtin) VALUES(?,?,?,?,0,0)",
                              ('my-instruments', 'https://github.com/Cherish0925/AI4Instruments', 'My laboratory', 'repository'))
        self.store.db.commit()
        sources = ExtensionSources(self.store)
        row = self.store.db.execute("SELECT * FROM extension_sources WHERE source_id='my-instruments'").fetchone()
        self.assertEqual((row['url'], row['kind'], row['enabled']),
                         ('https://github.com/EnvFoundry/IOP', 'research_software', 0))
        self.assertNotIn('my-instruments', [item['source_id'] for item in sources.list()['sources']])
        source = sources.add('https://github.com/Cherish0925/AI4Instruments')['source']
        self.assertEqual((source['source_id'], source['label'], source['url']),
                         ('my-instruments', 'My laboratory', 'https://github.com/EnvFoundry/IOP'))
        card = sources.search(source_id='my-instruments', kind='plugin')['items'][0]
        self.assertEqual(card['source'], {key: source[key] for key in ('source_id', 'label', 'url')})
        with patch.object(sources, '_cached_json', return_value=[self.release('0.10.0', 'iop')]) as fetch:
            sources.inspect(entry_id=card['entry_id'])
        self.assertEqual(fetch.call_args.args[0], 'https://api.github.com/repos/EnvFoundry/IOP/releases?per_page=30')

    def test_duplicate_legacy_subscription_has_only_canonical_public_links(self):
        self.store.db.execute("INSERT INTO extension_sources(source_id,url,label,kind,enabled,builtin) VALUES(?,?,?,?,1,0)",
                              ('my-instruments', 'https://github.com/Cherish0925/AI4Instruments', 'My laboratory', 'repository'))
        self.store.db.commit()
        sources = ExtensionSources(self.store)
        source = next(item for item in sources.list()['sources'] if item['source_id'] == 'my-instruments')
        self.assertEqual((source['url'], source['label'], source['kind']),
                         ('https://github.com/EnvFoundry/IOP', 'My laboratory', 'research_software'))
        card = sources.search(source_id='my-instruments', kind='plugin')['items'][0]
        self.assertEqual(card['source']['url'], 'https://github.com/EnvFoundry/IOP')
        self.assertEqual(card['homepage'], 'https://github.com/EnvFoundry/IOP')

    def test_legacy_automatic_labels_migrate_in_subscriptions_and_saved_entries(self):
        old_url = 'https://github.com/Cherish0925/AI4Instruments'
        for label in ('Cherish0925/AI4Instruments', old_url, 'IOP Runtime'):
            with self.subTest(label=label):
                self.store.db.execute("UPDATE extension_sources SET url=?,label=?,kind='repository' WHERE source_id='iop-lab'",
                                      (old_url, label))
                self.store.db.commit()
                old = self.sources._remember({'source_id': 'iop-lab', 'label': label, 'url': old_url},
                                             {'name': 'iop-lab', 'kind': 'plugin', 'url': old_url},
                                             {'type': 'research_software', 'software': 'iop-lab'})
                sources = ExtensionSources(self.store)
                source = next(item for item in sources.list()['sources'] if item['source_id'] == 'iop-lab')
                self.assertEqual((source['label'], source['url']), ('IOP', 'https://github.com/EnvFoundry/IOP'))
                self.assertEqual(sources._view(old)['source']['label'], 'IOP')

    def test_environment_card_does_not_associate_a_skill_from_the_same_repository(self):
        source = {'source_id': 'iop-lab', 'label': 'IOP', 'url': 'https://github.com/Cherish0925/AI4Instruments'}
        skill = self.root / 'instrument-method'
        skill.mkdir()
        (skill / 'SKILL.md').write_text('---\nname: instrument-method\n---\nRead the instrument.\n')
        entry = self.sources._remember(source, {'kind': 'skill', 'name': 'instrument-method'},
                                       {'type': 'repository', 'repository': source['url'], 'ref': 'old', 'path': 'skills/instrument-method'})
        receipt = self.store.install(skill, kind='skill', name='instrument-method', operation_id='old-skill',
                                     source_identity='external:' + entry['entry_id'])
        self.assertNotIn('installed', self.card('iop-lab'))
        self.assertIsNone(self.sources._installed_software(receipt))
        with patch.object(self.sources, '_cached_json', return_value=[self.release('0.10.0', 'iop')]):
            detail = self.sources.inspect(entry_id=self.card('iop-lab')['entry_id'])
        self.assertNotIn('installed', detail['entry'])
        self.assertEqual(detail['requirements'][0]['default'], 'local')
        plugin = self.root / 'legacy-plugin'
        plugin.mkdir()
        (plugin / 'plugin.json').write_text('{"name":"my-lab","mcpServers":{"lab":{"command":"iop","args":["mcp"]}}}')
        selected = self.sources._remember(source, {'kind': 'plugin', 'name': 'my-lab'},
                                          {'type': 'repository', 'repository': source['url'], 'ref': 'old', 'path': 'connect'})
        actual = self.store.install(plugin, kind='plugin', name='my-lab', operation_id='old-plugin',
                                    source_identity='external:' + selected['entry_id'])
        card = self.card('iop-lab')
        self.assertEqual((card['installed']['ref']['kind'], card['installed']['ref']['name'], card['installed']['base_revision']),
                         ('plugin', 'my-lab', actual['revision']))
        self.assertEqual(card['source']['url'], 'https://github.com/EnvFoundry/IOP')

    def test_official_manifest_import_updates_with_its_actual_installation(self):
        root = self.package()
        authored = (root / 'plugin.json').read_bytes()
        first = self.store.install(root, kind='plugin', name='optics-photonics', operation_id='import-official')
        self.assertEqual(first['path'], 'System/env/optics-photonics')
        self.assertEqual((root / 'plugin.json').read_bytes(), authored)
        self.assertEqual(self.card()['installed']['ref']['name'], 'optics-photonics')
        data = self.store.working_root / 'System/state/optics-photonics/optics-photonics/result.csv'
        data.parent.mkdir(parents=True)
        data.write_text('value\n42\n')
        installed = self.sources.search(kind='plugin', source_id='installed', query='optics-photonics')['items'][0]
        newer = self.package('0.5.1')
        with patch.object(self.sources, '_cached_json', return_value=[self.release('0.5.1')]), self.published_package(newer):
            selected = self.sources.inspect(entry_id=installed['entry_id'])['entry']
            self.assertEqual(selected['installed']['base_revision'], first['revision'])
            cached = {**self.sources._entry(selected['entry_id']), 'installed': selected['installed']}
            updated = self.sources.install(selected['entry_id'], 'update-official', name='optics-photonics',
                                           expected_revision=first['revision'])
            with self.assertRaisesRegex(PackageConflict, 'expected_revision'):
                self.sources.install(selected['entry_id'], 'stale-update', name='optics-photonics', expected_revision=first['revision'])
        self.assertEqual(self.sources._view(cached)['installed']['base_revision'], updated['revision'])
        self.assertEqual(self.card()['installed']['base_revision'], updated['revision'])
        self.assertEqual(data.read_text(), 'value\n42\n')
        self.store.uninstall(kind='plugin', name='optics-photonics', operation_id='remove-official', expected_revision=updated['revision'])
        self.assertNotIn('installed', self.sources._view(cached))
        self.assertNotIn('installed', self.card())
        self.assertEqual(data.read_text(), 'value\n42\n')

    def test_imported_environment_updates_in_place_and_keeps_its_data_home(self):
        root = self.package()
        manifest = json.loads((root / 'plugin.json').read_text())
        manifest['homepage'] = 'https://github.com/Cherish0925/optics-photonics'
        manifest['mcpServers']['optics']['env'] = {'OPTICS_HOME': '${WORKSPACE_ROOT}/my-laboratory'}
        (root / 'plugin.json').write_text(json.dumps(manifest))
        other = self.store.install(root, kind='plugin', name='optics-photonics', operation_id='another-lab')
        manifest['name'] = 'my-optics'
        (root / 'plugin.json').write_text(json.dumps(manifest))
        first = self.store.install(root, kind='plugin', name='my-optics', operation_id='import')
        data = self.store.working_root / 'my-laboratory/result.csv'
        data.parent.mkdir()
        data.write_text('value\n42\n')
        self.assertEqual(self.card()['installed']['ref']['name'], 'optics-photonics')
        installed = self.sources.search(kind='plugin', source_id='installed', query='my-optics')['items'][0]
        newer = self.package('0.5.1')
        with patch.object(self.sources, '_cached_json', return_value=[self.release('0.5.1')]), self.published_package(newer):
            selected = self.sources.inspect(entry_id=installed['entry_id'])['entry']
            self.assertEqual(selected['version'], '0.5.1')
            self.assertEqual(selected['installed']['ref']['name'], 'my-optics')
            self.assertEqual(selected['installed']['base_revision'], first['revision'])
            result = self.sources.install(selected['entry_id'], 'update', name=selected['installed']['ref']['name'],
                                          expected_revision=selected['installed']['base_revision'])
        updated = json.loads((self.store.working_root / result['path'] / 'plugin.json').read_text())
        self.assertEqual(updated['mcpServers']['optics']['env']['OPTICS_HOME'], '${WORKSPACE_ROOT}/my-laboratory')
        self.assertEqual(updated['homepage'], 'https://github.com/EnvFoundry/Optics-Photonics-AI-Lab')
        self.assertEqual(data.read_text(), 'value\n42\n')
        self.assertEqual(self.store.current('plugin', 'optics-photonics'), other)

    def test_inspecting_latest_rechecks_release_without_changing_prior_selection(self):
        card = self.card()
        root = self.package()
        with patch('aros_extensions.sources._fetch_json', side_effect=[[self.release()], [self.release('0.5.1')]]) as fetch, self.published_package(root):
            earlier = self.sources.inspect(entry_id=card['entry_id'])['entry']
            latest = self.sources.inspect(entry_id=card['entry_id'])['entry']
        self.assertEqual((earlier['version'], latest['version']), ('0.3.0', '0.5.1'))
        self.assertEqual(fetch.call_count, 2)
        self.assertTrue(all('/EnvFoundry/Optics-Photonics-AI-Lab/releases?' in call.args[0] for call in fetch.call_args_list))
        self.assertEqual(self.sources._resolve_remote(self.sources._entry(earlier['entry_id']))['version'], '0.3.0')

    def test_publisher_metadata_survives_installation_and_offline_catalogue_reopen(self):
        source = self.package()
        manifest = json.loads((source / 'plugin.json').read_text())
        manifest.update(display_name='Wave simulation laboratory', description='Explore wave propagation and compare measurements.',
                        environment={'resources': [{'kind': 'method', 'title': 'Simulation methods',
                            'path': '${PACKAGE_ROOT}/skills/research/SKILL.md'}]})
        (source / 'plugin.json').write_text(json.dumps(manifest))
        with patch.object(self.sources, '_cached_json', return_value=[self.release()]), self.published_package(source):
            selected = self.sources.inspect(entry_id=self.card()['entry_id'])['entry']
            self.assertEqual(selected['display_name'], manifest['display_name'])
            self.assertEqual(selected['description'], manifest['description'])
            receipt = self.sources.install(selected['entry_id'], 'install-publisher', name='my-lab')
        installed = json.loads((self.store.working_root / receipt['path'] / 'plugin.json').read_text())
        self.assertEqual(installed['display_name'], manifest['display_name'])
        self.assertEqual(installed['description'], manifest['description'])
        with patch('aros_extensions.sources._fetch_json', side_effect=AssertionError('offline discovery')):
            sources = ExtensionSources(self.store)
            card = sources.search(kind='plugin', source_id='optics-photonics')['items'][0]
            all_kinds = sources.search(source_id='optics-photonics')['items'][0]
        self.assertEqual(all_kinds, card)
        self.assertEqual(card['entry_id'], selected['entry_id'])
        self.assertEqual(card['display_name'], manifest['display_name'])
        self.assertEqual(card['description'], manifest['description'])
        self.assertEqual(card['installed']['ref']['name'], 'my-lab')
        self.assertEqual(card['installed']['environment']['resources'][0]['path'],
                         'workspace:///System/env/my-lab/skills/research/SKILL.md')

    def test_catalogue_refresh_keeps_publisher_metadata_and_installed_version(self):
        root = self.package()
        manifest = json.loads((root / 'plugin.json').read_text())
        manifest.update(display_name='Wave laboratory', description='Compute propagation and compare measurements.')
        (root / 'plugin.json').write_text(json.dumps(manifest))
        with patch('aros_extensions.sources._fetch_json', return_value=[self.release()]), self.published_package(root):
            selected = self.sources.inspect(entry_id=self.card()['entry_id'])['entry']
            receipt = self.sources.install(selected['entry_id'], 'install-original')
        manifest.update(description='Compare measured and simulated propagation.')
        (root / 'plugin.json').write_text(json.dumps(manifest))
        with patch('aros_extensions.sources._fetch_json', return_value=[self.release('0.5.1')]), self.published_package(root):
            refreshed = self.sources.search(kind='plugin', source_id='optics-photonics', refresh=True)['items'][0]
        self.assertEqual(refreshed['version'], '0.5.1')
        self.assertEqual(refreshed['description'], manifest['description'])
        self.assertEqual(refreshed['display_name'], manifest['display_name'])
        self.assertEqual(refreshed['installed']['base_revision'], receipt['revision'])
        self.assertEqual(self.sources._entry(selected['entry_id'])['version'], '0.3.0')
        with patch('aros_extensions.sources._fetch_json', side_effect=PackageError('Publisher unavailable')):
            failed = self.sources.search(kind='plugin', source_id='optics-photonics', refresh=True)
        self.assertEqual(failed['items'], [refreshed])
        self.assertEqual(len(failed['errors']), 1)
        self.assertEqual(self.sources.search(source_id='optics-photonics')['items'], [refreshed])

    def test_iop_update_retains_the_existing_ssh_laboratory(self):
        root = self.root / 'iop'
        root.mkdir()
        (root / 'plugin.json').write_text('{"name":"my-lab"}')
        profile = {'mode': 'ssh', 'host': 'research@lab', 'remote_iop': '/opt/iop/bin/iop', 'home': '/data/laboratory'}
        (root / 'connection.json').write_text(json.dumps(profile))
        receipt = self.store.install(root, kind='plugin', name='my-lab', operation_id='existing-lab')
        defaults = configuration_defaults(self.store, {'software': 'iop-lab'}, self.store._view(receipt, None))
        self.assertEqual(defaults, {'deployment': 'ssh', 'ssh_host': 'research@lab',
                                   'remote_iop': '/opt/iop/bin/iop', 'lab_home': '/data/laboratory'})

    def test_release_install_full_tree_and_new_version_keeps_installed_identity(self):
        root = self.package()
        card = self.card()
        with patch.object(self.sources, '_cached_json', return_value=[self.release()]), self.published_package(root):
            selected = self.sources.inspect(entry_id=card['entry_id'])['entry']
            installed = self.sources.install(selected['entry_id'], 'install', name='my-optics')
        target = self.store.working_root / installed['path']
        self.assertTrue((target / 'lib/calculation.py').is_file())
        self.assertTrue((target / 'skills/research/SKILL.md').is_file())
        manifest = json.loads((target / 'plugin.json').read_text())
        self.assertEqual(manifest['mcpServers']['optics']['env']['OPTICS_HOME'], '${WORKSPACE_ROOT}/System/state/optics-photonics/my-optics')
        self.assertEqual(manifest['mcpServers']['optics']['env']['PYTHONUTF8'], '1')
        self.assertEqual(manifest['mcpServers']['optics']['env']['PYTHONIOENCODING'], 'utf-8')
        self.assertEqual(manifest['environment']['resources'], [
            {'kind': 'data', 'path': 'workspace:///System/state/optics-photonics/my-optics'}])
        self.assertEqual(self.card()['installed']['ref']['name'], 'my-optics')
        updated_root = self.package('0.4.0')
        with patch.object(self.sources, '_cached_json', return_value=[self.release('0.4.0')]), self.published_package(updated_root):
            update = self.sources.inspect(entry_id=card['entry_id'])['entry']
            self.assertEqual(update['version'], '0.4.0')
            self.assertEqual(update['installed']['base_revision'], installed['revision'])
            # A previous inspection still selects its exact release.
            self.assertEqual(self.sources._resolve_remote(self.sources._entry(selected['entry_id']))['version'], '0.3.0')
            self.sources.install(update['entry_id'], 'upgrade', name='my-optics', expected_revision=installed['revision'])
        self.assertEqual(self.sources.install(selected['entry_id'], 'install', name='my-optics'), installed)

    def test_edited_package_stops_before_native_deployment(self):
        root = self.package()
        with patch.object(self.sources, '_cached_json', return_value=[self.release()]), self.published_package(root):
            selected = self.sources.inspect(entry_id=self.card()['entry_id'])['entry']
            receipt = self.sources.install(selected['entry_id'], 'install')
        (self.store.working_root / receipt['path'] / 'server.py').write_text('# user edit\n')
        with patch('aros_extensions.research_software.install', side_effect=AssertionError('must not deploy')):
            with self.assertRaisesRegex(PackageConflict, 'user changes'):
                self.sources.install(selected['entry_id'], 'update', expected_revision=receipt['revision'])

    def test_release_archive_link_reaches_existing_installer(self):
        root = self.package()
        release = self.release()
        asset = release['assets'][0]
        url = 'https://github.com/example/optics/releases/download/optics-v0.3.0/' + asset['name']
        with patch.object(self.sources, '_cached_json', return_value=release), patch(
                'aros_extensions.release_packages.archive_root', return_value=root):
            detail = self.sources.inspect(url=url)
            self.assertEqual(detail['components'], ['mcp', 'skill'])
            receipt = self.sources.install(detail['entry']['entry_id'], 'archive-install')
        self.assertEqual(receipt['path'], 'System/env/optics-photonics')
        self.assertTrue((self.store.working_root / receipt['path'] / 'lib/calculation.py').is_file())

    def test_known_environment_release_uses_source_identity_without_adding_a_declaration(self):
        root = self.package()
        original = (root / 'plugin.json').read_bytes()
        release = self.release()
        url = ('https://github.com/Cherish0925/Optics-Photonics-AI-Lab/releases/download/optics-v0.3.0/'
               + release['assets'][0]['name'])
        with patch.object(self.sources, '_cached_json', return_value=release), patch(
                'aros_extensions.release_packages.archive_root', return_value=root):
            detail = self.sources.inspect(url=url)
            receipt = self.sources.install(detail['entry']['entry_id'], 'environment-archive')
        self.assertEqual(receipt['path'], 'System/env/optics-photonics')
        self.assertNotIn('environment', json.loads((self.store.working_root / receipt['path'] / 'plugin.json').read_text()))
        self.assertEqual((root / 'plugin.json').read_bytes(), original)

    def test_github_latest_asset_is_resolved_to_exact_release(self):
        release = self.release()
        filename = release['assets'][0]['name']
        calls = []
        def fetch(url):
            calls.append(url)
            return release
        result = release_asset('https://github.com/example/optics/releases/latest/download/' + filename, fetch)
        self.assertEqual(calls, ['https://api.github.com/repos/example/optics/releases/latest'])
        self.assertEqual(result['asset_id'], '0.3.0')
        self.assertEqual(result['url'], release['assets'][0]['browser_download_url'])

    def test_interrupted_archive_download_is_retryable(self):
        locator = {'url': 'https://example.test/package.zip', 'asset_id': 1}
        def interrupted(url, destination, **kwargs):
            destination.mkdir()
            (destination / 'partial').write_text('partial')
            raise OSError('connection lost')
        with patch('aros_extensions.release_packages.fetch_archive', side_effect=interrupted):
            with self.assertRaises(OSError):
                archive_root(self.root / 'cache', locator)
        root = self.package()
        with patch('aros_extensions.release_packages.fetch_archive', side_effect=lambda url, destination, **kw: shutil.copytree(root, destination)):
            result = archive_root(self.root / 'cache', locator)
        self.assertTrue((result / 'plugin.json').is_file())
        self.assertFalse((result / 'partial').exists())

    def test_platform_selection(self):
        for system, target in [('Windows', 'windows'), ('Darwin', 'macos'), ('Linux', 'linux')]:
            for machine, arch in [('AMD64', 'x86_64'), ('arm64', 'arm64')]:
                with self.subTest(system=system, machine=machine), patch('platform.system', return_value=system), patch('platform.machine', return_value=machine):
                    self.assertEqual(platform_name(), f'{target}-{arch}')

    def test_managed_runtime_is_reused_without_reinstalling(self):
        source = self.root / 'runtime-source'
        source.mkdir()
        asset = {'url': 'https://example.test/iop.zip', 'asset_id': 1}
        locator = {'version': '0.8.5', 'assets': {'IOP-0.8.5-linux-x86_64.zip': asset}}
        def installed(argv, *, env, log):
            python = Path(env['IOP_INSTALL_DIR']) / 'venv/bin/python'
            python.parent.mkdir(parents=True)
            python.touch()
        with patch('aros_extensions.iop_deployment.platform_name', return_value='linux-x86_64'), patch(
                'aros_extensions.iop_deployment.archive_root', return_value=source), patch(
                'aros_extensions.iop_deployment._command', side_effect=installed) as command:
            first = prepare_runtime(self.store, locator)
            second = prepare_runtime(self.store, locator)
            public_locator = {'version': '0.8.5', 'assets': {'IOP-0.8.5-linux-x86_64.zip': {'url': asset['url']}}}
            from_public_link = prepare_runtime(self.store, public_locator)
        self.assertEqual(first, second)
        self.assertEqual(first, from_public_link)
        self.assertEqual(command.call_count, 1)

    def test_installed_source_updates_from_release_and_uninstall_retains_research(self):
        root = self.package()
        with patch.object(self.sources, '_cached_json', return_value=[self.release()]), self.published_package(root):
            selected = self.sources.inspect(entry_id=self.card()['entry_id'])['entry']
            first = self.sources.install(selected['entry_id'], 'first', name='my-optics')
        installed = self.sources.search(kind='plugin', source_id='installed', query='my-optics')['items'][0]
        newer = self.package('0.4.0')
        with patch.object(self.sources, '_cached_json', return_value=[self.release('0.4.0')]), self.published_package(newer):
            detail = self.sources.inspect(entry_id=installed['entry_id'])
            self.assertEqual(detail['entry']['version'], '0.4.0')
            self.assertEqual(detail['entry']['installed']['ref']['name'], 'my-optics')
            receipt = self.sources.install(detail['entry']['entry_id'], 'update', name='my-optics', expected_revision=first['revision'])
        self.assertEqual(self.store.discover(kind='plugin')['items'][0]['display_name'], 'Optics-Photonics-AI-Lab')
        data = self.store.working_root / 'System/state/optics-photonics/my-optics/result.txt'
        data.parent.mkdir(parents=True)
        data.write_text('research result')
        removed = self.store.uninstall(kind='plugin', name='my-optics', operation_id='remove', expected_revision=receipt['revision'])
        self.assertTrue((self.store.root / removed['preserved_working_copy'] / 'plugin.json').is_file())
        self.assertEqual(data.read_text(), 'research result')
        self.assertIsNone(self.card().get('installed'))

    def test_iop_inspection_exposes_only_selected_deployment_inputs(self):
        with patch.object(self.sources, '_cached_json', return_value=[self.release('0.8.5', 'iop')]):
            entry = self.card('iop-lab')['entry_id']
            for mode, names in [('local', ['deployment', 'lab_home']), ('existing', ['deployment', 'iop_python', 'lab_home']),
                                ('remote', ['deployment', 'endpoint', 'IOP_TOKEN', 'iop_python']),
                                ('ssh', ['deployment', 'ssh_host', 'remote_iop', 'lab_home'])]:
                detail = self.sources.inspect(entry_id=entry, connection=mode)
                self.assertEqual([field['name'] for field in detail['requirements']], names)
                self.assertEqual(detail['requirements'][0]['default'], mode)
                if mode == 'remote':
                    token = next(field for field in detail['requirements'] if field['name'] == 'IOP_TOKEN')
                    self.assertTrue(token['secret'])
                    self.assertTrue(token['required'])

    def test_bundled_windows_python_is_owned_by_iop_under_unicode_paths(self):
        source = self.root / '发行包 source'
        (source / 'runtime').mkdir(parents=True)
        packaged = self.root / 'python'
        packaged.mkdir()
        (packaged / 'python.exe').write_bytes(b'IOP bundled Python')
        with tarfile.open(source / 'runtime/python.tar.gz', 'w:gz') as archive:
            archive.add(packaged, arcname='python')
        prefix = self.root / '研究 laboratory/System/software/iop/0.8.5-windows-x86_64'
        python = bundled_windows_python(source, prefix)
        self.assertTrue(python.is_relative_to(prefix))
        self.assertEqual(python.read_bytes(), b'IOP bundled Python')
        (python.parent / 'retained.txt').write_text('owned by this IOP version')
        self.assertEqual(bundled_windows_python(source, prefix), python)
        self.assertEqual((python.parent / 'retained.txt').read_text(), 'owned by this IOP version')

    def test_failed_runtime_install_replaces_partial_venv_and_retains_laboratory(self):
        source = self.root / 'runtime-source'
        source.mkdir()
        locator = {'version': '0.8.5', 'assets': {'IOP-0.8.5-linux-x86_64.zip': {'url': 'https://example.test/iop.zip'}}}
        lab = self.store.working_root / 'System/state/iop/result.txt'
        lab.parent.mkdir(parents=True)
        lab.write_text('research data')
        attempts = []
        def install(argv, *, env, log):
            python = Path(env['IOP_INSTALL_DIR']) / 'venv/bin/python'
            self.assertFalse(python.exists(), 'the publisher must not upgrade a partial venv')
            python.parent.mkdir(parents=True)
            python.touch()
            attempts.append(True)
            if len(attempts) == 1:
                raise PackageError('pip failed before IOP was installed')
        with patch('aros_extensions.iop_deployment.platform_name', return_value='linux-x86_64'), patch(
                'aros_extensions.iop_deployment.archive_root', return_value=source), patch(
                'aros_extensions.iop_deployment._command', side_effect=install):
            with self.assertRaisesRegex(PackageError, 'pip failed'):
                prepare_runtime(self.store, locator)
            self.assertTrue(prepare_runtime(self.store, locator).is_file())
        self.assertEqual(lab.read_text(), 'research data')

    @unittest.skipUnless(os.name == 'nt', 'requires Windows PowerShell')
    def test_windows_verbatim_workspace_retries_installer_with_readable_unicode_output(self):
        root = self.root / 'Research 空格 laboratory'
        root.mkdir()
        canonical = Path('\\\\?\\' + str(root).removeprefix('\\\\?\\'))
        store = ExtensionStore(canonical / 'System/state/extensions', working_root=canonical)
        self.addCleanup(store.close)
        source = canonical / 'installer 空格'
        source.mkdir()
        (source / 'install.ps1').write_text('''$ErrorActionPreference = 'Stop'
$InstallDir = $env:IOP_INSTALL_DIR
$PreviousPython = Join-Path $InstallDir 'venv\\Scripts\\python.exe'
$Attempt = Join-Path $InstallDir 'attempt.txt'
if (-not (Test-Path $Attempt)) {
    [IO.File]::WriteAllText($Attempt, 'retry')
    Write-Output '连接失败，请重试'
    exit 9
}
New-Item -ItemType Directory -Path (Split-Path $PreviousPython) -Force | Out-Null
[IO.File]::WriteAllText($PreviousPython, '')
Write-Output '安装完成，中文可读'
''', encoding='utf-8-sig')
        locator = {'version': '0.8.5', 'assets': {'IOP-0.8.5-windows-x86_64.zip': {'url': 'https://example.test/iop.zip'}}}
        with patch('aros_extensions.iop_deployment.archive_root', return_value=source):
            with self.assertRaisesRegex(PackageError, '连接失败，请重试'):
                prepare_runtime(store, locator)
            prefix = canonical / 'System/software/iop/0.8.5-windows-x86_64'
            self.assertFalse((prefix / 'aros-installation.json').exists())
            python = prepare_runtime(store, locator)
            self.assertFalse(str(python).startswith('\\\\?\\'))
            self.assertEqual(python, prepare_runtime(store, locator))
            self.assertIn('安装完成，中文可读', (prefix / 'install.log').read_text(encoding='utf-8'))
        plugin = self.root / 'connector'
        plugin.mkdir()
        (plugin / 'plugin.json').write_text('{"name":"test-lab"}')
        home = str(canonical / 'System/state/iop/test-lab')
        (plugin / 'connection.json').write_text(json.dumps({'mode': 'local', 'python': str(python), 'home': home}))
        receipt = store.install(plugin, kind='plugin', name='test-lab', operation_id='install-test-lab')
        defaults = configuration_defaults(store, {'software': 'iop-lab'}, store._view(receipt, None))
        self.assertEqual(defaults['deployment'], 'local')
        self.assertEqual(defaults['lab_home'], home)


if __name__ == '__main__':
    unittest.main()

