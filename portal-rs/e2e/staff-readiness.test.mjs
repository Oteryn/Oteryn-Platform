import assert from 'node:assert/strict';
import { once } from 'node:events';
import http from 'node:http';
import { test } from 'node:test';
import { waitForStaffListener } from './support/staff-readiness.mjs';

async function listen(t, handler) {
  const server = http.createServer(handler).listen(0, '127.0.0.1');
  t.after(() => {
    server.close();
    server.closeAllConnections();
  });
  await once(server, 'listening');
  return { host: '127.0.0.1', port: server.address().port, path: '/health' };
}

async function streamingResponse(t) {
  const started = Promise.withResolvers();
  const closed = Promise.withResolvers();
  const options = await listen(t, (_req, res) => {
    res.write('streaming\n');
    const interval = setInterval(() => res.write('streaming\n'), 10);
    const finish = setTimeout(() => res.end(), 1_000);
    res.once('close', () => {
      clearInterval(interval);
      clearTimeout(finish);
      closed.resolve(res.writableEnded);
    });
    started.resolve();
  });
  return { options, started: started.promise, closed: closed.promise };
}

test('Staff Console closes a streaming readiness probe at the deadline', { timeout: 5_000 }, async t => {
  const { options, closed } = await streamingResponse(t);
  await assert.rejects(waitForStaffListener(http.request, options, {
    deadline: performance.now() + 250, shutdown: t.signal, label: 'native admission listener', expectedStatus: 200,
  }), { message: 'native admission listener not ready' });
  assert.equal(await closed, false, 'the client closed the connection while the server was still streaming');
});

test('Staff Console closes a streaming readiness probe on shutdown', { timeout: 5_000 }, async t => {
  const { options, started, closed } = await streamingResponse(t);
  const shutdown = new AbortController();
  const reason = new Error('harness stopped');
  const readiness = assert.rejects(waitForStaffListener(http.request, options, {
    deadline: performance.now() + 10_000, shutdown: shutdown.signal, label: 'public listener',
  }), error => error === reason);
  await started;
  shutdown.abort(reason);
  await readiness;
  assert.equal(await closed, false, 'shutdown closed the connection while the server was still streaming');
});

test('Staff Console retries a non-ready status and accepts a completed ready response', { timeout: 5_000 }, async t => {
  let requests = 0;
  const options = await listen(t, (_req, res) => {
    res.writeHead(++requests === 1 ? 503 : 200).end();
  });
  await waitForStaffListener(http.request, options, {
    deadline: performance.now() + 2_000, shutdown: t.signal, label: 'gateway listener', expectedStatus: 200,
  });
  assert.equal(requests, 2);
});
