import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { once } from 'node:events';
import fs from 'node:fs';
import { createServer } from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import pg from 'pg';
import { allocateDisposableDatabase } from '../support/harness-database.mjs';
import { seedAccount } from '../money/fixtures.mjs';
import { localPostgresUrl } from '../postgres-url.mjs';
import { fixtureDatabaseURL } from '../helpers.mjs';
import { seededAccount } from '../staff-rbac-helpers.mjs';
import { publishFixtures } from '../support/publish-release-fixtures.mjs';
import { withReleasePortal } from '../support/signed-release-portal.mjs';

const adminURL = () => localPostgresUrl(process.env.PORTAL_E2E_ADMIN_DATABASE_URL);
const root = fileURLToPath(new URL('../../', import.meta.url));
let builtBinary;

function portalBinary() {
  if (process.env.PORTAL_E2E_BINARY) return path.resolve(root, process.env.PORTAL_E2E_BINARY);
  if (!builtBinary) {
    const options = { cwd: root, encoding: 'utf8' };
    const metadata = JSON.parse(execFileSync('cargo', ['metadata', '--locked', '--no-deps', '--format-version=1'], options));
    execFileSync('cargo', ['build', '--locked', '-p', 'oteryn-portal'], { ...options, stdio: 'inherit' });
    builtBinary = path.join(metadata.target_directory, 'debug', 'oteryn-portal');
  }
  return builtBinary;
}

function setEnv(t, values) {
  for (const [key, value] of Object.entries(values)) {
    const previous = process.env[key];
    t.after(() => {
      if (previous === undefined) delete process.env[key];
      else process.env[key] = previous;
    });
    process.env[key] = value;
  }
}

test('fixture commands pin localhost and preserve the supplied port', () => {
  assert.equal(fixtureDatabaseURL('postgresql://fixture@localhost/portal_e2e_pinned'),
    'postgresql://fixture@127.0.0.1/portal_e2e_pinned');
  assert.equal(fixtureDatabaseURL('postgresql://fixture@localhost:6543/portal_e2e_pinned'),
    'postgresql://fixture@127.0.0.1:6543/portal_e2e_pinned');
});

test('disposable allocation refuses invalid names and preserves existing databases', async t => {
  const admin = adminURL();
  await assert.rejects(allocateDisposableDatabase(admin, 'postgres'), /Invalid disposable database name/);
  const name = `portal_e2e_${randomBytes(6).toString('hex')}`;
  const { url, release } = await allocateDisposableDatabase(admin, name);
  t.after(release);
  await assert.rejects(allocateDisposableDatabase(admin, name), /name already exists/);
  const db = new pg.Client({ connectionString: url.href });
  try {
    await db.connect();
    const { rows } = await db.query('SELECT current_database() AS name');
    assert.deepEqual(rows, [{ name }]);
  } finally {
    await db.end();
  }
});

for (const launcher of ['local', 'harness']) {
  test(`${launcher} migrates the allocated database despite inherited PostgreSQL defaults`, async t => {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'portal-migrate-endpoint-'));
    t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
    const binary = portalBinary();
    const probe = path.join(directory, 'verify-migrate');
    const marker = path.join(directory, 'migrated.json');
    // Run the real migration and interrupt startup at the following command.
    fs.writeFileSync(probe, `#!${process.execPath}
const { execFileSync } = require('node:child_process');
const { writeFileSync } = require('node:fs');
if (process.argv[2] !== 'migrate') process.exit(17);
execFileSync(${JSON.stringify(binary)}, ['migrate'], { stdio: 'inherit' });
const endpoint = new URL(process.env.OTERYN_DATABASE_URL);
writeFileSync(${JSON.stringify(marker)}, JSON.stringify({
  host: endpoint.hostname,
  database: endpoint.pathname,
  overrides: Object.keys(process.env).filter(key => /^PG(HOST(ADDR)?|PORT|DATABASE|SERVICE(FILE)?)$/.test(key)),
}));
`, { mode: 0o700 });
    const url = adminURL();
    url.hostname = 'localhost';
    const env = {
      ...process.env,
      PORTAL_E2E_ADMIN_DATABASE_URL: url.href,
      PORTAL_E2E_BINARY: probe,
      PORTAL_E2E_SCRATCH: directory,
      PORTAL_E2E_OUT: path.join(directory, 'harness'),
      PORTAL_E2E_KEEP_DATABASE: '0',
      OTERYN_ENV: 'testing',
      PGHOSTADDR: '127.0.0.2',
      PGHOST: '127.0.0.2',
      PGDATABASE: 'wrong',
      PGPORT: '9',
      PGSERVICE: 'alternate',
      PGSERVICEFILE: '/missing',
    };
    const result = spawnSync(process.execPath, [fileURLToPath(new URL(`../${launcher}.mjs`, import.meta.url))], {
      env, encoding: 'utf8', timeout: 30_000,
    });
    assert.ifError(result.error);
    assert.equal(result.status, 1, 'Startup stopped at the post-migration command');
    assert.ok(fs.existsSync(marker), 'Real PostgreSQL migrations completed');
    const migrated = JSON.parse(fs.readFileSync(marker, 'utf8'));
    assert.equal(migrated.host, '127.0.0.1');
    assert.match(migrated.database, /^\/portal_e2e_[0-9a-f]{12}$/);
    assert.deepEqual(migrated.overrides, []);
    const admin = new pg.Client({ connectionString: adminURL().href });
    try {
      await admin.connect();
      const name = migrated.database.slice(1);
      const { rows } = await admin.query('SELECT datname FROM pg_database WHERE datname IN ($1, $2, $3)', [name, name + '_tests', name + '_queries']);
      assert.deepEqual(rows, []);
    } finally {
      await admin.end();
    }
  });
}

