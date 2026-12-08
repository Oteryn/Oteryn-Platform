import assert from 'node:assert/strict';
import { test } from 'node:test';
import { loadInventory, matchesNavigationEvidence, matchesRouteEvidence, navigationCase, navigationCoverage,
  profile, routeCase, routeCoverage, routeRows } from './matrix.mjs';

test('qualification rejects missing route or navigation cases and mismatched evidence', () => {
  const inventory = loadInventory();
  const completeEvidence = (title, probe) => title === routeCase(probe);
  const covered = routeCoverage(inventory, routeRows, completeEvidence);
  // Existing routes without browser expectations must still be reported as uncovered.
  const declaredCases = new Set(routeRows.map(routeCase));
  for (const row of covered) {
    assert.equal(row.result === 'UNCOVERED', !declaredCases.has(row.case), row.case);
  }
  for (const [crate, route, checks] of [
    ['admin', '/console/agents', [['GET', 'game_master_senior', 200], ['GET', 'staff', 403], ['POST', 'game_master_senior', 403]]],
    ['admin', '/console/analytics-catalog', [['GET', 'game_master_senior', 200], ['GET', 'staff', 403], ['POST', 'game_master_senior', 403]]],
    ['store', '/{lang}/shop/history/redemptions', [['GET', 'player', 200]]],
  ]) {
    assert.deepEqual(
      covered.filter(row => row.crate === crate && row.route === route)
        .map(row => [row.method, row.actor, row.status, row.result]),
      checks.map(check => [...check, 'PASS']),
      route,
    );
  }

  const omitted = routeRows.filter(row => row.route !== '/{lang}/atlas/bestiary'
    && !(row.route === '/atlas/private-markers' && row.method === 'POST'));
  const failed = routeCoverage(inventory, omitted, completeEvidence)
    .filter(row => row.result === 'UNCOVERED');
  const previouslyUncovered = new Set(covered.filter(row => row.result === 'UNCOVERED').map(row => row.case));
  assert.deepEqual(failed.filter(row => !previouslyUncovered.has(row.case))
    .map(({ route, method }) => [route, method]).sort(), [
    ['/atlas/private-markers', 'POST'],
    ['/{lang}/atlas/bestiary', 'GET'],
  ]);
  assert.deepEqual(new Set(failed.filter(row => previouslyUncovered.has(row.case)).map(row => row.case)),
    previouslyUncovered);

  const probe = routeRows.find(row => row.route === '/atlas/private-markers' && row.method === 'POST');
  const attachments = (changes = {}) => [{
    name: 'route-coverage',
    body: Buffer.from(JSON.stringify({ ...probe, profile, ...changes })).toString('base64'),
  }];
  assert.equal(matchesRouteEvidence(attachments(), probe), true);
  for (const changes of [{ method: 'GET' }, { actor: 'staff' }, { profile: 'disabled' }, { status: 200 }]) {
    assert.equal(matchesRouteEvidence(attachments(changes), probe), false);
  }

  const missingSection = 'weekly-notes';
  const navEvidence = (title, row) => title === navigationCase(row)
    && row.section !== missingSection;
  const navigation = navigationCoverage(inventory, navEvidence);
  assert.deepEqual(navigation.filter(row => row.result === 'UNCOVERED').map(row => row.section),
    [missingSection]);
  assert.ok(!navigation.some(row => row.section === 'atlas-bestiary'));
  for (const section of ['account-dashboard', 'item-journal', 'player-journal', 'wiki-places']) {
    assert.ok(navigation.some(row => row.section === section && row.result === 'PASS'), section);
  }
  const navProbe = { section: missingSection };
  const navAttachment = (actor) => [{
    name: 'navigation-coverage',
    body: Buffer.from(JSON.stringify({ ...navProbe, profile, actor })).toString('base64'),
  }];
  assert.equal(matchesNavigationEvidence(navAttachment('player'), navProbe), true);
  assert.equal(matchesNavigationEvidence(navAttachment('staff'), navProbe), false);
});
