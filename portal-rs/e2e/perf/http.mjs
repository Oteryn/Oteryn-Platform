import http from 'node:http';
import https from 'node:https';
import { readFile } from 'node:fs/promises';
import { setTimeout as delay } from 'node:timers/promises';

const timeoutMs = 10_000;
const warmupRounds = 5;

export function fixtureOrigin(value) {
  const origin = new URL(value);
  if (!['http:', 'https:'].includes(origin.protocol) || origin.href !== origin.origin + '/') {
    throw new Error('Expected a bare HTTP(S) fixture origin');
  }
  return origin;
}

export async function transport(target) {
  const origin = fixtureOrigin(target.origin);
  const tls = {};
  for (const option of ['ca', 'cert', 'key']) {
    if (target[option + 'File']) tls[option] = await readFile(target[option + 'File']);
  }
  if (Object.keys(tls).length && origin.protocol !== 'https:') {
    throw new Error('TLS fixture files require HTTPS');
  }
  const client = origin.protocol === 'https:' ? https : http;
  const agent = client === https
    ? new https.Agent({ ...tls, keepAlive: true, rejectUnauthorized: true })
    : new http.Agent({ keepAlive: true });
  return { origin, client, agent };
}

async function prepare(route, origin, count) {
  if (typeof route.path !== 'string') throw new Error('Expected a fixture path');
  const url = new URL(route.path, origin);
  if (url.origin !== origin.origin || !route.path.startsWith('/') ||
      !/^[a-z0-9-]+$/.test(route.name) || !Number.isInteger(route.status) ||
      route.status < 200 || route.status >= 500 || route.status === 429 ||
      (route.contains !== undefined && (typeof route.contains !== 'string' || !route.contains))) {
    throw new Error('Invalid route fixture');
  }
  const body = route.bodyFile ? await readFile(route.bodyFile) : undefined;
  const bodies = route.bodiesFile ? JSON.parse(await readFile(route.bodiesFile, 'utf8')) : undefined;
  if (route.bodiesFile && (body || !Array.isArray(bodies) || bodies.length !== count ||
      bodies.some((entry) => !entry || typeof entry !== 'object' || Array.isArray(entry)))) {
    throw new Error('Expected one JSON request object per warmup and measured round');
  }
  const method = route.method ?? 'GET';
  if (!['GET', 'POST'].includes(method) || (method === 'GET' && (body || bodies))) {
    throw new Error('Expected GET or POST fixture');
  }
  return {
    ...route, url, body, bodies: bodies?.map((entry) => Buffer.from(JSON.stringify(entry))), method,
  };
}

function request({ client, agent }, route, index) {
  const body = route.bodies?.[index] ?? route.body;
  const headers = body ? { 'content-type': 'application/json', 'content-length': body.length } : {};
  const started = performance.now();
  return new Promise((resolve, reject) => {
    const req = client.request(route.url, {
      agent, method: route.method, headers, signal: AbortSignal.timeout(timeoutMs),
    }, async (res) => {
      try {
        const chunks = [];
        for await (const chunk of res) {
          if (route.contains) chunks.push(chunk);
        }
        const elapsed = performance.now() - started;
        if (res.statusCode !== route.status) {
          reject(new Error(`Unexpected HTTP status ${res.statusCode}`));
        } else if (route.contains && !Buffer.concat(chunks).includes(route.contains)) {
          reject(new Error('Fixture response marker missing'));
        } else {
          resolve(elapsed);
        }
      } catch {
        reject(new Error('HTTP response interrupted'));
      }
    });
    req.on('error', () => reject(new Error('HTTP request failed or timed out')));
    req.end(body);
  });
}

export async function measureHttp(target, fixtures, requestsPerSecond, samplesPerRoute) {
  if (!Number.isFinite(requestsPerSecond) || requestsPerSecond <= 0 ||
      !fixtures.length || new Set(fixtures.map(({ name }) => name)).size !== fixtures.length) {
    throw new Error('Expected a positive request rate and unique named routes');
  }
  const connection = await transport(target);
  let scheduleError;
  try {
    const routes = await Promise.all(fixtures.map((route) => prepare(route, connection.origin, samplesPerRoute + warmupRounds)));
    const samples = Object.fromEntries(routes.map(({ name }) => [name, []]));
    const errors = Object.create(null);
    async function sample(route, index) {
      try {
        const elapsed = await request(connection, route, index);
        if (index >= warmupRounds) samples[route.name].push(elapsed);
      } catch (err) {
        errors[route.name] ??= err.message;
      }
    }
    for (let round = 0; round < warmupRounds; round++) {
      for (const route of routes) await sample(route, round);
    }
    if (Object.keys(errors).length) return { samples, errors };

    const spacing = 1000 / requestsPerSecond;
    const started = performance.now();
    const pending = new Set();
    const total = samplesPerRoute * routes.length;
    for (let i = 0; i < total; i++) {
      const due = started + i * spacing;
      while (performance.now() < due) await delay(due - performance.now());
      // Invalidate a run the generator cannot sustain instead of catching up in a burst.
      if (performance.now() - due > Math.min(spacing, 25) || pending.size >= 512) {
        scheduleError = 'Could not sustain the configured dispatch schedule';
        break;
      }
      const promise = sample(routes[i % routes.length], warmupRounds + Math.floor(i / routes.length));
      pending.add(promise);
      void promise.then(() => pending.delete(promise));
    }
    await Promise.all(pending);
    return { samples, errors, scheduleError };
  } finally {
    connection.agent.destroy();
  }
}
