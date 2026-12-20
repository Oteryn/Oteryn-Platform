import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

// Exercise the launcher in a separate process. Stand in for PostgreSQL so a
// partial allocation and a signal during CREATE can be injected deterministically.
const bootstrap = `
  import { registerHooks } from 'node:module';
  const pg = \`
    import { appendFileSync } from 'node:fs';
    import { setTimeout } from 'node:timers/promises';
    let creates = 0;
    export default { Client: class {
      on() {}
      async connect() {}
      async query(sql, params = []) {
        if (sql.startsWith('SELECT pg_catalog.format(')) {
          // Answer as PostgreSQL format() does for the disposable names: %I
          // leaves a lowercase identifier unquoted.
          const [template, name] = params;
          if (!/^portal_e2e_[a-f0-9]{12}(?:_tests|_queries)?$/.test(name)) throw new Error('unexpected name');
          return { rows: [{ statement: template.replaceAll('%1$I', name).replaceAll('%I', name) }] };
        }
        if (sql.startsWith('SELECT')) return { rowCount: 0 };
        if (sql.startsWith('CREATE DATABASE')) {
          if (++creates === 2 && process.env.FIXTURE_SCENARIO === 'failure') {
            throw Object.assign(new Error('second CREATE refused'), { severity: 'ERROR' });
          }
          if (creates === 1 && process.env.FIXTURE_SCENARIO === 'interrupt') {
            process.kill(process.pid, 'SIGTERM');
            await setTimeout(40);
          }
        }
        appendFileSync(process.env.FIXTURE_SQL, sql + '\\\\n');
      }
      async end() {}
    } };
  \`;
  const modules = { pg, 'smtp-server': 'export class SMTPServer {}' };
  registerHooks({ resolve(specifier, context, next) {
    if (Object.hasOwn(modules, specifier)) {
      return { url: 'data:text/javascript,' + encodeURIComponent(modules[specifier]), shortCircuit: true };
    }
    return next(specifier, context);
  } });
`;
const launcher = fileURLToPath(new URL('../local.mjs', import.meta.url));

for (const [scenario, expectedCreates, expectedExit, query = ''] of [
  ['failure', 1, 1],
  ['interrupt', 1, 0],
  ['preflight', 3, 1],
  ['database override', 0, 1, '?dbname=fixture'],
]) {
  const name = expectedCreates === 0
    ? 'local startup refuses a database override before allocation'
    : `local startup rolls back disposable databases on ${scenario}`;
  test(name, t => {
    const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'portal-local-startup-test-'));
    t.after(() => fs.rmSync(scratch, { recursive: true, force: true }));
    const sql = path.join(scratch, 'sql.log');
    const env = {
      ...process.env,
      PORTAL_E2E_ADMIN_DATABASE_URL: 'postgresql://localhost/postgres' + query,
      PORTAL_E2E_SCRATCH: scratch,
      PORTAL_E2E_CATALOG_FILE: path.join(scratch, 'unused.json'),
      FIXTURE_SCENARIO: scenario,
      FIXTURE_SQL: sql,
    };
    delete env.OTERYN_WORLD_CATALOG_SHA256;
    const run = spawnSync(process.execPath, [
      '--import', 'data:text/javascript,' + encodeURIComponent(bootstrap), launcher,
    ], { env, encoding: 'utf8', timeout: 10_000 });
    assert.ifError(run.error);
    assert.equal(run.status, expectedExit, run.stderr);
    if (expectedCreates === 0) {
      assert.equal(fs.existsSync(sql), false);
      assert.match(run.stderr, /Expected a local PostgreSQL URL/);
      return;
    }
    const queries = fs.readFileSync(sql, 'utf8');
    const created = [...queries.matchAll(/^CREATE DATABASE (portal_e2e_[a-f0-9]{12}(?:_tests|_queries)?)$/gm)].map(match => match[1]);
    const dropped = [...queries.matchAll(/^DROP DATABASE (?:IF EXISTS )?(portal_e2e_[a-f0-9]{12}(?:_tests|_queries)?) WITH \(FORCE\)$/gm)].map(match => match[1]);
    assert.equal(created.length, expectedCreates);
    assert.deepEqual(dropped.sort(), created.sort());
  });
}

