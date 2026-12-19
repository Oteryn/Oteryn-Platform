import { createHash, createPublicKey, randomBytes, randomUUID, verify } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { ledgerTest as test, expect } from '../fixtures.mjs';
import { clientId } from '../gameapi-stack.mjs';
import { uuid7 } from '../game-sim-helpers.mjs';
import { publishGatewayFixture, withGatewayHarness } from '../harness-gateway.mjs';
import { password, submit } from '../helpers.mjs';

const read = file => readFileSync(new URL(file, import.meta.url), 'utf8');
const contract = file => JSON.parse(read(`../../../docs/contracts/fixtures/${file}`));
const requestVector = read('../../crates/gateway/tests/fixtures/go_vectors.jsonl').trim().split('\n')
  .map(line => JSON.parse(line)).find(vector => vector.kind === 'request' && vector.output);
const nativeRequest = JSON.parse(requestVector.input);
const ticketRequest = contract('native-oauth-ticket-v1/ticket-request.json');
const { characters: [character] } = contract('native-characters-v1/characters-response.json');
const worldId = character.world_id;
const channelId = '019a0000-0000-7000-8000-00000000c401';
const host = 'game-eu1.example.invalid';
const port = 7172;
const requiredCacheDirectives = expect.arrayContaining(['no-store', 'private']);

test.use({ trace: 'off', screenshot: 'off' });

async function issueTicket(page, request, origin, callback, player) {
  const verifier = randomBytes(32).toString('base64url');
  const params = new URLSearchParams({
    response_type: 'code', client_id: clientId, redirect_uri: callback, scope: 'game:ticket',
    state: randomUUID(), code_challenge: createHash('sha256').update(verifier).digest('base64url'),
    code_challenge_method: 'S256',
  });
  expect((await page.goto(`${origin}/oauth/authorize?${params}`)).status()).toBe(200);
  await expect(page).toHaveURL(/\/login\?native_login=/);
  await submit(page, 'main form', { email: player.email, password: player.password });
  await expect(page).toHaveURL(/\/oauth\/authorize\?/);
  const consent = page.waitForResponse(response =>
    new URL(response.url()).pathname === '/oauth/authorize' && response.request().method() === 'POST');
  await page.locator('main button[name=decision][value=approve]').click();
  const approved = await consent;
  expect(approved.status()).toBe(302);
  const target = new URL(approved.headers().location);
  expect(target.origin + target.pathname).toBe(callback);
  expect(target.searchParams.get('state') === params.get('state')).toBe(true);

  const exchanged = await request.post(origin + '/oauth/token', { form: {
    grant_type: 'authorization_code', client_id: clientId, redirect_uri: callback,
    code: target.searchParams.get('code'), code_verifier: verifier,
  } });
  expect(exchanged.status()).toBe(200);
  const { access_token } = await exchanged.json();
  const issued = await request.post(origin + '/api/v1/game-auth/tickets', {
    headers: { authorization: `Bearer ${access_token}` }, data: ticketRequest,
  });
  expect(issued.status()).toBe(200);
  const { ticket } = await issued.json();
  expect(/^[A-Za-z0-9_-]{43}$/.test(ticket)).toBe(true);
  return ticket;
}

async function publishRoute(report) {
  const now = String(Math.floor(Date.now() / 1000));
  const publish = (identity, route, payload) => publishGatewayFixture(report, identity, route, {
    contract_version: 1, ...payload,
  });
  const scope = { world_id: worldId, channel_id: channelId, assignment_epoch: '1' };
  const { projectionAuthority: source_authority } = report;
  await publish('lcfa', 'native-account-characters', {
    operation: 'PublishAccountCharactersV1', source_authority, account_id: report.seed.player.accountId,
    projection_epoch: '1', projection_revision: '1', source_observed_at: now, characters: [character],
  });
  await publish('lcfa', 'native-account-characters/watermark', {
    operation: 'PublishProjectionWatermarkV1', source_authority,
    projection_epoch: '1', complete_through: now, observed_at: now,
  });
  await publish('scope-assignment', 'native-scope-assignments', {
    operation: 'ReportScopeAssignmentV1', ...scope, ownership_generation: '1',
    node_identity: report.clients['runtime-status'].san, assigned_at: now,
  });
  await publish('runtime-status', 'native-runtime-status', {
    operation: 'ReportRuntimeStatusV1', ...scope, source_authority,
    node_id: randomUUID(), scope_ownership_generation: '1', source_revision: '1',
    decision_identity: 'gateway-e2e', ready: true, published_at: now, observed_at: now,
    protocol_major: 1, transport_profile: 1, route_revision: report.seed.route.routeRevision,
    runtime_observation_revision: 'obs.1', ruleset_revision: 'rules.1', content_revision: 'content.1',
    map_revision: 'map.1', world_policy_revision: 'policy.1', offer_revision: 'offer.1',
  });
}

