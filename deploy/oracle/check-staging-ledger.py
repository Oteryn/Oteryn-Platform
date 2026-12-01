"""Exercise staging ledger capture in read-only containers. Requires Docker and e2e npm ci."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
from unittest.mock import patch

from test_staging_deploy import HERE, SHA, load_helper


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
        (source / 'specs').mkdir(parents=True)
        (source / 'node_modules').mkdir()
        for name in ('package.json', 'run.mjs', 'playwright.config.mjs', 'fixtures.mjs',
                     'helpers.mjs', 'postgres-url.mjs', 'inventory.json', 'mutation/forms.json',
                     'ledger/capture.mjs', 'ledger/forms.json', 'ledger/record.mjs'):
            destination = source / name
            destination.parent.mkdir(exist_ok=True)
            shutil.copyfile(e2e / name, destination)
        (source / 'specs' / 'ledger.spec.mjs').write_text(SPEC)
        (source / 'local.mjs').write_text("""\
import { createServer } from 'node:http';
const cookies = {
  pl: ['Polityka plików cookie', 'Wersja robocza — dane operatora zostaną zastąpione.',
    'Wersja robocza — dane operatora są tymczasowe.'],
  en: ['Cookie Policy', 'Draft — operator data will be replaced.',
    'Draft — operator details are placeholders.'],
};
createServer((request, response) => {
  const locale = /^\\/(pl|en)\\/legal\\/cookies$/.exec(request.url)?.[1];
  if (locale) {
    const [title, notice, note] = cookies[locale];
    response.writeHead(200, {'content-type': 'text/html; charset=utf-8'}).end(
      `<main><h1>${title}</h1><aside role="note"><p>${notice}</p></aside>
        <article><h2>Cookies</h2><p>${note}</p>0000000000</article></main>`);
    return;
  }
  response.writeHead(request.url === '/en' ? 200 : 404).end();
}).listen(18443, '127.0.0.1');
""")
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
        # Model the immutable file copied into the browser image, without a
        # checkout in the container or a portal build in this focused test.
        revision = Path(temporary) / 'ledger-revision'

        def qualify(name, spec, image_revision, launcher=browser, image='node:24-bookworm'):
            artifacts = Path(temporary) / name
            (artifacts / 'scratch').mkdir(parents=True)
            (artifacts / 'scratch' / 'env.json').write_text('{}')
            mounts = []
            if image_revision is not None:
                revision.write_text(image_revision)
                mounts = ['--mount', f'type=bind,src={revision},dst=/app/ledger-revision,readonly']

            def run_browser(directory, service, *arguments, timeout):
                assert directory == artifacts and service == 'browser'
                nonlocal result
                result = subprocess.run([
                    'docker', 'run', '--rm', '--read-only', '--network=none',
                    '--cap-drop=ALL', '--security-opt=no-new-privileges',
                    '--user', f'{os.getuid()}:{os.getgid()}', '--workdir', '/workspace/e2e',
                    '--mount', f'type=bind,src={source},dst=/workspace/e2e,readonly',
                    '--mount', f'type=bind,src={e2e / "node_modules"},dst=/workspace/e2e/node_modules,readonly',
                    '--mount', f'type=bind,src={artifacts},dst=/tmp', *mounts,
                    '-e', 'HOME=/tmp', '-e', 'PORTAL_E2E_SCRATCH=/tmp/scratch',
                    '-e', 'PLAYWRIGHT_JSON_OUTPUT_FILE=/tmp/report.json',
                    '-e', 'PORTAL_E2E_ORIGIN=http://127.0.0.1:18443',
                    image, 'node', *arguments,
                ], capture_output=True, text=True, timeout=min(timeout, 45))
                return result

            result = None
            with patch.object(staging, 'BROWSER', launcher), patch.object(staging, 'test_container', run_browser):
                ok, summary = staging.playwright(artifacts, spec, [])
            return ok, summary, result, artifacts / 'report.json', list(artifacts.rglob('*.jsonl'))

        run_ids = set()
        for name, spec in (('spec', 'specs/ledger.spec.mjs'), ('suite', '')):
            ok, summary, result, report, files = qualify(name, spec, SHA)
            assert result.returncode == 0, report.read_text() if report.exists() else result.stderr
            assert ok, summary
            assert 'Playwright ledger JSONL files: 1' in summary
            ledger_file, = files
            rows = [json.loads(line) for line in ledger_file.read_text().splitlines()]
            assert [(row['method'], row['status'], row['actor']) for row in rows] == [
                ('GET', 200, 'anonymous'), ('GET', 404, 'anonymous'),
            ]
            capture = json.loads(report.read_text())['config']['metadata']['ledger']
            assert capture['revision'] == SHA
            assert capture['clean'] is True
            assert all(row['capture'] == capture for row in rows)
            run_ids.add(capture['runId'])
        assert len(run_ids) == 2

        for name, image_revision in (('missing', None), ('malformed', SHA[:39] + 'g')):
            ok, summary, result, report, files = qualify(name, '', image_revision)
            assert result.returncode == 1, result.stderr
            assert not ok
            assert summary == ['Playwright did not produce a JSON report']
            assert not report.exists() and not files

        # Exercise the documented spec with the real browser and teardown.
        # Select its read-only cookie test to keep this check database-free.
        legal_spec = 'specs/legal-pages.spec.mjs'
        shutil.copyfile(e2e / legal_spec, source / legal_spec)
        legal_launcher = browser.replace(
            "outputDir: '/tmp/artifacts',",
            "outputDir: '/tmp/artifacts', grep: /legal page shows the default cookies text/,")
        legal_launcher = legal_launcher.replace(
            "'--project=pl-1440',", "'--project=pl-1440', '--project=en-390',")
        ok, summary, result, report, files = qualify(
            'legal', legal_spec, SHA, legal_launcher,
            f'mcr.microsoft.com/playwright:v{staging.PLAYWRIGHT_VERSION}-noble')
        assert result.returncode == 0, report.read_text() if report.exists() else result.stderr
        assert ok and 'Playwright ledger JSONL files: 2' in summary, summary
        capture = json.loads(report.read_text())['config']['metadata']['ledger']
        assert capture['revision'] == SHA and capture['clean'] is True
        assert capture['runId'] not in run_ids
        rows = [json.loads(line) for file in files for line in file.read_text().splitlines()]
        legal_rows = [row for row in rows if row['route_pattern'] == '/{lang}/legal/cookies']
        assert len(legal_rows) == 2
        assert {row['project'] for row in legal_rows} == {'pl-1440', 'en-390'}
        assert len({row['worker'] for row in legal_rows}) == 2
        assert all(row['capture'] == capture and row['spec'] == legal_spec
                   and row['method'] == 'GET' and row['status'] == 200 for row in legal_rows)

        assert not (source / 'test-results').exists()


if __name__ == '__main__':
    test_staging_ledger_writes_to_writable_artifacts()