test('the local browser runner clears inherited destination overrides for fixture subprocesses', async t => {
  const binary = portalBinary();
  const name = `portal_e2e_${randomBytes(6).toString('hex')}`;
  const { url, release } = await allocateDisposableDatabase(adminURL(), name);
  t.after(release);
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'portal-browser-endpoint-'));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  const envFile = path.join(directory, 'env.json');
  fs.writeFileSync(envFile, JSON.stringify({ OTERYN_ENV: 'testing', OTERYN_DATABASE_URL: url.href }), { mode: 0o600 });
  const playwright = import.meta.resolve('@playwright/test');
  fs.writeFileSync(path.join(directory, 'endpoint.spec.mjs'), `
import { test } from ${JSON.stringify(playwright)};
import { execFileSync } from 'node:child_process';
test('fixture subprocess migrates', () => {
  execFileSync(${JSON.stringify(binary)}, ['migrate']);
});
`);
  fs.writeFileSync(path.join(directory, 'playwright.config.mjs'), 'export default { testDir: "." };\n');
  execFileSync(process.execPath, ['run.mjs', envFile, 'test', '--config', path.join(directory, 'playwright.config.mjs')],
    { cwd: path.join(root, 'e2e'), env: { ...process.env, PGHOSTADDR: '127.0.0.2' }, timeout: 25_000 });
  const db = new pg.Client({ connectionString: url.href });
  try {
    await db.connect();
    const { rows } = await db.query('SELECT version FROM _sqlx_migrations WHERE success LIMIT 1');
    assert.equal(rows.length, 1);
  } finally {
    await db.end();
  }
});

for (const [fixture, seed] of [['money', seedAccount], ['staff', seededAccount]]) {
  test(`${fixture} account seed uses the SQL fixture database and refuses a query override`, async t => {
    const binary = portalBinary();
    const name = `portal_e2e_${randomBytes(6).toString('hex')}`;
    const { url, release } = await allocateDisposableDatabase(adminURL(), name);
    t.after(release);
    execFileSync(binary, ['migrate'], { env: { OTERYN_ENV: 'testing', OTERYN_DATABASE_URL: url.href } });
    const db = new pg.Client({ connectionString: url.href });
    await db.connect();
    try {
      const supplied = new URL(url);
      supplied.hostname = 'localhost';
      setEnv(t, { PORTAL_E2E_BINARY: binary, PORTAL_E2E_DATABASE_URL: supplied.href, PGHOSTADDR: '127.0.0.2' });

      // Even an override naming the same disposable database must be refused.
      const overridden = new URL(supplied);
      overridden.searchParams.set('dbname', name);
      process.env.PORTAL_E2E_DATABASE_URL = overridden.href;
      delete process.env.PGHOSTADDR;
      await assert.rejects(async () => seed('en'), /no destination overrides/);
      assert.deepEqual((await db.query('SELECT id FROM accounts')).rows, []);

      supplied.searchParams.set('sslmode', 'disable');
      process.env.PORTAL_E2E_DATABASE_URL = supplied.href;
      process.env.PGHOSTADDR = '127.0.0.2';
      for (const locale of ['pl', 'en']) {
        const account = await seed(locale);
        const { rows } = await db.query('SELECT email, locale FROM accounts WHERE id=$1', [account.id]);
        assert.deepEqual(rows, [{ email: account.email, locale }]);
      }
    } finally {
      await db.end();
    }
  });
}

