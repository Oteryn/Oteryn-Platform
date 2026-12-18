import assert from 'node:assert/strict';
import childProcess from 'node:child_process';
import fs from 'node:fs';
import { syncBuiltinESMExports } from 'node:module';
import { test } from 'node:test';
import { validateCapture } from './capture.mjs';

const sha = 'a'.repeat(40);
const stagingPortal = '/usr/local/bin/staging-portal';
const probe = async config => (await import(`../playwright.config.mjs?${config}`)).default.metadata.ledger;

test('Playwright captures the compiled revision with a legacy staging image', async t => {
  const originalEnv = process.env;
  const auth = fs.mkdtempSync('/tmp/portal-provenance-auth-');
  process.env = { ...originalEnv, PORTAL_E2E_BINARY: stagingPortal, PORTAL_E2E_AUTH_DIRECTORY: auth };
  delete process.env.TEST_WORKER_INDEX;
  t.after(() => {
    process.env = originalEnv;
    fs.rmSync(auth, {recursive: true, force: true});
    t.mock.restoreAll();
    syncBuiltinESMExports();
  });

  const read = fs.readFileSync;
  let revisionFile;
  t.mock.method(fs, 'readFileSync', (path, ...args) => {
    if (path !== '/app/ledger-revision') return read(path, ...args);
    if (revisionFile !== undefined) return revisionFile;
    throw Object.assign(new Error('Legacy image has no revision file'), {code: 'ENOENT'});
  });
  let binaryRevision = sha + '\n';
  const exec = t.mock.method(childProcess, 'execFileSync', (command, args) => {
    assert.equal(command, stagingPortal);
    assert.deepEqual(args, ['build-revision']);
    if (binaryRevision instanceof Error) throw binaryRevision;
    return binaryRevision;
  });
  syncBuiltinESMExports();

  const capture = validateCapture(await probe('legacy-image'));
  assert.equal(capture.revision, sha);
  assert.equal(exec.mock.callCount(), 1);

  binaryRevision = 'a'.repeat(39) + '\n';
  await assert.rejects(probe('invalid-binary-revision'), /Invalid staging ledger revision/);
  binaryRevision = new Error('build-revision command failed');
  await assert.rejects(probe('missing-binary-revision'), /build-revision command failed/);

  revisionFile = 'invalid';
  await assert.rejects(probe('invalid-revision-file'), /Invalid staging ledger revision/);
  revisionFile = sha;
  assert.equal(validateCapture(await probe('updated-image')).revision, sha);
  assert.equal(exec.mock.callCount(), 3);
});
