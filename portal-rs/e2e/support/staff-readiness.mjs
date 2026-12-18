import { setTimeout as delay } from 'node:timers/promises';

async function responseStatus(request, options, body, signal) {
  const { promise, resolve, reject } = Promise.withResolvers();
  // A closed request can stop emitting events before the signal aborts.
  const onAbort = () => reject(signal.reason);
  signal.addEventListener('abort', onAbort, { once: true });
  try {
    signal.throwIfAborted();
    const req = request({ ...options, signal }, res => {
      res.on('error', reject);
      res.on('end', () => resolve(res.statusCode));
      res.resume();
    });
    req.on('error', reject);
    req.once('upgrade', (_res, socket) => {
      socket.destroy();
      reject(new Error('Unexpected HTTP upgrade in readiness probe'));
    });
    req.setTimeout(5_000, () => req.destroy());
    req.end(body);
    return await promise;
  } finally {
    signal.removeEventListener('abort', onAbort);
  }
}

export async function waitForStaffListener(request, options, { deadline, shutdown, label, expectedStatus, body }) {
  const remaining = () => Math.ceil(deadline - performance.now());
  const notReady = new Error(`${label} not ready`);
  shutdown.throwIfAborted();
  const budget = remaining();
  if (budget <= 0) throw notReady;

  const timeout = new AbortController();
  const signal = AbortSignal.any([shutdown, timeout.signal]);
  const timer = setTimeout(() => timeout.abort(notReady), budget);
  try {
    for (;;) {
      signal.throwIfAborted();
      if (remaining() <= 0) throw notReady;
      const available = await responseStatus(request, options, body, signal)
        .then(code => expectedStatus === undefined || code === expectedStatus, () => false);
      signal.throwIfAborted();
      const retryBudget = remaining();
      if (retryBudget <= 0) throw notReady;
      if (available) return;
      await delay(Math.min(250, retryBudget), undefined, { signal });
    }
  } catch (error) {
    signal.throwIfAborted();
    throw error;
  } finally {
    clearTimeout(timer);
  }
}
