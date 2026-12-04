import assert from 'node:assert/strict';
import { once } from 'node:events';
import http from 'node:http';
import { test } from 'node:test';
import { probeStatus } from './probe-status.mjs';

test('readiness accepts a complete response and aborts stalled requests', { timeout: 5000 }, async t => {
  const sockets = new Set();
  let disconnected;
  const server = http.createServer((req, res) => {
    if (req.url === '/ready') {
      res.writeHead(200);
      res.end('ready');
    } else {
      req.socket.once('close', disconnected);
      if (req.url === '/stalled-body') {
        res.writeHead(200);
        res.write('partial response');
      }
    }
  });
  server.on('connection', socket => {
    sockets.add(socket);
    socket.once('close', () => sockets.delete(socket));
  });
  t.after(() => {
    for (const socket of sockets) socket.destroy();
    server.close();
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const options = { host: '127.0.0.1', port: server.address().port, agent: false };

  assert.equal(await probeStatus(http.request, { ...options, path: '/ready' }, AbortSignal.timeout(1000)), 200);
  for (const path of ['/stalled-headers', '/stalled-body']) {
    const closed = new Promise(resolve => { disconnected = resolve; });
    await assert.rejects(
      probeStatus(http.request, { ...options, path }, AbortSignal.timeout(150)),
      { code: 'ABORT_ERR' },
    );
    await closed;
  }
});
