"""Run one recorder test in a read-only container. Requires Docker and e2e npm ci."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

from test_staging_deploy import HERE, load_helper


SPEC = """\
import { test as shared, expect } from '../fixtures.mjs';

// Keep the real ledger teardown and use the API client without a browser.
const test = shared.extend({ browserDiagnostics: async ({}, use) => use() });
test('records a staging ledger hit', async ({ request }) => {
  expect((await request.get('/en')).status()).toBe(200);
  expect((await request.get('/does-not-exist')).status()).toBe(404);
});
"""


def test_staging_ledger_writes_to_writable_artifacts():
    e2e = HERE.parents[1] / 'portal-rs' / 'e2e'
    with tempfile.TemporaryDirectory() as temporary:
        source = Path(temporary) / 'source'
        artifacts = Path(temporary) / 'artifacts'
        (source / 'specs').mkdir(parents=True)
        (source / 'node_modules').mkdir()
        (artifacts / 'scratch').mkdir(parents=True)
        (artifacts / 'scratch' / 'env.json').write_text('{}')
        for name in ('package.json', 'run.mjs', 'playwright.config.mjs', 'fixtures.mjs',
                     'helpers.mjs', 'postgres-url.mjs', 'inventory.json', 'mutation/forms.json',
                     'ledger/capture.mjs', 'ledger/forms.json', 'ledger/record.mjs'):
            destination = source / name
            destination.parent.mkdir(exist_ok=True)
            shutil.copyfile(e2e / name, destination)
        (source / 'specs' / 'ledger.spec.mjs').write_text(SPEC)
        (source / 'local.mjs').write_text("""\
import { createServer } from 'node:http';
createServer((request, response) => {
  response.writeHead(request.url === '/en' ? 200 : 404).end();
}).listen(18443, '127.0.0.1');
""")
        (source / '.gitignore').write_text('node_modules/\n')
        for args in (('init', '-q', '--template='), ('add', '.'),
                     ('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
                      'commit', '-qm', 'Recorder fixture')):
            subprocess.run(['git', '-c', 'core.hooksPath=/dev/null', *args], cwd=source, check=True)

        # Replace only the portal readiness and database seeding steps. The real
        # staging launcher runs the shared config, Playwright worker and teardown.
        staging = load_helper()
        browser = staging.BROWSER
        browser = browser.replace('await seedPasswordRanges();', '')
        browser = "const http = require('node:http');\n" + browser.replace(
            "await portalGet('/en') !== 200", "await ready() !== 200")
        browser += """\
function ready() {
  return new Promise(resolve => http.get('http://127.0.0.1:18443/en', response => {
    response.resume();
    resolve(response.statusCode);
  }).on('error', () => resolve(0)));
}
"""
        result = subprocess.run([
            'docker', 'run', '--rm', '--read-only', '--network=none',
            '--cap-drop=ALL', '--security-opt=no-new-privileges',
            '--user', f'{os.getuid()}:{os.getgid()}', '--workdir', '/workspace/e2e',
            '--mount', f'type=bind,src={source},dst=/workspace/e2e,readonly',
            '--mount', f'type=bind,src={e2e / "node_modules"},dst=/workspace/e2e/node_modules,readonly',
            '--mount', f'type=bind,src={artifacts},dst=/tmp',
            '-e', 'HOME=/tmp', '-e', 'PORTAL_E2E_SCRATCH=/tmp/scratch',
            '-e', 'PLAYWRIGHT_JSON_OUTPUT_FILE=/tmp/report.json',
            '-e', 'PORTAL_E2E_ORIGIN=http://127.0.0.1:18443',
            'node:24-bookworm', 'node', '-e', browser, '--', r'specs/ledger\.spec\.mjs',
        ], capture_output=True, text=True, timeout=45)
        report = artifacts / 'report.json'
        assert result.returncode == 0, report.read_text() if report.exists() else result.stderr
        ok, summary = staging.playwright_summary(result, [])
        assert ok, summary
        assert 'Playwright ledger JSONL files: 1' in summary
        ledger_file, = artifacts.rglob('*.jsonl')
        rows = [json.loads(line) for line in ledger_file.read_text().splitlines()]
        assert [(row['method'], row['status'], row['actor']) for row in rows] == [
            ('GET', 200, 'anonymous'), ('GET', 404, 'anonymous'),
        ]
        capture = json.loads(report.read_text())['config']['metadata']['ledger']
        assert all(row['capture'] == capture for row in rows)
        assert not (source / 'test-results').exists()


if __name__ == '__main__':
    test_staging_ledger_writes_to_writable_artifacts()
