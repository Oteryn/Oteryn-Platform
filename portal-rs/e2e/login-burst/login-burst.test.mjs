// Checks the load generator, the edge and the arithmetic without a portal or a database:
//   node --test login-burst/login-burst.test.mjs
import assert from 'node:assert/strict';
import { execFileSync, fork } from 'node:child_process';
import { generateKeyPairSync, randomBytes, sign } from 'node:crypto';
import { once } from 'node:events';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import http from 'node:http';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { parseStat, sampleProcesses } from './sampler.mjs';
import { distribution, markdown, summarize } from './stats.mjs';
import { CookieJar, postForm, refusal } from './wire.mjs';

const read = file => readFileSync(new URL(file, import.meta.url), 'utf8');
const loginTemplate = read('../../templates/account/login/page.html');
const consentTemplate = read('../../templates/oauth/consent.html');

test('forms are found by their action and give their hidden fields', () => {
  const page = `<form method="get" action="/en/search"><input type="hidden" name="_csrf" value="no"></form>
    <form class="x" method="post" action="/en/login?native_login=1&amp;a=2"><input type="hidden" name="_csrf" value="a&#x2f;b&#38;c"><input name="email" type="email"></form>`;
  assert.deepEqual(postForm(page, '/en/login'), { action: '/en/login?native_login=1&a=2', fields: { _csrf: 'a/b&c' } });
  assert.equal(postForm(page, '/oauth/authorize'), undefined);
  // The templates of the portal keep the shape that a player reads.
  assert.ok('_csrf' in postForm(loginTemplate.replace('/{{ lang }}/login{{ native_query }}{{ report_query }}', '/en/login'), '/en/login').fields);
  assert.deepEqual(Object.keys(postForm(consentTemplate, '/oauth/authorize').fields), [
    '_csrf', 'response_type', 'client_id', 'redirect_uri', 'scope', 'state', 'code_challenge', 'code_challenge_method',
  ]);
});

test('cookies follow the last answer', () => {
  const jar = new CookieJar();
  jar.store(['__Host-a=1; Secure; Path=/', '__Host-b=x=y; Path=/']);
  jar.store(['__Host-a=2; Secure', '__Host-b=; Path=/; Max-Age=0']);
  assert.equal(jar.header(), '__Host-a=2');
});

test('a refusal is a budget, a named 503 or a fault', () => {
  const attempt = 'attempt';
  const gateway = (status, code, headers = {}, attempt_ref = attempt) => refusal('gateway', {
    status, headers, body: JSON.stringify({ protocol_version: 2, error: { code, public_class: 'X' }, attempt_ref }),
  }, attempt).kind;
  assert.equal(gateway(429, 'NATIVE_LOGIN_RATE_LIMITED', { 'retry-after': '30' }), 'budget');
  assert.equal(gateway(503, 'NATIVE_LOGIN_UNAVAILABLE'), 'retry');
  assert.equal(gateway(401, 'NATIVE_LOGIN_AUTHENTICATION_REQUIRED'), 'other');
  for (const answer of [[500, 'NATIVE_LOGIN_UNAVAILABLE'], [503, 'toString'], [503, 'NATIVE_LOGIN_UNAVAILABLE', {}, 'another']]) {
    assert.equal(gateway(...answer), 'malformed');
  }
  const kind = (step, status, body = '') => refusal(step, { status, body, headers: {} }).kind;
  assert.equal(kind('ticket', 503), 'retry');
  assert.equal(kind('characters', 503, '<html>'), 'malformed');
  assert.equal(kind('ticket', 429), 'other');
  assert.equal(kind('password', 503), 'other');
  assert.equal(kind('token', 503, '{"error":"server_error"}'), 'other');
  assert.equal(kind('token', 502, 'bad gateway'), 'malformed');
});

test('distributions use the nearest rank', () => {
  assert.deepEqual(distribution([]), { count: 0 });
  assert.deepEqual(distribution(Array.from({ length: 100 }, (_, index) => 100 - index)), { count: 100, p50: 50, p95: 95, p99: 99, max: 100 });
  assert.deepEqual(distribution([7]), { count: 1, p50: 7, p95: 7, p99: 7, max: 7 });
});

