import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import { fileURLToPath } from 'node:url';

const read = name => JSON.parse(fs.readFileSync(new URL(name, import.meta.url), 'utf8'));
const routeKey = ({ crate, route }) => `${crate} ${route}`;
export const routeCase = row => row.case ?? `route ${row.crate} ${row.route} [${row.method} ${row.actor}]`;
export const navigationCase = row => `registry ${row.section}: destination and shared shell`;
export const routeRows = read('./route-expectations.json').flatMap(({ additionalChecks, journey, ...row }) => {
  const { crate, route } = row;
  const probes = [row, ...(additionalChecks ?? []).map(check => ({ crate, route, ...check }))];
  if (journey) {
    const { additionalChecks: checks, ...primary } = journey;
    const { spec, case: title, actor } = primary;
    probes.push({ crate, route, ...primary },
      ...(checks ?? []).map(check => ({ crate, route, spec, case: title, actor, ...check })));
  }
  return probes;
});
export const profile = 'local';
export const projects = ['pl-1440', 'pl-390', 'en-1440', 'en-390'];

export function loadInventory() {
  const inventory = read('./inventory.json');
  const current = JSON.parse(execFileSync('python3', [
    '-B', fileURLToPath(new URL('./inventory.py', import.meta.url)), '--player-matrix',
  ], { encoding: 'utf8' }));
  const merge = (previous, source, key) => [
    ...new Map([...previous, ...source].map(row => [key(row), row])).values(),
  ];
  return {
    sections: merge(inventory.sections, current.sections, row => row.section),
    routes: merge(inventory.routes, current.routes, routeKey),
    playerRoutes: new Set(current.routes.map(routeKey)),
  };
}

export function routeCoverage(inventory, expected, passed) {
  return inventory.routes.flatMap(row => {
    const key = routeKey(row);
    const rows = expected.filter(item => routeKey(item) === key);
    const probes = inventory.playerRoutes.has(key)
      ? row.methods.flatMap(method => {
        const matches = rows.filter(item => item.method === method);
        return matches.length ? matches : [{ ...row, method }];
      })
      : rows.length ? rows : [row];
    return probes.map(probe => {
      const title = routeCase(probe);
      const covered = typeof probe.actor === 'string' && passed(title, probe);
      return {
        ...row, actor: probe.actor, method: probe.method, status: probe.status,
        reason: probe.reason, case: title, spec: probe.spec ?? 'routes.spec.mjs',
        ...(probe.outcome ? { outcome: probe.outcome } : {}),
        result: covered ? (row.notApplicable ? 'NOT_APPLICABLE' : 'PASS') : 'UNCOVERED',
      };
    });
  }).sort((a, b) => (a.route < b.route ? -1 : a.route > b.route ? 1 : 0)
    || a.crate.localeCompare(b.crate, 'en')
    || (a.method ?? '').localeCompare(b.method ?? '', 'en')
    || (a.actor ?? '').localeCompare(b.actor ?? '', 'en'));
}

export function navigationCoverage(inventory, passed) {
  return inventory.sections.map(row => ({
    ...row,
    result: passed(navigationCase(row), row) ? 'PASS' : 'UNCOVERED',
  }));
}

function matchesEvidence(attachments, name, probe) {
  return attachments?.some(attachment => {
    if (attachment.name !== name || !attachment.body) return false;
    const evidence = JSON.parse(Buffer.from(attachment.body, 'base64').toString());
    return evidence.profile === profile && Object.entries(probe)
      .every(([key, value]) => evidence[key] === value);
  }) ?? false;
}

export function matchesRouteEvidence(attachments, { crate, route, actor, method, status, outcome }) {
  return matchesEvidence(attachments, 'route-coverage', {
    crate, route, actor, method, status, ...(outcome ? { outcome } : {}),
  });
}

export function routePassedInEveryProject(title, probe, projects, cases, evidence) {
  return projects.every(project => cases.some(entry =>
    entry.project === project && entry.case === title && entry.status === 'passed' && entry.attempts === 1
    && (probe.spec ? entry.spec === probe.spec : entry.spec.split('/').at(-1) === 'routes.spec.mjs')
    && matchesRouteEvidence(evidence.get(entry), probe)));
}

export function matchesNavigationEvidence(attachments, { section }) {
  return matchesEvidence(attachments, 'navigation-coverage', { section, actor: 'player' });
}