async function admission(response, attempt_ref) {
  expect(response.status()).toBe(200);
  expect(response.headers()['cache-control']?.split(/,\s*/)).toEqual(requiredCacheDirectives);
  const { grant, ...route } = await response.json();
  expect(route).toEqual({
    protocol_version: 2, attempt_ref, world_id: worldId, channel_id: channelId,
    endpoint: {
      host, port, tls_server_name: host, alpn: 'oteryn-game/1', protocol_major: 1, transport_profile: 1,
    },
  });
  const { token, ...metadata } = grant;
  expect(metadata).toEqual({ profile: 'oteryn-pre-admission-v1', valid_for_seconds: expect.any(Number) });
  expect(Number.isInteger(metadata.valid_for_seconds)).toBe(true);
  expect(metadata.valid_for_seconds).toBeGreaterThanOrEqual(1);
  expect(metadata.valid_for_seconds).toBeLessThanOrEqual(20);
  expect(token.length).toBeLessThanOrEqual(4096);
  expect(/^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/.test(token)).toBe(true);
  return token;
}

async function refused(response, status, code, public_class, attempt_ref) {
  expect(response.status()).toBe(status);
  expect(response.headers()['cache-control']?.split(/,\s*/)).toEqual(requiredCacheDirectives);
  expect(await response.json()).toEqual({ protocol_version: 2, error: { code, public_class }, attempt_ref });
}

test('native gateway signs an admission, refuses ticket reuse and validates its wire', async ({ page, request }, info) => {
  const locale = info.project.metadata.locale;
  const player = { email: `gateway-${randomUUID()}@example.invalid`, password: password(), locale };
  const steps = [
    { name: 'player', entity: 'account', args: player },
    { entity: 'oauth-native-client', args: { clientId } },
    { entity: 'world', args: { worldId, name: 'Gateway E2E' } },
    { entity: 'route', args: { worldId, channelId, host, port, tlsServerName: host, version: 1 } },
  ];
  await withGatewayHarness({ steps, worldId, channelId, locale }, async ({ origin, callback, report }) => {
    const ticket = await issueTicket(page, request, origin, callback, player);
    await publishRoute(report);
    const login = data => request.post(report.baseUrls.gateway + '/v1/login', { data });
    const body = {
      ...nativeRequest, game_login_ticket: ticket, attempt_ref: uuid7(),
      character_id: character.character_id, channel_id: channelId,
    };
    const grant = await admission(await login(body), body.attempt_ref);
    const [header, payload, signature] = grant.split('.');
    const { keyId, publicKey } = report.admissionKey;
    const key = createPublicKey({ key: { kty: 'OKP', crv: 'Ed25519', x: publicKey }, format: 'jwk' });
    expect(verify(null, Buffer.from(`${header}.${payload}`), key, Buffer.from(signature, 'base64url'))).toBe(true);
    expect(JSON.parse(Buffer.from(header, 'base64url'))).toEqual({
      alg: 'Ed25519', kid: keyId, typ: 'oteryn-admission+jwt',
    });
    expect(JSON.parse(Buffer.from(payload, 'base64url'))).toMatchObject({
      account_id: report.seed.player.accountId, character_id: body.character_id,
      attempt_ref: body.attempt_ref, world_id: worldId, channel_id: channelId,
    });

    // An identical retry is idempotent. A new attempt cannot redeem the consumed ticket.
    expect(await admission(await login(body), body.attempt_ref) === grant).toBe(true);
    for (const game_login_ticket of [ticket, randomBytes(32).toString('base64url')]) {
      const attempt_ref = uuid7();
      await refused(await login({ ...body, game_login_ticket, attempt_ref }), 401,
        'NATIVE_LOGIN_AUTHENTICATION_REQUIRED', 'AUTHENTICATION_REQUIRED', attempt_ref);
    }

    const attempt_ref = uuid7();
    await refused(await login({ ...body, attempt_ref, email: player.email, password: password() }), 400,
      'NATIVE_LOGIN_REQUEST_MALFORMED', 'RETRY_LOGIN', attempt_ref);
  });
});