const granted = (index, wholeMs) => ({
  index, outcome: 'granted', wholeMs, startLagMs: 1, retries: 0, valid: true, digest: `d${index}`, attemptRef: `r${index}`,
  records: [{ step: 'gateway', ms: 5, status: 200 }],
});
const refused = index => ({
  index, outcome: 'refused', step: 'gateway', reason: 'NATIVE_LOGIN_RATE_LIMITED', wholeMs: 10, startLagMs: 1, retries: 0, attemptRef: `r${index}`,
  records: [{ step: 'gateway', ms: 5, status: 429, kind: 'budget', code: 'NATIVE_LOGIN_RATE_LIMITED' }],
});
const stored = results => results.filter(result => result.outcome === 'granted')
  .map(result => ({ attempt_ref: result.attemptRef, account_id: `a${result.index}` }));
const burst = (results, extra = {}) => summarize({
  limit: 2, path: 'full', players: results.length, results, counted: results.length, admissions: stored(results), ...extra,
});

test('the target needs the share, the time and no refusal', () => {
  assert.equal(burst([granted(0, 100), granted(1, 2999)]).targetMet, true);
  assert.equal(burst([granted(0, 100), granted(1, 3001)]).targetMet, false);
  const over = burst([granted(0, 100), granted(1, 100), refused(2)]);
  assert.equal(over.targetMet, false);
  assert.deepEqual(over.violations, []);
  assert.deepEqual(over.refusals, [{ step: 'gateway', status: 429, code: 'NATIVE_LOGIN_RATE_LIMITED', count: 1 }]);
});

test('every broken promise is a violation', () => {
  const pair = [granted(0, 1), granted(1, 1)];
  for (const [name, report] of Object.entries({
    'refused inside the budget': burst([granted(0, 1), refused(1)]),
    'failed player': burst([{ ...refused(0), outcome: 'failed', reason: 'transport' }]),
    'invalid grant': burst([{ ...granted(0, 1), valid: false }]),
    'shared grant': burst([pair[0], { ...pair[1], digest: 'd0' }]),
    'missing player': burst(pair, { players: 3 }),
    'no stored admission': burst(pair, { admissions: stored([pair[0]]) }),
    'two admissions of an account': burst(pair, { admissions: stored(pair).map(row => ({ ...row, account_id: 'a0' })) }),
    'refused with an admission': burst([...pair, refused(2)], { admissions: [...stored(pair), { attempt_ref: 'r2', account_id: 'a2' }] }),
    'refused below the budget': burst([pair[0], refused(1), refused(2)]),
    'preparation': burst(pair, { preparation: [{ step: 'token', reason: 'transport' }] }),
  })) assert.equal(report.violations.length, 1, `${name}: ${report.violations}`);
  assert.deepEqual(burst(pair).violations, []);
  // The gateway gave up on an admission that still committed, then the budget refused the repeat.
  const late = refused(1);
  late.records.unshift({ step: 'gateway', ms: 5000, status: 503, kind: 'retry', code: 'NATIVE_LOGIN_UNAVAILABLE' });
  assert.deepEqual(burst([pair[0], late], { admissions: stored(pair) }).violations, []);
});

test('the summary names the target result', () => {
  const text = markdown({ build: 'dev', host: { cpus: 4, memoryMb: 16000 }, bursts: [burst([granted(0, 1)]), burst([granted(0, 1)], { limit: 6, players: 200 })], violations: ['x'] });
  assert.match(text, /\| 2 \| full \| 1 \| 1 \| 0 \| 0 \| 1 \|/);
  assert.match(text, /by budget: 2\/min not measured, 6\/min not met\. Recorded, not asserted yet/);
  assert.match(text, /- FAILED: x/);
});

test('process samples count CPU time and memory', async () => {
  assert.deepEqual(parseStat(`1 (a b) c) S ${Array.from({ length: 30 }, (_, index) => index + 1).join(' ')}`), { ticks: 11 + 12, threads: 17, pages: 21 });
  const stop = sampleProcesses({ self: [process.pid], gone: [2 ** 30] });
  const until = performance.now() + 300;
  while (performance.now() < until) randomBytes(1024);
  await new Promise(resolve => setTimeout(resolve, 250));
  const { self, gone } = stop().processes;
  assert.ok(self.cpuSeconds > 0.1 && self.peakResidentMb > 10 && self.peakProcessCores > 0 && self.processes === 1);
  assert.equal(gone.processes, 0);
});

