// One player: the calls of the game client from the sign-in to the admission grant.
import { createHash, randomBytes, randomUUID } from 'node:crypto';
import https from 'node:https';
import { performance } from 'node:perf_hooks';
import { setTimeout as delay } from 'node:timers/promises';
import { uuid7 } from '../support/bazaar-game.mjs';
import { CookieJar, postForm, refusal, validGrant } from './wire.mjs';

const requestDeadlineMs = 60_000;
// A 503 that the contract names is repeated unchanged after these pauses, then given up.
const retryPausesMs = [250, 500, 1000, 2000];
const form = 'application/x-www-form-urlencoded';

export const now = () => performance.timeOrigin + performance.now();

// Ends the path of a player. `reason` is a fixed word and never holds answer text.
class Stop extends Error {
  constructor(outcome, step, reason) {
    super(reason);
    Object.assign(this, { outcome, step, reason });
  }
}

export class Player {
  constructor(player, stack) {
    Object.assign(this, { player, stack, records: [], retries: 0 });
    this.jar = new CookieJar();
    // The browser, the client's API calls and its gateway call each open their own connection.
    this.agents = Object.fromEntries(['browser', 'api', 'gateway'].map(name => [name, new https.Agent({
      ca: stack.ca, servername: 'localhost', keepAlive: true, maxSockets: 1,
    })]));
    // The device routes count requests by the address of the socket, so each player has its own.
    if (stack.device) this.agents.device = new https.Agent({
      ca: stack.ca, servername: 'localhost', keepAlive: true, maxSockets: 1, localAddress: player.deviceAddress,
    });
  }

  close() {
    for (const agent of Object.values(this.agents)) agent.destroy();
  }

