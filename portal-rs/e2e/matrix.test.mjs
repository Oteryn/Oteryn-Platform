import assert from 'node:assert/strict';
import { test } from 'node:test';
import { loadInventory, matchesNavigationEvidence, matchesRouteEvidence, navigationCase, navigationCoverage,
  profile, projects, routeCase, routeCoverage, routePassedInEveryProject, routeRows } from './matrix.mjs';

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

test('enforcement confirmation retains its refusal probe and requires the staff journey evidence', () => {
  const route = '/{lang}/admin/moderation/enforcement/confirm';
  const probes = routeRows.filter(row => row.route === route);
  assert.deepEqual(probes.map(({ method, status, outcome }) => [method, status, outcome]), [
    ['GET', 404, undefined],
    ['POST', 302, 'confirmed'],
    ['GET', 200, undefined],
    ['POST', 403, undefined],
    ['POST', 302, 'incorrect-password'],
  ]);
  const confirmed = probes.find(row => row.outcome === 'confirmed');
  const wrongPassword = probes.find(row => row.outcome === 'incorrect-password');
  const evidence = [{
    name: 'route-coverage',
    body: Buffer.from(JSON.stringify({ ...confirmed, profile })).toString('base64'),
  }];
  assert.equal(matchesRouteEvidence(evidence, confirmed), true);
  assert.equal(matchesRouteEvidence(evidence, wrongPassword), false);
  const title = 'Staff moderation publishes a password-confirmed Game sanction once';
  assert.equal(routeCase(confirmed), title);
  const entry = { case: title, spec: 'specs/panels/gm-enforce.spec.mjs', status: 'passed', attempts: 1 };
  const results = (changes = {}) => projects.map(project => ({ ...entry, project, ...changes }));
  const passed = cases => routePassedInEveryProject(
    title, confirmed, projects, cases, new Map(cases.map(item => [item, evidence])),
  );
  assert.equal(passed(results()), true);
  assert.equal(passed(results().slice(0, -1)), false);
  assert.equal(passed(results({ spec: 'specs/routes.spec.mjs' })), false);
  assert.equal(passed(results({ attempts: 2 })), false);
});