// A small stand-in with the answers of the portal and the gateway, to run the real edge and load generator.
const worldId = '019a0000-0000-7000-8000-00000000e0b1';
const channelId = '019a0000-0000-7000-8000-00000000c0b1';
const route = { worldId, channelId, host: 'game.example.invalid', port: 7172 };
const csrf = 'c'.repeat(64);

function platform({ budget, privateKey, players }) {
  const seen = { addresses: new Set(), passwords: 0, flaky: new Set() };
  const sessions = new Map();
  const tokens = new Map();
  const tickets = new Map();
  let requests = 0;
  const server = http.createServer(async (request, response) => {
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    const body = Buffer.concat(chunks).toString();
    const url = new URL(request.url, 'https://localhost');
    const cookie = /__Host-oteryn_session=(\w+)/.exec(request.headers.cookie ?? '')?.[1];
    const answer = (status, content = '', headers = {}) => response.writeHead(status, headers).end(content);
    seen.addresses.add(request.headers['x-forwarded-for']);
    const bearer = tokens.get(request.headers.authorization?.slice(7));
    if (url.pathname === '/oauth/authorize' && request.method === 'GET') {
      if (sessions.get(cookie)?.player) {
        const page = consentTemplate.replace('{{ csrf }}', csrf).replace(/\{\{ request\.(\w+) \}\}/g, (_, name) => url.searchParams.get(name).replaceAll('/', '&#x2f;'));
        return answer(200, page);
      }
      const id = randomBytes(8).toString('hex');
      sessions.set(id, { target: request.url });
      return answer(303, '', { location: '/en/login?native_login=1', 'set-cookie': `__Host-oteryn_session=${id}; Secure; Path=/` });
    }
    if (url.pathname === '/en/login' && request.method === 'GET') {
      return answer(200, loginTemplate.replace('/{{ lang }}/login{{ native_query }}{{ report_query }}', '/en/login?native_login=1').replace('{{ csrf }}', csrf));
    }
    if (url.pathname === '/en/login') {
      const input = new URLSearchParams(body);
      const player = players.find(({ email }) => email === input.get('email'));
      if (input.get('_csrf') !== csrf || input.get('password') !== player.password || !request.headers.origin) return answer(403);
      seen.passwords += 1;
      sessions.get(cookie).player = player;
      return answer(302, '', { location: sessions.get(cookie).target });
    }
    if (url.pathname === '/oauth/authorize') {
      const input = new URLSearchParams(body);
      const code = randomBytes(8).toString('hex');
      tokens.set(code, sessions.get(cookie).player);
      return answer(302, '', { location: `${input.get('redirect_uri')}?code=${code}&state=${input.get('state')}` });
    }
    if (url.pathname === '/oauth/token') {
      const token = randomBytes(8).toString('hex');
      tokens.set(token, tokens.get(new URLSearchParams(body).get('code')));
      return answer(200, JSON.stringify({ access_token: token }));
    }
    if (url.pathname.endsWith('/native-characters')) {
      return answer(200, JSON.stringify({ protocol_version: 2, characters: [{ character_id: bearer.characterId, world_id: worldId, name: 'A', availability: 'AVAILABLE' }] }));
    }
    if (url.pathname.endsWith('/tickets')) {
      // The first request of every player fails once with the 503 that the contract names.
      if (!seen.flaky.has(bearer.index)) {
        seen.flaky.add(bearer.index);
        return answer(503);
      }
      const ticket = randomBytes(32).toString('base64url');
      tickets.set(ticket, bearer);
      return answer(200, JSON.stringify({ protocol_version: 1, ticket, expires_in: 60 }));
    }
    const login = JSON.parse(body);
    requests += 1;
    if (requests > budget) {
      return answer(429, JSON.stringify({ protocol_version: 2, error: { code: 'NATIVE_LOGIN_RATE_LIMITED', public_class: 'TEMPORARILY_UNAVAILABLE' }, attempt_ref: login.attempt_ref }), { 'retry-after': '30' });
    }
    const player = tickets.get(login.game_login_ticket);
    const encode = value => Buffer.from(JSON.stringify(value)).toString('base64url');
    const content = `${encode({ alg: 'Ed25519', kid: 'key', typ: 'oteryn-admission+jwt' })}.${encode({
      account_id: player.accountId, character_id: login.character_id, attempt_ref: login.attempt_ref, world_id: worldId, channel_id: channelId,
    })}`;
    return answer(200, JSON.stringify({
      protocol_version: 2, attempt_ref: login.attempt_ref, world_id: worldId, channel_id: channelId,
      endpoint: { host: route.host, port: route.port },
      grant: { profile: 'oteryn-pre-admission-v1', valid_for_seconds: 20, token: `${content}.${sign(null, Buffer.from(content), privateKey).toString('base64url')}` },
    }));
  });
  return { server, seen };
}