test('signed-release startup refuses an administrator query override before allocation', async t => {
  let connections = 0;
  const server = createServer(socket => {
    connections += 1;
    socket.destroy();
  }).listen(0, '127.0.0.1');
  t.after(() => new Promise(resolve => server.close(resolve)));
  await once(server, 'listening');
  const url = adminURL();
  url.port = String(server.address().port);
  url.searchParams.set('dbname', decodeURIComponent(url.pathname.slice(1)));
  setEnv(t, { PORTAL_E2E_ADMIN_DATABASE_URL: url.href });
  await assert.rejects(() => withReleasePortal(() => assert.fail('Invalid configuration started the fixture')),
    /Expected a local PostgreSQL URL/);
  assert.equal(connections, 0);
});

test('signed-release publication uses the SQL fixture database and preserves it on replay', async t => {
  const binary = portalBinary();
  const name = `portal_e2e_${randomBytes(6).toString('hex')}`;
  const { url, release } = await allocateDisposableDatabase(adminURL(), name);
  t.after(release);
  execFileSync(binary, ['migrate'], { env: { OTERYN_ENV: 'testing', OTERYN_DATABASE_URL: url.href } });
  const db = new pg.Client({ connectionString: url.href });
  await db.connect();
  try {
    setEnv(t, {
      PORTAL_E2E_BINARY: binary, PORTAL_E2E_DATABASE_URL: `${url.href}?dbname=${name}`,
      PGHOSTADDR: '127.0.0.2', OTERYN_ENV: 'testing',
    });
    await assert.rejects(publishFixtures, /no destination overrides/);
    assert.deepEqual((await db.query('SELECT release_id FROM client_releases')).rows, []);
    process.env.PORTAL_E2E_DATABASE_URL = url.href;
    await publishFixtures();
    await publishFixtures();
    assert.deepEqual((await db.query('SELECT release_id FROM client_releases')).rows, [{ release_id: 'rel-a' }]);
  } finally {
    await db.end();
  }
});

test('signed-release startup migrates only its allocated database and drops it on exit', async t => {
  const binary = portalBinary();
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'portal-release-endpoint-'));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  execFileSync('openssl', ['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
    '-subj', '/CN=localhost', '-keyout', path.join(directory, 'key.pem'),
    '-out', path.join(directory, 'cert.pem')], { stdio: 'ignore' });
  const url = adminURL();
  const admin = new pg.Client({ connectionString: url.href });
  await admin.connect();
  try {
    url.hostname = 'localhost';
    setEnv(t, {
      PORTAL_E2E_BINARY: binary,
      PORTAL_E2E_ADMIN_DATABASE_URL: url.href,
      PORTAL_E2E_DATABASE_URL: 'postgres://127.0.0.1:1/portal_e2e_previous',
      SSL_CERT_FILE: path.join(directory, 'cert.pem'),
      OTERYN_MFA_KEY: randomBytes(32).toString('hex'),
      OTERYN_NOTIFY_UNSUBSCRIBE_KEY: randomBytes(32).toString('hex'),
      OTERYN_STATIC_DIR: fileURLToPath(new URL('../../static', import.meta.url)),
      OTERYN_WORLD_CATALOG_SNAPSHOT_ID: `sha256:${'a'.repeat(64)}`,
      PGHOSTADDR: '127.0.0.2',
    });
    let name;
    await withReleasePortal(async () => {
      const database = new URL(process.env.PORTAL_E2E_DATABASE_URL);
      name = database.pathname.slice(1);
      assert.equal(database.hostname, '127.0.0.1');
      assert.match(name, /^portal_e2e_gap54_[0-9a-f]{12}$/);
      const db = new pg.Client({ connectionString: database.href });
      await db.connect();
      try {
        const { rows } = await db.query('SELECT count(*)::int AS count FROM _sqlx_migrations WHERE success');
        assert.ok(rows[0].count > 0);
      } finally {
        await db.end();
      }
    });
    assert.ok(name);
    const { rows } = await admin.query('SELECT datname FROM pg_database WHERE datname=$1', [name]);
    assert.deepEqual(rows, []);
    assert.equal(process.env.PORTAL_E2E_DATABASE_URL, 'postgres://127.0.0.1:1/portal_e2e_previous');
  } finally {
    await admin.end();
  }
});
