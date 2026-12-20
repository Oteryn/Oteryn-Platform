import {randomUUID} from 'node:crypto';
import {spawnSync} from 'node:child_process';
import {cpSync, mkdtempSync, readFileSync, rmSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import path from 'node:path';
import {fileURLToPath} from 'node:url';
import {expect} from '../fixtures.mjs';
import {reopenDownloadFixture} from '../gameapi-helpers.mjs';
import {disposableDatabaseEnv, pool} from '../helpers.mjs';

const fixture = channel => fileURLToPath(new URL(
  `../../crates/downloads/tests/fixtures/origin-v1/${channel}/`, import.meta.url));
const binary = () => process.env.PORTAL_E2E_BINARY
  || path.resolve(process.env.CARGO_TARGET_DIR || '../target', 'debug/oteryn-portal');

export async function publishFixtures() {
  const env = disposableDatabaseEnv();
  const database = pool(env.OTERYN_DATABASE_URL);
  const connection = await database.connect();
  const temporary = mkdtempSync(path.join(tmpdir(), 'portal-release-'));
  try {
    await connection.query('SELECT pg_advisory_lock($1)', [37492235]);
    const {rows} = await connection.query(
      "SELECT release_id FROM client_releases JOIN client_channels ON client_channels.active_publication_id = client_releases.id WHERE name = 'stable'");
    if (rows.length) {
      expect(rows).toEqual([{release_id: 'rel-a'}]);
      return;
    }

    const actor = await connection.query(
      "INSERT INTO accounts(id,email,password_hash,status,locale) VALUES (uuidv7(),$1,'unused','active','en') RETURNING id",
      [`release-publisher-${randomUUID()}@example.invalid`]);
    const actorId = actor.rows[0].id;
    const membership = await connection.query(
      "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'", [actorId]);
    expect(membership.rowCount).toBe(1);

    const publish = (channel, dir) => spawnSync(binary(),
      ['downloads-publish', '--channel', channel, '--actor', actorId, '--dir', dir],
      {encoding: 'utf8', env: {...env,
        OTERYN_DOWNLOADS_ENABLED: 'true',
        [`OTERYN_DOWNLOADS_ROOT_${channel.toUpperCase()}`]: path.join(fixture(channel), 'metadata/1.root.json'),
      }});

    const beta = path.join(temporary, 'beta');
    cpSync(fixture('beta'), beta, {recursive: true});
    const policyFile = path.join(beta, 'policy-v1.json');
    const policy = JSON.parse(readFileSync(policyFile, 'utf8'));
    policy.current_version_display = 'Unverified fixture';
    writeFileSync(policyFile, JSON.stringify(policy));
    const rejected = publish('beta', beta);
    expect(rejected.status, 'beta candidate was refused').toBe(1);
    expect(rejected.stderr.trim()).toBe('Publication refused: untrusted or inconsistent signed metadata');
    if (!(await reopenDownloadFixture(connection, 'stable'))) {
      const stable = publish('stable', fixture('stable'));
      expect(stable.status, 'signed stable release was published').toBe(0);
    }
  } finally {
    await connection.query('SELECT pg_advisory_unlock($1)', [37492235]);
    connection.release();
    await database.end();
    rmSync(temporary, {recursive: true, force: true});
  }
}