test('the load generator walks both paths through the edge', { timeout: 60_000 }, async () => {
  const scratch = mkdtempSync(path.join(tmpdir(), 'login-burst-test-'));
  const children = [];
  const servers = [];
  const start = (file, args = []) => {
    const child = fork(new URL(file, import.meta.url), args);
    children.push(child);
    return child;
  };
  const ask = async (child, message) => {
    child.send(message);
    const [answer] = await once(child, 'message');
    assert.notEqual(answer.type, 'error', answer.name);
    return answer;
  };
  try {
    const [cert, key] = ['cert.pem', 'key.pem'].map(file => path.join(scratch, file));
    execFileSync('openssl', ['req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-nodes', '-keyout', key, '-out', cert,
      '-days', '1', '-subj', '/CN=localhost', '-addext', 'subjectAltName=DNS:localhost'], { stdio: 'ignore' });
    const { publicKey, privateKey } = generateKeyPairSync('ed25519');
    const players = Array.from({ length: 6 }, (_, index) => ({
      index, email: `p${index}@example.invalid`, password: `pass word&${index}`, accountId: `account-${index}`,
      characterId: `character-${index}`, address: `10.20.0.${index + 1}`,
    }));
    const { server, seen } = platform({ budget: 8, privateKey, players });
    const reserved = http.createServer();
    servers.push(server, reserved);
    for (const listener of servers) await once(listener.listen(0, '127.0.0.1'), 'listening');
    const port = reserved.address().port;
    await new Promise(resolve => reserved.close(resolve));

    const edge = start('edge.mjs', [cert, key, `${port}=${server.address().port}`]);
    assert.equal((await once(edge, 'message'))[0].pids.length, 3);
    const generator = start('players.mjs');
    const origin = `https://localhost:${port}`;
    await ask(generator, { type: 'setup', stack: {
      portal: origin, gateway: origin, ca: readFileSync(cert, 'utf8'), clientId: 'client', callback: `${origin}/en/`, route,
      login: { protocol_version: 2 }, ticketRequest: '{"protocol_version":1}',
      admissionKey: { kid: 'key', x: publicKey.export({ format: 'jwk' }).x },
    } });
    const reports = [];
    for (const kind of ['full', 'returning']) {
      assert.deepEqual((await ask(generator, { type: 'load', path: kind, players })).failures, []);
      const { results, load } = await ask(generator, { type: 'go', at: Date.now() + 200 });
      assert.ok(load.loopDelayMaxMs > 0);
      const text = JSON.stringify(results);
      for (const secret of ['pass word', 'Bearer', 'eyJ', '__Host']) assert.equal(text.includes(secret), false);
      reports.push(summarize({ limit: kind === 'full' ? 6 : 2, path: kind, players: 6, results, counted: 0, admissions: stored(results) }));
    }
    assert.deepEqual(reports.map(({ granted, refused, failed, retries, violations }) => ({ granted, refused, failed, retries, violations })), [
      { granted: 6, refused: 0, failed: 0, retries: 6, violations: [] },
      { granted: 2, refused: 4, failed: 0, retries: 0, violations: [] },
    ]);
    assert.deepEqual(Object.keys(reports[0].requestMs).sort(), [
      'approve', 'authorize', 'characters', 'consent page', 'gateway', 'login page', 'password', 'ticket', 'token',
    ]);
    // The browser, the API calls and the gateway call each opened their own connection.
    assert.equal(reports[0].handshakeMs.count, 18);
    assert.equal(seen.passwords, 12);
    assert.deepEqual([...seen.addresses].sort(), players.map(player => player.address));
  } finally {
    for (const child of children) child.kill();
    for (const server of servers) { server.closeAllConnections(); server.close(); }
    rmSync(scratch, { recursive: true, force: true });
  }
});
