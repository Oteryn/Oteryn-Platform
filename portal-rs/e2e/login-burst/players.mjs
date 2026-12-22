// A process of the load generator. It holds the passwords, tokens and grants of its players;
// only timings, codes and digests leave it.
import { createPublicKey } from 'node:crypto';
import { monitorEventLoopDelay, performance } from 'node:perf_hooks';
import { setTimeout as delay } from 'node:timers/promises';
import { now, Player } from './player.mjs';

const preparing = 4;
let stack;
let burst;
// The remembered device of each player, for a later burst.
const devices = new Map();

const handlers = {
  setup(message) {
    const { kid, x } = message.stack.admissionKey;
    stack = {
      ...message.stack, route: { ...message.stack.route, keyId: kid },
      admissionKey: createPublicKey({ key: { kty: 'OKP', crv: 'Ed25519', x }, format: 'jwk' }),
    };
    return { type: 'ready' };
  },

  // A returning client already holds its token: it signs in here, before the clock starts.
  async load({ players, path }) {
    burst = { path, players: players.map(player => new Player(player, stack)) };
    const failures = [];
    if (path === 'returning') {
      const waiting = burst.players.values();
      await Promise.all(Array.from({ length: preparing }, async () => {
        for (const player of waiting) {
          const { outcome, step, reason } = await player.run(stack.device ? ['signIn', 'enroll'] : ['signIn'], now());
          devices.set(player.player.index, player.deviceCredential);
          if (outcome !== 'granted') failures.push({ step, reason });
          player.close();
        }
      }));
      burst.players = burst.players.map(player => Object.assign(new Player(player.player, stack), { accessToken: player.accessToken }));
    }
    if (path === 'device') {
      for (const player of burst.players) player.deviceCredential = devices.get(player.player.index);
    }
    return { type: 'ready', failures };
  },

  async go({ at }) {
    const steps = { full: ['signIn', 'enter'], returning: ['enter'], device: ['enterDevice'] }[burst.path];
    const loop = monitorEventLoopDelay({ resolution: 10 });
    await delay(Math.max(0, at - now()));
    const cpu = process.cpuUsage();
    const started = performance.now();
    loop.enable();
    const results = await Promise.all(burst.players.map(player => player.run(steps, at)));
    loop.disable();
    const elapsedMs = performance.now() - started;
    const { user, system } = process.cpuUsage(cpu);
    for (const [index, result] of results.entries()) {
      const player = burst.players[index];
      result.attemptRef = player.attemptRef;
      if (result.outcome === 'granted') Object.assign(result, player.verifyGrant());
      player.close();
    }
    burst = undefined;
    return {
      type: 'done', results,
      load: { cores: (user + system) / 1000 / elapsedMs, loopDelayP99Ms: loop.percentile(99) / 1e6, loopDelayMaxMs: loop.max / 1e6 },
    };
  },
};

process.on('message', async message => {
  try {
    process.send(await handlers[message.type](message));
  } catch (error) {
    // The message of an unexpected error can quote its input.
    process.send({ type: 'error', name: error.name, code: error.code });
  }
});
process.on('disconnect', () => process.exit());
