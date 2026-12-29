import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from aros_extensions import ExtensionStore
from aros_extensions.source_packages import package_info
from aros_extensions.sources import ExtensionSources


class HssSourceTests(unittest.TestCase):
    def test_repository_install_refresh_alias_and_resources(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / 'source'
            (source / 'skills/design').mkdir(parents=True)
            (source / 'skills/design/SKILL.md').write_text('---\nname: study-design\ndescription: Design a study\n---\nUse source material.\n')
            (source / 'server.py').write_text('print("HSS")\n')
            (source / 'pyproject.toml').write_text('[project]\nname="hss"\nversion="0.1.0"\n')
            (source / 'plugin.json').write_text(json.dumps({
                'name': 'hss-research', 'version': '0.1.0', 'homepage': 'https://github.com/EnvFoundry/HSS',
                'skills': ['skills/design'], 'environment': {'resources': [
                    {'kind': 'data', 'path': 'workspace:///System/env/hss', 'title': 'HSS software and selections'}]},
                'mcpServers': {'hss': {'transport': 'stdio', 'command': '${RESEARCH_PYTHON}',
                    'args': ['${PACKAGE_ROOT}/server.py'], 'env': {'HSS_RESEARCH_SPACE': '${WORKSPACE_ROOT}'}}}
            }))
            workspace = root / 'Research'
            workspace.mkdir()
            store = ExtensionStore(workspace / 'System/state/extensions', working_root=workspace)
            self.addCleanup(store.close)
            sources = ExtensionSources(store)
            card = sources.search(kind='plugin', source_id='hss-research')['items'][0]
            self.assertIsNone(card.get('installed'))
            snapshots = lambda locator, **kw: {'repository': locator['repository'], 'revision': 'a' * 40, 'path': '', 'root': source}
            metadata = {'repository': 'https://github.com/EnvFoundry/HSS', 'revision': 'a' * 40,
                        'files': {'pyproject.toml': (source / 'pyproject.toml').read_bytes()}}
            with patch('aros_extensions.source_catalog.RepositoryCatalog.files', return_value=metadata), patch(
                    'aros_extensions.source_catalog.RepositoryCatalog.package', side_effect=lambda _: package_info(source)), patch(
                    'aros_extensions.source_repositories.RepositoryCache.snapshot', side_effect=snapshots) as snapshot:
                detail = sources.inspect(entry_id=card['entry_id'])
                snapshot.assert_not_called()
                self.assertEqual(detail['requirements'], [])
                receipt = sources.install(detail['entry']['entry_id'], 'install-hss', name='social-research')
                self.assertEqual(receipt['path'], 'System/env/social-research')
                self.assertTrue((workspace / receipt['path'] / 'server.py').is_file())
                snapshot.assert_called_once()
                installed = sources.inspect(entry_id=detail['entry']['entry_id'])['entry']['installed']
                self.assertEqual(installed['ref']['name'], 'social-research')
                paths = {item.get('path') for item in installed['environment']['resources']}
                self.assertIn('workspace:///System/env/hss', paths)
                self.assertIn('workspace:///System/env/social-research/skills/design', paths)
                manifest = json.loads((workspace / receipt['path'] / 'plugin.json').read_text())
                self.assertEqual(manifest['mcpServers']['hss']['env']['HSS_RESEARCH_SPACE'], '${WORKSPACE_ROOT}')
                data = workspace / 'System/env/hss/materials.txt'
                data.parent.mkdir(parents=True)
                data.write_text('original research material')
                store.uninstall(kind='plugin', name='social-research', expected_revision=receipt['revision'], operation_id='remove-hss')
                self.assertEqual(data.read_text(), 'original research material')
                self.assertIsNone(sources.search(kind='plugin', source_id='hss-research')['items'][0].get('installed'))


if __name__ == '__main__':
    unittest.main()
