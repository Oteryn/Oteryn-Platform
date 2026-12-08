import assert from 'node:assert/strict';
import {execFile} from 'node:child_process';
import {once} from 'node:events';
import {cpSync, existsSync, mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync} from 'node:fs';
import {createServer} from 'node:http';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {test} from 'node:test';
import {promisify} from 'node:util';
import {validateCapture} from './capture.mjs';

const run = promisify(execFile);

test('staging runs recorder assertions without a Git checkout or ledger evidence', async t => {
  const directory = mkdtempSync(join(tmpdir(), 'portal-staging-config-'));
  t.after(() => rmSync(directory, {recursive: true, force: true}));
  const e2e = join(directory, 'workspace/e2e');
  for (const subdirectory of ['ledger', 'mutation', 'specs']) {
    mkdirSync(join(e2e, subdirectory), {recursive: true});
  }
  for (const file of ['playwright.config.mjs', 'helpers.mjs', 'postgres-url.mjs', 'inventory.json',
    'mutation/forms.json', 'mutation/bazaar-fallback.json', 'ledger/capture.mjs', 'ledger/forms.json', 'ledger/record.mjs']) {
    cpSync(new URL(`../${file}`, import.meta.url), join(e2e, file));
  }
  symlinkSync(new URL('../node_modules', import.meta.url), join(e2e, 'node_modules'));
  const config = join(directory, 'staging.config.mjs');
  writeFileSync(config, `
    import base from './workspace/e2e/playwright.config.mjs';
    export default {...base, testDir: ${JSON.stringify(e2e)}};
  `);
  writeFileSync(join(e2e, 'specs/staging-smoke.spec.mjs'), `
    import {expect, test} from '@playwright/test';
    import {flushRecorder, recordedPrincipals} from '../ledger/record.mjs';
    test.afterEach(({}, info) => flushRecorder(info));
    test('attributes a bearer request', async ({request}, info) => {
      const route = '/api/v1/worlds';
      const response = await request.get(route, {headers: {authorization: 'Bearer fixture'}});
      expect(response.status()).toBe(200);
      await expect.poll(() => recordedPrincipals(info, route, 'GET')).toEqual([
        {actor: null, credential: 'bearer', status: 200},
      ]);
    });
  `);

  const server = createServer((_, response) => response.end());
  await once(server.listen(0, '127.0.0.1'), 'listening');
  t.after(() => server.close());
  const {stdout} = await run(process.execPath, ['node_modules/@playwright/test/cli.js', 'test',
    `--config=${config}`, '--project=pl-1440', '--reporter=json', 'staging-smoke.spec.mjs'], {
    cwd: e2e,
    env: {...process.env, GIT_CEILING_DIRECTORIES: directory, GITHUB_ACTIONS: 'false',
      PORTAL_E2E_ORIGIN: `http://127.0.0.1:${server.address().port}`,
      PORTAL_E2E_AUTH_DIRECTORY: directory, PORTAL_E2E_LEDGER_HITS: undefined,
      PLAYWRIGHT_JSON_OUTPUT_FILE: undefined, TEST_WORKER_INDEX: undefined},
  });
  const results = JSON.parse(stdout);
  assert.equal(results.stats.expected, 1);
  assert.equal(results.config.metadata.ledger, undefined);
  assert.equal(existsSync(join(e2e, 'test-results/ledger')), false);
  assert.throws(() => validateCapture(results.config.metadata.ledger), /invalid ledger capture provenance/);
});