test('local launcher gives Atlas sprite fixtures private writable static assets on restart', t => {
  const temporary = fs.mkdtempSync(path.join(os.tmpdir(), 'portal-local-static-test-'));
  const workspace = path.join(temporary, 'workspace');
  const imageStatic = path.join(temporary, 'image-static');
  const scratch = path.join(temporary, 'scratch');
  const portal = path.dirname(path.dirname(launcher));
  fs.mkdirSync(workspace);
  fs.mkdirSync(imageStatic);
  t.after(() => {
    fs.chmodSync(imageStatic, 0o755);
    fs.rmSync(temporary, { recursive: true, force: true });
  });
  fs.writeFileSync(path.join(imageStatic, 'passkeys.js'), 'image asset');
  fs.chmodSync(imageStatic, 0o555);
  for (const dir of ['bin', 'crates', 'test-support']) {
    fs.symlinkSync(path.join(portal, dir), path.join(workspace, dir));
  }
  fs.symlinkSync(imageStatic, path.join(workspace, 'static'));
  const generated = new Set(['node_modules', 'test-results', 'playwright-report', '.harness']);
  fs.cpSync(path.dirname(launcher), path.join(workspace, 'e2e'), {
    recursive: true,
    filter: source => !generated.has(path.basename(source)),
  });

  const probe = path.join(temporary, 'probe.cjs');
  // Use the same static root and layout as the portal and gap-58 spec. Stop at
  // the first portal command to exercise cleanup without a real database.
  fs.writeFileSync(probe, `#!${process.execPath}
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
assert.equal(process.argv[2], 'migrate');
const root = process.env.OTERYN_STATIC_DIR;
const sprite = path.join(root, 'world-sprites', 'commit', 'manifest', 'sprite.webp');
assert.equal(fs.readFileSync(path.join(root, 'passkeys.js'), 'utf8'), 'image asset');
assert.equal(fs.existsSync(sprite), false);
fs.mkdirSync(path.dirname(sprite), { recursive: true });
fs.writeFileSync(sprite, 'test sprite');
assert.equal(fs.readFileSync(sprite, 'utf8'), 'test sprite');
fs.writeFileSync(process.env.STATIC_PROBE_RESULT, root);
process.exit(1);
`, { mode: 0o700 });
  const result = path.join(temporary, 'static-root');
  const env = {
    ...process.env,
    PORTAL_E2E_ADMIN_DATABASE_URL: 'postgresql://localhost/postgres',
    PORTAL_E2E_BINARY: probe,
    PORTAL_E2E_SCRATCH: scratch,
    FIXTURE_SQL: path.join(temporary, 'sql.log'),
    STATIC_PROBE_RESULT: result,
  };
  delete env.PORTAL_E2E_CATALOG_FILE;
  let previous;
  for (let attempt = 0; attempt < 2; attempt++) {
    const run = spawnSync(process.execPath, [
      '--import', 'data:text/javascript,' + encodeURIComponent(bootstrap),
      path.join(workspace, 'e2e', 'local.mjs'),
    ], { env, encoding: 'utf8', timeout: 30_000 });
    assert.ifError(run.error);
    assert.equal(run.status, 1, run.stderr);
    assert.ok(fs.existsSync(result), run.stderr);
    const staticRoot = fs.readFileSync(result, 'utf8');
    fs.unlinkSync(result);
    assert.equal(path.dirname(staticRoot), scratch);
    assert.notEqual(staticRoot, previous);
    assert.equal(fs.existsSync(staticRoot), false);
    assert.deepEqual(fs.readdirSync(imageStatic), ['passkeys.js']);
    previous = staticRoot;
    // The staged BROWSER container gives each run a fresh scratch mount.
    fs.rmSync(scratch, { recursive: true });
  }
});