  #exchange(step, agent, url, { method = 'GET', headers = {}, body } = {}) {
    const target = new URL(url);
    const record = { step };
    const started = performance.now();
    this.records.push(record);
    let connecting = false;
    return new Promise((resolve, reject) => {
      const stop = error => {
        record.ms = performance.now() - started;
        // A new device connection that ends before its handshake got no slot.
        const dropped = agent === 'device' && connecting && record.handshakeMs === undefined && error.name !== 'TimeoutError';
        record.code = error.name === 'TimeoutError' ? 'timeout' : dropped ? 'no_connection' : 'transport';
        reject(new Stop('failed', step, record.code));
      };
      const request = https.request({
        // The address is fixed: a name lookup would queue in the thread pool of this process.
        host: '127.0.0.1', port: target.port, path: target.pathname + target.search, method,
        agent: this.agents[agent], signal: AbortSignal.timeout(requestDeadlineMs),
        headers: {
          host: target.host, 'user-agent': 'OterynLoginBurst/1', 'accept-language': 'en',
          ...(agent !== 'device' && { 'x-forwarded-for': this.player.address }), ...headers,
          ...(body !== undefined && { 'content-length': Buffer.byteLength(body) }),
        },
      }, response => {
        const chunks = [];
        response.on('data', chunk => chunks.push(chunk));
        response.on('error', stop);
        response.on('end', () => {
          record.ms = performance.now() - started;
          record.status = response.statusCode;
          resolve({ status: response.statusCode, headers: response.headers, body: Buffer.concat(chunks).toString(), record });
        });
      });
      request.once('socket', socket => {
        connecting = socket.connecting;
        if (socket.connecting) socket.once('secureConnect', () => { record.handshakeMs = performance.now() - started; });
      });
      request.once('error', stop);
      request.end(body);
    });
  }

  // Sends one step and returns the answer with the expected status. Every other answer
  // is recorded with its code and either repeated or ends the path.
  async #send(step, agent, url, options, status, attemptRef) {
    for (let attempt = 0; ; attempt += 1) {
      let answer;
      try {
        answer = await this.#exchange(step, agent, url, options);
      } catch (error) {
        if (error.reason !== 'no_connection' || attempt === retryPausesMs.length) throw error;
        this.retries += 1;
        await delay(retryPausesMs[attempt]);
        continue;
      }
      if (answer.status === status) return answer;
      const { kind, code } = refusal(step, answer, attemptRef);
      Object.assign(answer.record, { kind, code });
      if (kind === 'budget') throw new Stop('refused', step, code);
      if (kind !== 'retry' || attempt === retryPausesMs.length) throw new Stop('failed', step, code);
      this.retries += 1;
      await delay(retryPausesMs[attempt]);
    }
  }

  async #browser(step, url, status, fields) {
    const headers = { cookie: this.jar.header() };
    if (fields) Object.assign(headers, { origin: this.stack.portal, 'content-type': form });
    const answer = await this.#send(step, 'browser', url, {
      method: fields ? 'POST' : 'GET', headers, ...(fields && { body: new URLSearchParams(fields).toString() }),
    }, status);
    this.jar.store(answer.headers['set-cookie']);
    return answer;
  }

  #location(step, answer, base, path) {
    let target;
    try {
      target = new URL(answer.headers.location, base);
    } catch {
      throw new Stop('failed', step, 'malformed');
    }
    if (target.origin !== new URL(base).origin || target.pathname !== path) throw new Stop('failed', step, 'wrong_redirect');
    return target;
  }

  #form(step, answer, path) {
    const found = postForm(answer.body, path);
    if (!found?.fields._csrf) throw new Stop('failed', step, 'malformed');
    return found;
  }

  #json(step, answer, valid) {
    let value;
    try {
      value = JSON.parse(answer.body);
    } catch { /* handled below */ }
    if (!value || !valid(value)) {
      Object.assign(answer.record, { kind: 'malformed', code: 'unknown_body' });
      throw new Stop('failed', step, 'malformed');
    }
    return value;
  }

  // Step 1: password sign-in and consent in the browser, then the code exchange.
  async signIn() {
    const { portal, clientId, callback } = this.stack;
    const verifier = randomBytes(32).toString('base64url');
    const state = randomUUID();
    const query = new URLSearchParams({
      response_type: 'code', client_id: clientId, redirect_uri: callback, scope: 'game:ticket', state,
      code_challenge: createHash('sha256').update(verifier).digest('base64url'), code_challenge_method: 'S256',
    });
    const signIn = this.#location('authorize',
      await this.#browser('authorize', `${portal}/oauth/authorize?${query}`, 303), portal, '/en/login');
    const login = this.#form('login page', await this.#browser('login page', signIn, 200), '/en/login');
    const accepted = await this.#browser('password', new URL(login.action, portal), 302, {
      ...login.fields, email: this.player.email, password: this.player.password,
    });
    const resumed = this.#location('password', accepted, portal, '/oauth/authorize');
    const consent = this.#form('consent page', await this.#browser('consent page', resumed, 200), '/oauth/authorize');
    const approved = await this.#browser('approve', `${portal}/oauth/authorize`, 302, { ...consent.fields, decision: 'approve' });
    const target = this.#location('approve', approved, callback, new URL(callback).pathname);
    if (target.searchParams.get('state') !== state || !target.searchParams.get('code')) throw new Stop('failed', 'approve', 'malformed');
    const exchanged = await this.#send('token', 'api', `${portal}/oauth/token`, {
      method: 'POST', headers: { 'content-type': form },
      body: new URLSearchParams({
        grant_type: 'authorization_code', client_id: clientId, redirect_uri: callback,
        code: target.searchParams.get('code'), code_verifier: verifier,
      }).toString(),
    }, 200);
    this.accessToken = this.#json('token', exchanged, value => typeof value.access_token === 'string' && value.access_token).access_token;
  }

  // Steps 2 to 4: character list, one-use ticket, admission grant.
  async enter() {
    const { portal, route, ticketRequest } = this.stack;
    const authorization = `Bearer ${this.accessToken}`;
    const listed = await this.#send('characters', 'api', `${portal}/api/v1/game-auth/native-characters`, { headers: { authorization } }, 200);
    this.#json('characters', listed, value => value.protocol_version === 2 && value.characters?.length === 1 &&
      value.characters[0].character_id === this.player.characterId && value.characters[0].world_id === route.worldId &&
      value.characters[0].availability === 'AVAILABLE');
    const issued = await this.#send('ticket', 'api', `${portal}/api/v1/game-auth/tickets`, {
      method: 'POST', headers: { authorization, 'content-type': 'application/json' }, body: ticketRequest,
    }, 200);
    const { ticket } = this.#json('ticket', issued, value =>
      value.protocol_version === 1 && typeof value.ticket === 'string' && /^[A-Za-z0-9_-]{43}$/.test(value.ticket));
    await this.#admit(ticket);
  }

  async #deviceCall(step, route, authorization, body, valid) {
    const answer = await this.#send(step, 'device', `${this.stack.device}/api/v1/game-auth/device-sessions${route}`, {
      method: 'POST', headers: { authorization, 'content-type': 'application/json' }, body: JSON.stringify(body),
    }, 200);
    const value = this.#json(step, answer, found => found.protocol_version === 1 && typeof found.device_credential === 'string' && valid(found));
    // Every answer replaces the credential of the device.
    this.deviceCredential = value.device_credential;
    return value;
  }

  // Remembers this device, while the access token is still unused.
  async enroll() {
    await this.#deviceCall('enroll', '', `Bearer ${this.accessToken}`, { protocol_version: 1, remember_device: true }, () => true);
  }

  // The same steps as enter(), with the remembered device in place of the access token.
  async enterDevice() {
    const body = { protocol_version: 1, client_id: this.stack.clientId };
    const authorization = () => `OterynDevice ${this.deviceCredential}`;
    await this.#deviceCall('device characters', '/native-characters', authorization(), body, value =>
      value.characters?.length === 1 && value.characters[0].character_id === this.player.characterId);
    const { ticket } = await this.#deviceCall('device ticket', '/tickets', authorization(), body, value =>
      typeof value.ticket === 'string' && /^[A-Za-z0-9_-]{43}$/.test(value.ticket));
    // The client needs this connection no longer, so it gives its slot back.
    this.agents.device.destroy();
    await this.#admit(ticket);
  }

  async #admit(ticket) {
    const { gateway, route, login } = this.stack;
    this.attemptRef = uuid7();
    this.admission = await this.#send('gateway', 'gateway', `${gateway}/v1/login`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        ...login, game_login_ticket: ticket, attempt_ref: this.attemptRef,
        character_id: this.player.characterId, channel_id: route.channelId,
      }),
    }, 200, this.attemptRef);
  }

  // Runs steps and returns the outcome. `from` is the common start of the burst.
  async run(steps, from) {
    this.records = [];
    this.retries = 0;
    const marks = { startLagMs: now() - from };
    let end = { outcome: 'granted' };
    try {
      for (const step of steps) {
        await this[step]();
        if (step === 'signIn') marks.signInMs = now() - from;
      }
    } catch (error) {
      if (!(error instanceof Stop)) throw error;
      end = { outcome: error.outcome, step: error.step, reason: error.reason };
    }
    return { index: this.player.index, ...end, ...marks, wholeMs: now() - from, retries: this.retries, records: this.records };
  }

  // Called after the burst, so the signature checks do not compete with it for the CPU.
  verifyGrant() {
    const { route, admissionKey } = this.stack;
    const valid = validGrant(this.admission.body, { player: this.player, attemptRef: this.attemptRef, route, admissionKey });
    const digest = valid && createHash('sha256').update(JSON.parse(this.admission.body).grant.token).digest('hex');
    return { valid, digest };
  }
}
