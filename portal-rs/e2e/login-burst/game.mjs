// Stands in for the Game producers: Character snapshots, the scope assignment, and the feed
// watermark and runtime report that stay fresh while a burst runs.
import { randomUUID } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import { publishGatewayFixture } from '../harness-gateway.mjs';

// The Character feed takes 600 requests a minute from one producer, watermarks included.
const snapshotGapMs = 125;
// Contract §5.2 asks for a watermark at least every 10 s; a runtime report expires after 15 s.
const heartbeatMs = 4000;
const seconds = () => String(Math.floor(Date.now() / 1000));

export async function startGame(report, { worldId, channelId }) {
  const { projectionAuthority: source_authority } = report;
  const publish = (identity, route, payload) => publishGatewayFixture(report, identity, route, { contract_version: 1, ...payload });
  const scope = { world_id: worldId, channel_id: channelId, assignment_epoch: '1' };
  const started = seconds();
  const runtime = {
    operation: 'ReportRuntimeStatusV1', ...scope, source_authority,
    node_id: randomUUID(), scope_ownership_generation: '1', source_revision: '1',
    decision_identity: 'login-burst', ready: true, published_at: started,
    protocol_major: 1, transport_profile: 1, route_revision: report.seed.route.routeRevision,
    runtime_observation_revision: 'obs.1', ruleset_revision: 'rules.1', content_revision: 'content.1',
    map_revision: 'map.1', world_policy_revision: 'policy.1', offer_revision: 'offer.1',
  };
  const beats = { sent: 0, failed: 0, slowestMs: 0 };
  let last;
  async function beat() {
    const at = seconds();
    // The feed only moves forward, by whole seconds.
    if (at === last) return;
    last = at;
    const from = performance.now();
    await Promise.all([
      publish('lcfa', 'native-account-characters/watermark', {
        operation: 'PublishProjectionWatermarkV1', source_authority, projection_epoch: '1', complete_through: at, observed_at: at,
      }),
      publish('runtime-status', 'native-runtime-status', { ...runtime, observed_at: at }),
    ]);
    beats.slowestMs = Math.max(beats.slowestMs, Math.round(performance.now() - from));
  }

  await publish('scope-assignment', 'native-scope-assignments', {
    operation: 'ReportScopeAssignmentV1', ...scope, ownership_generation: '1',
    node_identity: report.clients['runtime-status'].san, assigned_at: started,
  });

  const stopped = new AbortController();
  // A producer keeps its own rhythm: a slow or refused publication does not delay the next one.
  const timer = setInterval(() => {
    beats.sent += 1;
    beat().catch(() => { beats.failed += 1; });
  }, heartbeatMs);

  return {
    stop() { clearInterval(timer); stopped.abort(); },
    // Reads and restarts the counters, so each burst reports its own heartbeats.
    beats() {
      const seen = { ...beats };
      Object.assign(beats, { sent: 0, failed: 0, slowestMs: 0 });
      return seen;
    },
    async publishCharacters(players) {
      const pending = new Set();
      let failure;
      for (const [index, player] of players.entries()) {
        const sending = publish('lcfa', 'native-account-characters', {
          operation: 'PublishAccountCharactersV1', source_authority, account_id: player.accountId,
          projection_epoch: '1', projection_revision: '1', source_observed_at: seconds(),
          characters: [{ character_id: player.characterId, world_id: worldId, name: player.name, availability: 'AVAILABLE' }],
        }).catch(error => { failure ??= error; }).finally(() => pending.delete(sending));
        pending.add(sending);
        if (pending.size >= 8) await Promise.race(pending);
        if (failure) break;
        if (index + 1 < players.length) await delay(snapshotGapMs, undefined, { signal: stopped.signal });
      }
      await Promise.all(pending);
      if (failure) throw failure;
      await beat();
    },
  };
}
