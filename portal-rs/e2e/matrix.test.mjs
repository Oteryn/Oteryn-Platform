import assert from 'node:assert/strict';
import { test } from 'node:test';
import { loadInventory, matchesNavigationEvidence, matchesRouteEvidence, navigationCase, navigationCoverage,
  profile, routeCase, routeCoverage, routeRows } from './matrix.mjs';

test('qualification rejects missing route or navigation cases and mismatched evidence', () => {
  const inventory = loadInventory();
  const completeEvidence = (title, probe) => title === routeCase(probe);
  assert.deepEqual(routeCoverage(inventory, routeRows, completeEvidence)
    .filter(row => row.result === 'UNCOVERED'), []);

  const omitted = routeRows.filter(row => row.route !== '/{lang}/atlas/bestiary'
    && !(row.route === '/atlas/private-markers' && row.method === 'POST'));
  const failed = routeCoverage(inventory, omitted, completeEvidence)
    .filter(row => row.result === 'UNCOVERED');
  assert.deepEqual(failed.map(({ route, method }) => [route, method]), [
    ['/atlas/private-markers', 'POST'],
    ['/{lang}/atlas/bestiary', 'GET'],
  ]);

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
