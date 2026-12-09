import { createHash, createPrivateKey, createPublicKey, randomUUID, sign, verify } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { mkdtemp, rm } from 'node:fs/promises';
import https from 'node:https';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { expect, test as base } from '../../fixtures.mjs';
import { submit } from '../../helpers.mjs';
import { audit, freshTotpCode, query, seededLogin, seededMfaAccount, seededStaff } from '../../staff-rbac-helpers.mjs';
import { agentId, worldId, readStaffFixture } from '../../admin-agent.mjs';
import { registerFixtureOrigin } from '../../ledger/record.mjs';
import { fixtureDatabasePool } from '../../local-database.mjs';
import { trustHarnessCa } from '../../trust.mjs';
import { startPhase2Harness } from './phase2-harness.mjs';

const alerts = '/console/monitoring/alerts';
const ackPath = `${alerts}/ack`;
const listOp = 'ops.alerts.list';
const ackOp = 'ops.alerts.ack';
const copy = {
  en: {
    heading: 'Alert triage', review: 'Review acknowledgment', acknowledged: 'Acknowledged (UTC)',
    receipt: 'Game receipt', history: 'Command history', succeeded: 'Succeeded',
  },
  pl: {
    heading: 'Obsługa alertów', review: 'Sprawdź potwierdzenie alertu', acknowledged: 'Potwierdzono (UTC)',
    receipt: 'Odpowiedź serwera gry', history: 'Historia poleceń', succeeded: 'Wykonane',
  },
};

const test = base.extend({
  alertsHarness: [async ({}, use) => {
    const directory = await mkdtemp(join(tmpdir(), 'gm-alerts-'));
    try {
      const harness = await startPhase2Harness(directory, [listOp, ackOp]);
      try {
        const { settings, env, seedBinary } = readStaffFixture(harness.out);
        const releaseCa = trustHarnessCa(settings.caFile);
        try {
          const ledgerPool = fixtureDatabasePool(env.OTERYN_DATABASE_URL);
          const unregister = registerFixtureOrigin(settings.origin, ledgerPool);
          // The existing staff seed and audit helpers use the worker environment.
          const database = new URL(env.OTERYN_DATABASE_URL);
          database.searchParams.delete('hostaddr');
          const overrides = {
            ...env,
            PORTAL_E2E_DATABASE_URL: database.href,
            PORTAL_E2E_BINARY: seedBinary,
          };
          const previous = Object.keys(overrides).map(key => [key, process.env[key]]);
          Object.assign(process.env, overrides);
          try {
            await use(settings);
          } finally {
            for (const [key, value] of previous) {
              if (value === undefined) delete process.env[key];
              else process.env[key] = value;
            }
            unregister();
            await ledgerPool.end();
          }
        } finally {
          releaseCa();
        }
      } finally {
        await harness.close();
      }
    } finally {
      await rm(directory, { recursive: true, force: true });
    }
  }, { scope: 'worker', timeout: 600_000 }],
  browser: [async ({ playwright, browserName, launchOptions, alertsHarness: _harness }, use) => {
    const browser = await playwright[browserName].launch(launchOptions);
    try {
      await use(browser);
    } finally {
      await browser.close();
    }
  }, { scope: 'worker' }],
  baseURL: async ({ alertsHarness }, use) => use(alertsHarness.origin),
});

// JSON canonicalization for the ADM-X1 signatures exchanged with the local portal.
function canonical(value) {
  if (Array.isArray(value)) return `[${value.map(canonical).join(',')}]`;
  if (value !== null && typeof value === 'object') {
    return `{${Object.keys(value).sort().map(key => `${JSON.stringify(key)}:${canonical(value[key])}`).join(',')}}`;
  }
  return JSON.stringify(value);
}

