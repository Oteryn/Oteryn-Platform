import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { trustHarnessCa } from './trust.mjs';

test('imports and removes a harness CA in the Chromium NSS database', () => {
  const root = mkdtempSync(join(tmpdir(), 'oteryn-nss-test-'));
  const original = process.env.PORTAL_E2E_CHROMIUM_HOME;
  try {
    const home = join(root, 'chromium');
    const nss = join(home, '.pki', 'nssdb');
    const ca = join(root, 'ca.pem');
    mkdirSync(nss, { recursive: true });
    const certutil = (...args) => execFileSync('certutil', [...args, '-d', 'sql:' + nss], { encoding: 'utf8' });
    certutil('-N', '--empty-password');
    execFileSync('openssl', ['req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256',
      '-nodes', '-days', '1', '-subj', '/CN=Oteryn E2E Test CA', '-addext', 'basicConstraints=critical,CA:TRUE',
      '-keyout', join(root, 'key.pem'), '-out', ca], { stdio: 'ignore' });
    process.env.PORTAL_E2E_CHROMIUM_HOME = home;
    const cleanup = trustHarnessCa(ca);
    try {
      assert.match(certutil('-L'), /Oteryn E2E [\da-f-]+\s+C,,/);
    } finally {
      cleanup();
    }
    assert.doesNotMatch(certutil('-L'), /Oteryn E2E /);
  } finally {
    if (original === undefined) delete process.env.PORTAL_E2E_CHROMIUM_HOME;
    else process.env.PORTAL_E2E_CHROMIUM_HOME = original;
    rmSync(root, { recursive: true, force: true });
  }
});
