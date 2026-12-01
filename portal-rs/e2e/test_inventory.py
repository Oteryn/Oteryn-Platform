"""Exercise the documented inventory command against the portal sources."""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


class InventoryTest(unittest.TestCase):
    def setUp(self):
        source = Path(__file__).resolve().parents[1]
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        root = Path(scratch.name)
        for directory in ('crates', 'bin'):
            (root / directory).symlink_to(source / directory, target_is_directory=True)
        (root / 'e2e').mkdir()
        shutil.copyfile(source / 'e2e/inventory.py', root / 'e2e/inventory.py')
        result = subprocess.run(
            [sys.executable, 'e2e/inventory.py'], cwd=root, capture_output=True, text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        inventory = json.loads((root / 'e2e/inventory.json').read_text())
        self.sections = {row['section']: row for row in inventory['sections']}
        self.routes = {(row['crate'], row['route']): row for row in inventory['routes']}
        self.coverage = (root / 'e2e/COVERAGE.md').read_text()

    def test_tuple_loop_keeps_account_actions_and_default_closure_label(self):
        expected = {
            'account-security': 'password/change',
            'account-mfa': 'mfa',
            'account-remembered-devices': 'mfa#remembered-devices',
            'account-email-change': 'account/security/email',
            'account-passkeys': 'account/passkeys',
            'account-sessions': 'account/sessions',
            'account-privacy': 'account/privacy',
            'account-closure': 'account/privacy/delete',
        }
        for section, path in expected.items():
            with self.subTest(section=section):
                self.assert_account_section(section, f'shell-{section}', path)

    def test_optional_export_keeps_start_query_and_confirmation_destination(self):
        self.assert_account_section(
            'account-export', 'shell-account-export-start', 'account/privacy/export?start=true',
        )
        self.assert_account_section(
            'account-export-confirmation', 'shell-account-export', 'account/privacy/export',
        )
        route = self.routes['identity', '/{lang}/account/privacy/export']
        self.assertEqual(route['methods'], ['GET', 'POST'])

    def assert_account_section(self, section, label, path):
        self.assertEqual(self.sections[section], {
            'section': section, 'label': label, 'path': path,
            'crate': 'identity', 'group': 'Account', 'footer': False,
            'source': 'crates/identity/src/navigation.rs',
        })
        self.assertIn(f'| {section} | `{path}` | Account | identity | False |', self.coverage)