function alertAgent(fixture) {
  const origin = `https://127.0.0.1:${fixture.internalPort}`;
  const tls = new https.Agent({
    ca: readFileSync(fixture.caFile), key: readFileSync(fixture.client.key), cert: readFileSync(fixture.client.cert),
    servername: 'localhost', minVersion: 'TLSv1.3', ALPNProtocols: ['http/1.1'],
  });
  const verifier = createPublicKey({ key: fixture.signerKey, format: 'jwk' });
  const signer = createPrivateKey({ key: fixture.resultKey, format: 'jwk' });
  const build = 'gm-alerts-fixture';
  const ownerEpoch = Date.now();
  const operations = [listOp, ackOp].map(operation => ({ operation, version: 1 }));
  const clock = () => new Date().toISOString();

  function post(endpoint, data) {
    return new Promise((resolve, reject) => {
      const body = JSON.stringify(data);
      const request = https.request(new URL(`/internal/v1/admin-control/${endpoint}`, origin), {
        method: 'POST', agent: tls,
        headers: { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) },
      }, response => {
        const chunks = [];
        response.on('data', chunk => chunks.push(chunk));
        response.on('error', reject);
        response.on('end', () => {
          if (response.statusCode !== 200) {
            reject(new Error(`Alert agent ${endpoint} returned HTTP ${response.statusCode}`));
            return;
          }
          try {
            resolve(JSON.parse(Buffer.concat(chunks).toString('utf8')));
          } catch (error) {
            reject(error);
          }
        });
      });
      request.on('error', reject);
      request.setTimeout(15_000, () => request.destroy(new Error(`Alert agent ${endpoint} timed out`)));
      request.end(body);
    });
  }

  const register = (advertised, epoch) => post('hello', {
    agent_id: agentId, owner_epoch: epoch, build_revision: build, clock: clock(),
    catalog_digest: createHash('sha256').update(canonical(advertised)).digest('base64url'),
    operations: advertised, worlds: [worldId], nodes: [],
  });
  return {
    connect: () => register(operations, ownerEpoch),
    heartbeat: () => post('heartbeat', { agent_id: agentId, owner_epoch: ownerEpoch, clock: clock() }),
    poll: () => post('channel', { agent_id: agentId, owner_epoch: ownerEpoch, wait_seconds: 0, limit: 32 }),
    async complete(operation, id, result) {
      const [request, ...other] = await this.poll();
      expect(other).toEqual([]);
      expect(request).toMatchObject({
        operation, request_id: id, operation_version: 1, dry_run: false,
        target: { world_id: worldId },
        ...(operation === ackOp ? { kind: 'command', params: { alert_id: result.alert_id } } : { kind: 'query' }),
      });
      const { signature, ...signed } = request;
      expect(verify(null, Buffer.from(canonical(signed)), verifier, Buffer.from(signature, 'base64url'))).toBe(true);
      const envelope = {
        request_id: id, admin_operation_id: request.admin_operation_id, status: 'succeeded',
        error: null, result, dry_run_preview: null, game_ledger_id: operation === ackOp ? id : null,
        audit_event_ids: [], effective_revision: 'gm-alerts-fixture', progress: null,
        completed_at: clock(), agent_id: agentId, agent_build: build,
      };
      const signedResult = sign(null, Buffer.from(canonical(envelope)), signer).toString('base64url');
      expect(await post('results', { ...envelope, signature: signedResult })).toEqual({ status: 'recorded' });
    },
    async close() {
      try {
        await register([], ownerEpoch + 1);
      } finally {
        tls.destroy();
      }
    },
  };
}

async function gmActor(page, lang, canAcknowledge) {
  const account = await seededMfaAccount(lang);
  const roles = canAcknowledge ? ['game_master_senior', 'game_operator'] : ['game_master_senior'];
  expect(await query(
    'INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=ANY($2::text[]) RETURNING role_id',
    [account.id, roles],
  )).toHaveLength(roles.length);
  await seededLogin(page, lang, account);
  return account;
}

function postAck(page, lang, form) {
  return page.request.post(`${ackPath}?lang=${lang}`, {
    form, headers: { origin: new URL(page.url()).origin }, maxRedirects: 0,
  });
}

