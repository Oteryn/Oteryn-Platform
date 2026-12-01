export const projects = ['pl', 'en'].flatMap(locale => [1440, 390].map(width => ({
  name: `${locale}-${width}`,
  use: { locale, viewport: { width, height: 900 } },
  metadata: { locale },
})));

export const routeTitle = ({crate, route, method, actor, profile = 'local'}) =>
  `route ${crate} ${method} ${route} [${actor}, ${profile}]`;
export const sectionTitle = ({section}) => `registry ${section}: destination and shared shell`;

const routeKey = ({crate, route, method}) => JSON.stringify([crate, route, method]);
const projectNames = projects.map(project => project.name);

// These controls depend on the fixture profile. Treating them as optional
// expectation rows would allow a run with the entire disabled profile omitted.
const offProfileMethods = new Map([
  ['/{lang}/atlas/{floor}/{x}/{y}', ['GET']],
  ['/{lang}/atlas/bestiary/{character}', ['GET']],
  ['/{lang}/account/hunts/journal/{character}', ['GET']],
  ['/{lang}/atlas/places/participation', ['GET', 'POST']],
  ['/{lang}/account/journal/reminders', ['GET', 'POST', 'DELETE']],
  ['/journal-reminders/worker.js', ['GET']],
  ['/{lang}/account/journal/reports/email', ['POST']],
  ['/admin/world', ['GET', 'POST']],
  ['/admin/world/catalog/authorize', ['POST']],
]);

const requiredLocalReaders = new Map([
  ['/{lang}/atlas/bestiary', ['anonymous', 'player']],
  ['/admin/hunt-journal', ['staff', 'player-mfa']],
  ['/{lang}/account/journal/status', ['staff', 'player']],
  ['/{lang}/account/journal/reminders', ['anonymous', 'player']],
  ['/{lang}/account/journal/reports/weekly-note', ['anonymous', 'player']],
  ['/{lang}/account/journal/reports/weekly-note/export', ['anonymous', 'player']],
  ['/admin/wiki/game-evidence', ['staff', 'player-mfa']],
]);

const requiredForms = new Map([
  ['/{lang}/account/journal', ['/{lang}/account/journal']],
  ['/{lang}/account/journal/reports/weekly-note', ['/{lang}/account/journal/reports/weekly-note']],
  ['/{lang}/atlas/places', ['/{lang}/atlas/places/participation']],
  ['/admin/wiki/articles/create', ['/admin/wiki/articles']],
]);

export function formsFor({route, method, actor, status, profile = 'local'}) {
  return method === 'GET' && actor !== 'anonymous' && status === 200 && profile === 'local'
    ? requiredForms.get(route) ?? [] : [];
}

function passed(cases, test, project, attachment, expected) {
  const matches = cases.filter(row => row.project === project && row.case === test.case
    && row.spec === test.spec);
  if (matches.length !== 1) return false;
  const [row] = matches;
  if (row.expected !== 'passed' || row.status !== 'passed' || row.attempts !== 1) return false;
  return (row.evidence[attachment] ?? []).some(actual =>
    Object.entries(expected).every(([key, value]) => actual[key] === value));
}

export function reconcile(inventory, expectations, cases) {
  const registrations = inventory.routes.flatMap(row =>
    row.methods.map(method => ({...row, method})));
  const mounted = new Set(registrations.map(routeKey));
  const invalid = expectations.filter(row => !mounted.has(routeKey(row)));
  const byMethod = new Map();
  const titles = new Set();
  for (const row of expectations) {
    if (!['local','feature-off'].includes(row.profile ?? 'local')
        || !['player','player-mfa','staff','anonymous'].includes(row.actor)) {
      throw new Error(`Unknown route actor/profile: ${routeTitle(row)}`);
    }
    const title = routeTitle(row);
    if (titles.has(title)) throw new Error(`Duplicate route expectation: ${title}`);
    titles.add(title);
    const key = routeKey(row);
    if (!byMethod.has(key)) byMethod.set(key, []);
    byMethod.get(key).push(row);
  }

  const routes = registrations.flatMap(row => {
    const expectations = byMethod.get(routeKey(row)) ?? [];
    const readers = row.method === 'GET' ? requiredLocalReaders.get(row.route) : undefined;
    const required = (readers ?? [undefined]).map(actor => ({profile:'local', actor}));
    if (offProfileMethods.get(row.route)?.includes(row.method)) required.push({profile:'feature-off'});
    const uncovered = required
      .filter(({profile, actor}) => !expectations.some(row =>
        (row.profile ?? 'local') === profile && (!actor || row.actor === actor)))
      .map(condition => ({...row, ...condition, reason:'Missing method expectation', result:'UNCOVERED'}));
    return [...uncovered, ...expectations.map(expected => {
      const {actor, status, reason, profile = 'local'} = expected;
      const identity = {crate: row.crate, route: row.route, method: row.method, actor, status, profile};
      const test = {case: routeTitle(expected), spec: 'specs/routes.spec.mjs'};
      const covered = projectNames.every(project =>
        passed(cases, test, project, 'route-coverage', identity) &&
        formsFor(expected).every(action => passed(cases, test, project, 'form-csrf', {
          method: 'POST', action, actor, profile, status: 403,
        })));
      return {...row, ...identity, reason, case: test.case,
        result: covered ? (row.notApplicable ? 'NOT_APPLICABLE' : 'PASS') : 'UNCOVERED'};
    })];
  });

  const sections = inventory.sections.map(row => {
    const test = {case: sectionTitle(row), spec: 'specs/navigation.spec.mjs'};
    const result = projectNames.every(project => passed(cases, test, project, 'registry-coverage',
      {section: row.section, path: row.path, actor: 'player', profile: 'local'})) ? 'PASS' : 'UNCOVERED';
    return {...row, case: test.case, result};
  });
  return {routes, sections, invalid};
}
