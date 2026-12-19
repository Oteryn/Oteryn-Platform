import { createHash } from 'node:crypto';
import { existsSync, readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, isAbsolute, join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { inventoryDigest, ledgerInventory, sameCapture, validateCapture } from './capture.mjs';

const inventory = ledgerInventory();
const forms = JSON.parse(readFileSync(new URL('./forms.json', import.meta.url)));
// `--results-dir` replays a saved Playwright output directory (results.json and ledger/).
const resultsOption = process.argv.indexOf('--results-dir');
const suppliedDirectory = process.argv[resultsOption + 1];
if (resultsOption >= 0 && (!suppliedDirectory || suppliedDirectory.startsWith('--'))) {
  throw new Error('Supply the Playwright output directory after --results-dir.');
}
const resultsDirectory = resultsOption >= 0 ? resolve(suppliedDirectory)
  : fileURLToPath(new URL('../test-results/', import.meta.url));
const hitDirectory = process.env.PORTAL_E2E_LEDGER_HITS ?? join(resultsDirectory, 'ledger');
const reportDirectory = process.env.PORTAL_E2E_LEDGER_REPORT_DIR ??
  fileURLToPath(new URL('./', import.meta.url));
const selectedClientErrors = new Set([400, 401, 403, 404, 422]);
const rows = new Map();
const ids = new Set();
const key = (...parts) => JSON.stringify(parts);

const evidenceRules = 3;
const resultsFile = resultsOption < 0 && process.env.PLAYWRIGHT_JSON_OUTPUT_FILE ||
  join(resultsDirectory, 'results.json');
let results;
try {
  results = JSON.parse(readFileSync(resultsFile, 'utf8'));
} catch (error) {
  if (error.code === 'ENOENT') {
    throw new Error(`No Playwright JSON results at ${resultsFile}. Rerun Playwright.`);
  }
  throw error;
}
const capture = validateCapture(results.config.metadata?.ledger);
if (capture.inventory !== inventoryDigest()) {
  throw new Error('The route and form inventory does not match the Playwright capture.');
}
const configDirectory = dirname(results.config.configFile);
const passing = new Set();
function collectPassing(suite, parents = []) {
  for (const spec of suite.specs ?? []) {
    const title = [...parents, spec.title].join(' › ');
    const file = relative(configDirectory, resolve(results.config.rootDir, spec.file));
    for (const test of spec.tests) {
      for (const result of test.results) {
        if (result.status === 'passed' && test.expectedStatus === 'passed') {
          passing.add(key(file, title, test.projectName, result.workerIndex, result.retry));
        }
      }
    }
  }
  for (const child of suite.suites ?? []) collectPassing(child, [...parents, child.title]);
}
for (const suite of results.suites) collectPassing(suite);

function row(kind, crate, parts, properties) {
  const index = key(kind, ...parts);
  if (!rows.has(index)) {
    const number = createHash('sha256').update(index).digest().readUIntBE(0, 6);
    const id = `${kind}-${crate}-${number}`;
    if (ids.has(id)) throw new Error(`Duplicate ledger row ID ${id}`);
    ids.add(id);
    rows.set(index, { id, crate, ...properties, evidence: new Map() });
  }
  return rows.get(index);
}

for (const { crate, route, methods } of inventory.routes) {
  for (const method of methods) row('R', crate, [route, method], { method, route });
}

const formIdentity = ({action, method, operation}, button) =>
  operation ? [action, method, button, operation.name, operation.value] : [action, method, button];

for (const form of forms) {
  for (const button of form.buttons) {
    const destination = row('F', form.crate, formIdentity(form, button), {
      method: form.method, route: form.route_pattern, action: form.action, button, templates: [],
      ...(form.operation && { operation: form.operation }),
    });
    const location = `${form.template}:${form.line}`;
    if (!destination.templates.includes(location)) destination.templates.push(location);
  }
}

function observe(destination, hit) {
  if (!destination) return;
  const index = key(hit.actor, hit.credential, hit.status);
  if (!destination.evidence.has(index)) {
    destination.evidence.set(index, { actor: hit.actor, credential: hit.credential, status: hit.status, projects: new Set(), cases: new Map() });
  }
  const evidence = destination.evidence.get(index);
  evidence.projects.add(hit.project);
  const provenance = { spec: hit.spec, test: hit.test, project: hit.project };
  evidence.cases.set(key(hit.spec, hit.test, hit.project), provenance);
}

const hitFiles = existsSync(hitDirectory)
  ? readdirSync(hitDirectory).filter(name => name.endsWith('.jsonl')).sort()
  : [];
if (!hitFiles.length) throw new Error(`No Playwright ledger evidence in ${hitDirectory}`);
for (const file of hitFiles) {
  for (const line of readFileSync(join(hitDirectory, file), 'utf8').split('\n').filter(Boolean)) {
    const hit = JSON.parse(line);
    if (!sameCapture(hit.capture, capture)) throw new Error('Ledger captures do not match the Playwright run.');
    if (hit.recorder_errors) throw new Error('Ledger capture failed. See the Playwright test failure.');
    if (!Object.hasOwn(hit, 'credential')) throw new Error('Ledger capture uses outdated evidence rules. Rerun Playwright.');
    if (hit.status === null || !passing.has(key(hit.spec, hit.test, hit.project, hit.worker, hit.retry))) continue;
    observe(rows.get(key('R', hit.route_pattern, hit.method)), hit);
    if (hit.form_action) {
      for (const button of hit.form_action.buttons) {
        observe(rows.get(key('F', ...formIdentity({ ...hit.form_action, method: hit.method }, button))), hit);
      }
    }
  }
}

function loadRustRows() {
  const manifest = new URL('./nonbrowser.json', import.meta.url);
  if (!existsSync(manifest)) return [];
  const portal = fileURLToPath(new URL('../../', import.meta.url));
  const sourceFiles = new Map();
  const rustIds = new Set();
  return JSON.parse(readFileSync(manifest, 'utf8')).map(({ id, area, tests }) => {
    if (!/^rust-[a-z0-9-]+$/.test(id) || rustIds.has(id) || !area || !tests?.length) {
      throw new Error(`Invalid Rust ledger row: ${id}`);
    }
    rustIds.add(id);
    const evidence = tests.map(({ crate, file, test }) => {
      const location = `${id}: ${crate} ${file} ${test}`;
      if (!crate || !file?.endsWith('.rs') || isAbsolute(file) || file.split('/').includes('..') ||
          !/^[a-zA-Z_][a-zA-Z0-9_]*$/.test(test)) {
        throw new Error(`Invalid Rust test reference for ${location}`);
      }
      if (!sourceFiles.has(file)) {
        const path = resolve(portal, file);
        if (!existsSync(path)) throw new Error(`Missing Rust source for ${location}`);
        const source = readFileSync(path, 'utf8').split(/\r?\n/);
        const declarations = new Map();
        let isTest = false;
        for (const [index, line] of source.entries()) {
          if (/^\s*#\[(?:tokio::)?test(?:\(.*\))?\]\s*$/.test(line)) isTest = true;
          if (/^\s*#\[/.test(line)) continue;
          const declaration = line.match(/^\s*(?:async\s+)?fn\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*\(/);
          if (isTest && declaration) declarations.set(declaration[1], index + 1);
          isTest = false;
        }
        sourceFiles.set(file, declarations);
      }
      const line = sourceFiles.get(file).get(test);
      if (!line) throw new Error(`Rust test not found for ${location}`);
      return { crate, file, line, test };
    });
    return { id, area, kind: 'rust', covered: true, evidence };
  });
}

const rustRows = loadRustRows();
const scope = process.argv.find(arg => arg.startsWith('--rows='));
const selectedIds = scope && new Set(scope.slice('--rows='.length).split(','));
if (selectedIds) {
  if (process.argv.includes('--delta')) throw new Error('A ledger delta requires the full inventory.');
  for (const id of selectedIds) {
    if (!ids.has(id) && !rustRows.some(row => row.id === id)) throw new Error(`Unknown ledger row: ${id}`);
  }
}

const compare = (a, b) => a.localeCompare(b, 'en', { numeric: true });
const result = [...rows.values()].filter(row => !selectedIds || selectedIds.has(row.id)).sort((a, b) =>
  compare(a.crate, b.crate) || compare(a.id, b.id)).map(({ evidence, ...entry }) => ({
  ...entry,
  evidence: [...evidence.values()].sort((a, b) =>
    compare(key(a.actor, a.credential), key(b.actor, b.credential)) || a.status - b.status)
    .map(({ cases, projects, ...hit }) => ({
      ...hit,
      projects: [...projects].sort(),
      cases: [...cases.entries()].sort(([a], [b]) => compare(a, b)).map(([, evidence]) => evidence),
    })),
  hit: evidence.size > 0,
  http_2xx_or_3xx: [...evidence.values()].some(hit => hit.status >= 200 && hit.status < 400),
  http_selected_4xx: [...evidence.values()].some(hit => selectedClientErrors.has(hit.status)),
}));
const unhit = result.filter(entry => !entry.hit);
const selectedRustRows = rustRows.filter(row => !selectedIds || selectedIds.has(row.id));
const totals = {
  rows: result.length,
  hit: result.length - unhit.length,
  unhit: unhit.length,
  unhit_by_crate: Object.fromEntries([...new Set(result.map(entry => entry.crate))]
    .map(crate => [crate, unhit.filter(entry => entry.crate === crate).length])),
  forms_never_submitted: unhit.filter(entry => entry.id.startsWith('F-')).length,
};

const yesNo = value => value ? 'Yes' : 'No';
const code = value => `\`${String(value).replaceAll('|', '\\|').replaceAll('\`', '&#96;')}\``;
const actorLabel = actor => Array.isArray(actor) ? actor.join(' + ') : actor ?? 'unresolved';
const methodAndPath = entry => `${entry.method} ${code(entry.action ?? entry.route)}` +
  (entry.operation ? ` (${code(`${entry.operation.name}=${entry.operation.value}`)})` : '');
const markdown = [
  '# Playwright coverage ledger',
  '',
  `Tested revision \`${capture.revision}\`, run \`${capture.runId}\`.`,
  '',
  `${totals.rows} rows, ${totals.hit} hit, ${totals.unhit} unhit, ${totals.forms_never_submitted} form rows never submitted.`,
  '',
  '| Crate | Unhit |',
  '| --- | ---: |',
  ...Object.entries(totals.unhit_by_crate).map(([crate, count]) => `| ${crate} | ${count} |`),
  '',
  '| ID | Method and path | Submitter | Actors and statuses | HTTP 2xx or 3xx | HTTP 400/401/403/404/422 |',
  '| --- | --- | --- | --- | --- | --- |',
  ...result.map(entry => {
    const evidence = entry.evidence.map(({ actor, credential, status }) =>
      `${actorLabel(actor)} [${credential}] ${status}`).join(', ');
    const submitter = entry.button ? code(`${entry.button.name}=${entry.button.value}`)
      : entry.action ? 'Unnamed' : '—';
    return `| ${entry.id} | ${methodAndPath(entry)} | ${submitter} | ${evidence || '—'} | ${yesNo(entry.http_2xx_or_3xx)} | ${yesNo(entry.http_selected_4xx)} |`;
  }),
  '',
];

if (selectedRustRows.length) {
  markdown.push(
    '',
    '## Rust test evidence',
    '',
    '| ID | Area | Covered by | Crate, source and test function |',
    '| --- | --- | --- | --- |',
    ...selectedRustRows.map(({ id, area, evidence }) => {
      const tests = evidence.map(({ crate, file, line, test }) =>
        `${code(crate)} ${code(`${file}:${line}`)} ${code(test)}`).join('<br>');
      return `| ${id} | ${area} | rust | ${tests} |`;
    }),
    '',
  );
}

if (process.argv.includes('--delta')) {
  const baseline = JSON.parse(readFileSync(join(reportDirectory, 'ledger.json')));
  if (baseline.evidence_rules !== evidenceRules) throw new Error('Regenerate the baseline with the current ledger rules before generating a delta.');
  const baselineCapture = validateCapture(baseline.capture);
  if (baselineCapture.revision !== capture.revision || baselineCapture.runId === capture.runId) {
    throw new Error('The baseline must be a separate Playwright run of the same captured revision.');
  }
  const baselineBrowserRows = baseline.rows.filter(row => row.kind !== 'rust');
  const baselineRowIds = new Set(baselineBrowserRows.map(row => row.id));
  if (baselineCapture.inventory !== capture.inventory ||
      baselineBrowserRows.length !== result.length || baselineRowIds.size !== ids.size ||
      [...baselineRowIds].some(id => !ids.has(id))) {
    throw new Error('The baseline row inventory does not match the current ledger rules and inventory.');
  }
  const baselineIds = new Set(baselineBrowserRows.filter(row => !row.hit).map(row => row.id));
  const gained = result.filter(row => row.hit && baselineIds.has(row.id));
  const stillUnhit = result.filter(row => !row.hit && baselineIds.has(row.id));
  const lines = [
    '# Portal ledger coverage delta',
    '',
    `Tested revision \`${capture.revision}\`, run \`${capture.runId}\`. Baseline run \`${baselineCapture.runId}\`.`,
    '',
    `${gained.length} of ${baselineIds.size} baseline gaps hit by passing tests, including ${gained.filter(row => row.action).length} form rows. ${stillUnhit.length} baseline gaps remain.`,
    '',
    '| Row | Method and path | Principal, credential, and status | Passing test and project |',
    '| --- | --- | --- | --- |',
  ];
  for (const row of gained) {
    for (const { actor, credential, status, cases } of row.evidence) {
      for (const { spec, test, project } of cases) {
        lines.push(`| ${row.id} | ${methodAndPath(row)} | ${code(actorLabel(actor))} [${credential}] ${status} | ${code(spec)} · ${code(test)} · ${code(project)} |`);
      }
    }
  }
  lines.push('', '## Baseline gaps still unhit', '');
  for (const row of stillUnhit) lines.push(`- ${row.id} ${methodAndPath(row)}`);
  writeFileSync(join(reportDirectory, 'DELTA.md'), lines.join('\n') + '\n');
} else {
  const rows = [...result, ...selectedRustRows];
  writeFileSync(join(reportDirectory, 'ledger.json'), JSON.stringify({ evidence_rules: evidenceRules, capture, totals, rows }, null, 2) + '\n');
  writeFileSync(join(reportDirectory, 'LEDGER.md'), markdown.join('\n'));
}

if (process.argv.includes('--gate') && unhit.length) {
  for (const entry of unhit) {
    const button = entry.button ? ` ${entry.button.name}=${entry.button.value}` : '';
    const operation = entry.operation ? ` ${entry.operation.name}=${entry.operation.value}` : '';
    console.error(`${entry.id} ${entry.method} ${entry.action ?? entry.route}${operation}${button}`);
  }
  process.exitCode = 1;
}