test('GM acknowledges an alert through a signed Game receipt and a read-only GM is refused @i18n @layout', async ({ page, browser, alertsHarness }, info) => {
  const lang = info.project.metadata.locale;
  const text = copy[lang];
  const baseURL = alertsHarness.origin;
  const readerContext = await browser.newContext({ baseURL, locale: lang, viewport: info.project.use.viewport });
  try {
    const reader = await readerContext.newPage();
    const gm = await gmActor(page, lang, true);
    const readonly = await gmActor(reader, lang, false);
    const alert = { alert_id: randomUUID(), kind: 'lag', world_id: worldId, opened_at: new Date().toISOString() };
    const game = alertAgent(alertsHarness);

    const row = screen => screen.getByRole('row').filter({
      has: screen.getByRole('cell', { name: alert.alert_id, exact: true }),
    });
    const listForm = `main form[action="${alerts}?lang=${lang}"]`;
    async function loadList(screen, acknowledgedAt) {
      await game.heartbeat();
      expect((await screen.goto(`${alerts}?lang=${lang}`)).status()).toBe(200);
      await expect(screen.locator('html')).toHaveAttribute('lang', lang);
      await expect(screen.getByRole('heading', { name: text.heading, exact: true })).toBeVisible();
      await screen.locator(listForm).locator('[name=scope]').selectOption(`world:${worldId}`);
      await screen.locator(listForm).getByRole('button').click();
      await expect(screen).toHaveURL(url => url.searchParams.has('request') && !url.searchParams.has('unavailable'));
      const request = new URL(screen.url()).searchParams.get('request');
      const current = acknowledgedAt ? { ...alert, acknowledged_at: acknowledgedAt } : alert;
      await game.complete(listOp, request, { alerts: [current], next_cursor: null });
      expect((await screen.reload()).status()).toBe(200);
      await expect(row(screen)).toBeVisible();
      return request;
    }

    try {
      expect(await game.connect()).toEqual({ status: 'registered' });
      const readerRequest = await loadList(reader);
      await expect(row(reader).getByRole('button', { name: text.review })).toHaveCount(0);
      const denied = await postAck(reader, lang, {
        _csrf: await reader.locator(listForm).locator('[name=_csrf]').inputValue(),
        lang, request: readerRequest, alert_id: alert.alert_id,
      });
      expect(denied.status()).toBe(403);
      expect(await query(
        `SELECT id FROM admin_control_command_intents WHERE requester=$1 AND operation=$2
         UNION ALL SELECT request_id FROM admin_control_requests WHERE actor=$1 AND operation=$2
         UNION ALL SELECT request_id FROM audit_log WHERE actor=$1 AND action='console.command.alert_source'`,
        [readonly.id, ackOp],
      )).toEqual([]);
      expect(await game.poll()).toEqual([]);

      const source = await loadList(page);
      const review = row(page).getByRole('button', { name: text.review, exact: true });
      const original = await row(page).locator('form').evaluate(form => Object.fromEntries(new FormData(form)));
      await review.click();
      await expect(page.getByRole('heading', { name: ackOp, exact: true })).toBeVisible();
      const detail = new URL(page.url());
      const intent = detail.pathname.split('/').at(-1);

      const duplicate = await postAck(page, lang, original);
      expect(duplicate.status()).toBe(303);
      expect(duplicate.headers().location).toBe(detail.pathname + detail.search);
      expect(await query(
        `SELECT request_id FROM audit_log WHERE actor=$1 AND action='console.command.alert_source'
         AND after->>'receipt'=$2`, [gm.id, source],
      )).toEqual([{ request_id: intent }]);

      const reason = 'Reviewed the Game lag alert';
      await submit(page, 'main form[action*="/sudo?"]', {
        password: gm.password, totp: await freshTotpCode(gm),
      });
      await game.heartbeat();
      await submit(page, 'main form:has(input[name=action][value=confirm])', { code: 'E2E_ACK', reason });
      const acknowledgedAt = new Date().toISOString();
      await game.complete(ackOp, intent, { alert_id: alert.alert_id, acknowledged_at: acknowledgedAt });
      expect((await page.reload()).status()).toBe(200);
      await expect(page.getByRole('heading', { name: text.receipt, exact: true }).locator('+ pre'))
        .toContainText(acknowledgedAt);
      await expect(page.locator('main')).toContainText(reason);

      await page.getByRole('link', { name: text.history, exact: true }).click();
      await page.locator('input[name=operation]').fill(ackOp);
      await page.locator('input[name=actor]').fill(gm.id);
      await page.locator('main form').getByRole('button').click();
      const history = page.getByRole('row').filter({ has: page.getByRole('link', { name: ackOp, exact: true }) });
      await expect(history).toHaveCount(1);
      await expect(history.getByRole('cell', { name: text.succeeded, exact: true })).toBeVisible();
      await expect(history.getByRole('link')).toHaveAttribute('href', `/console/commands/${intent}?lang=${lang}`);

      const updated = await loadList(page, acknowledgedAt);
      await expect(page.getByRole('columnheader', { name: text.acknowledged, exact: true })).toBeVisible();
      await expect(row(page).getByRole('cell', { name: acknowledgedAt, exact: true })).toBeVisible();
      expect((await page.reload()).status()).toBe(200);
      await expect(row(page).getByRole('cell', { name: acknowledgedAt, exact: true })).toBeVisible();
      await expect(row(page).getByRole('button', { name: text.review })).toHaveCount(0);
      const alreadyAcknowledged = await postAck(page, lang, {
        ...original, request: updated,
        _csrf: await page.locator(listForm).locator('[name=_csrf]').inputValue(),
      });
      expect(alreadyAcknowledged.status()).toBe(400);
      expect(await query(
        'SELECT id FROM admin_control_command_intents WHERE requester=$1 AND operation=$2', [gm.id, ackOp],
      )).toEqual([{ id: intent }]);
      expect(await query(
        'SELECT request_id,status FROM admin_control_requests WHERE actor=$1 AND operation=$2', [gm.id, ackOp],
      )).toEqual([{ request_id: intent, status: 'succeeded' }]);
      expect(await game.poll()).toEqual([]);

      await readerContext.clearCookies();
      await seededStaff(reader, lang, 'platform_admin');
      await audit(reader, 'console.command.alert_source', intent, { lang });
      await audit(reader, 'console.command.confirmed', intent, { lang });
    } finally {
      await game.close();
    }
  } finally {
    await readerContext.close();
  }
});
