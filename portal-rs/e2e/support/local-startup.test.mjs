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
      async query(sql) {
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
  ['preflight', 2, 1],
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
    const created = [...queries.matchAll(/^CREATE DATABASE ("portal_e2e_\w+")$/gm)].map(match => match[1]);
    const dropped = [...queries.matchAll(/^DROP DATABASE (?:IF EXISTS )?("portal_e2e_\w+") WITH \(FORCE\)$/gm)].map(match => match[1]);
    assert.equal(created.length, expectedCreates);
    assert.deepEqual(dropped.sort(), created.sort());
  });
}
