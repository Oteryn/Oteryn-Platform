import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { test } from 'node:test';

test('summarizer publishes only evidence from the matching clean capture', async t => {
  const repo = mkdtempSync(join(tmpdir(), 'portal-qualification-'));
  t.after(() => rmSync(repo, { recursive: true, force: true }));
  const cwd = join(repo, 'portal-rs/e2e');
  const git = (...args) => execFileSync('git', args, { cwd: repo, encoding: 'utf8' }).trim();
  const commit = message => git('-c', 'user.name=Qualification Test', '-c',
    'user.email=qualification@staging.invalid', '-c', 'commit.gpgSign=false', 'commit', '-qm', message);
  const write = (file, value) => writeFileSync(join(cwd, file), JSON.stringify(value));
  const read = file => readFileSync(join(cwd, file), 'utf8');

  for (const file of [
    'summarize.mjs', 'matrix.mjs', 'ledger/capture.mjs', 'inventory.py',
    'mutation/generate.py', 'mutation/field_coverage.py', 'staff_confirmation.py',
  ]) {
    mkdirSync(dirname(join(cwd, file)), { recursive: true });
    copyFileSync(new URL(file, import.meta.url), join(cwd, file));
  }
  const portalMain = join(repo, 'portal-rs/bin/oteryn-portal/src/main.rs');
  mkdirSync(dirname(portalMain), { recursive: true });
  writeFileSync(portalMain, 'fn main() {}\n');
  mkdirSync(join(cwd, 'test-results'));
  writeFileSync(join(cwd, '.gitignore'), 'test-results/\n');
  write('ledger/forms.json', []);
  write('mutation/forms.json', { routes: [] });
  const route = { crate: 'web', route: '/{lang}/example', flags: [], methods: ['GET', 'POST'] };
  const inventory = { routes: [route], sections: [{ section: 'example', path: route.route, crate: route.crate }] };
  write('inventory.json', inventory);
  const writeProbe = {
    ...route, method: 'POST', status: 302, actor: 'player', outcome: 'successful write',
    redirect: '/{lang}/done', spec: 'specs/example.spec.mjs', case: 'submits the example',
  };
  write('route-expectations.json', [{ ...route, method: 'GET', status: 200, actor: 'anonymous' }, writeProbe]);
  const evidenceFiles = ['qualification.json', 'COVERAGE.md', 'REPORT.md'];
  for (const file of evidenceFiles) write(file, 'previous evidence');
  git('init', '-q');
  git('add', '.');
  commit('Captured source');
  const revision = git('rev-parse', 'HEAD');
  const { beginCapture } = await import(join(cwd, 'ledger/capture.mjs'));
  const capture = beginCapture();
  const projects = ['pl-1440', 'pl-390', 'en-1440', 'en-390'];
  const cases = (name, evidence) => {
    const body = Buffer.from(JSON.stringify(evidence)).toString('base64');
    return projects.map(projectName => ({
      projectName, expectedStatus: 'passed',
      results: [{ status: 'passed', duration: 1, attachments: [{ name, body }] }],
    }));
  };
  const save = (ledger, redirect = writeProbe.redirect) => write('test-results/results.json', {
    config: { metadata: { ledger }, projects: projects.map(name => ({ name })) },
    stats: { startTime: '2026-12-01T00:00:00.000Z', duration: 8 },
    suites: [{ specs: [
      {
        title: 'route web /{lang}/example [GET anonymous]', file: 'routes.spec.mjs',
        tests: cases('route-coverage', { ...route, profile: 'local', actor: 'anonymous', method: 'GET', status: 200 }),
      },
      {
        title: writeProbe.case, file: writeProbe.spec,
        tests: cases('journey-route-responses', [{ ...writeProbe, profile: 'local', redirect }]),
      },
      {
        title: 'registry example: destination and shared shell', file: 'navigation.spec.mjs',
        tests: cases('navigation-coverage', { profile: 'local', section: 'example', actor: 'player' }),
      },
    ] }],
  });
  const summarize = (...args) => spawnSync(process.execPath, ['summarize.mjs', ...args], { cwd, encoding: 'utf8' });
  const publish = () => {
    const result = summarize();
    assert.equal(result.status, 0, result.stderr);
  };
  const sourceHash = createHash('sha256');
  const excludedPaths = evidenceFiles.map(file => `portal-rs/e2e/${file}`);
  for (const file of git('ls-files').split('\n').filter(file => !excludedPaths.includes(file))) {
    sourceHash.update(file).update('\0').update(readFileSync(join(repo, file))).update('\0');
  }
  save(capture);
  write('REPORT.md', 'Updated evidence notes');
  publish();
  const published = evidenceFiles.map(read);
  const qualification = JSON.parse(published[0]);
  assert.equal(qualification.testedHead, revision);
  assert.equal(qualification.sourceTreeSha256, sourceHash.digest('hex'));
  assert.equal(qualification.status, 'PASS');
  assert.deepEqual(Object.keys(qualification.projects), projects);
  assert.match(published[1], /Routes covered: 2;.*Registry sections covered: 1\/1/);
  save(capture, '/{lang}/example');
  assert.equal(summarize().status, 1);
  assert.deepEqual(JSON.parse(read('qualification.json')).routes.map(row => row.result), ['PASS', 'UNCOVERED']);
  save(capture);
  publish();
  const refuse = (message, ...args) => {
    const previous = evidenceFiles.map(read);
    const result = summarize(...args);
    assert.equal(result.status, 1, result.stderr);
    assert.match(result.stderr, message);
    assert.deepEqual(evidenceFiles.map(read), previous);
  };

  writeFileSync(join(repo, 'portal-rs/source.txt'), 'Different source\n');
  git('add', 'portal-rs/source.txt');
  commit('Different source with the same inventory');
  refuse(/revision does not match HEAD/);

  git('checkout', '-q', '--detach', revision);
  publish();
  assert.deepEqual(evidenceFiles.map(read), published);

  write('inventory.json', { ...inventory, sections: [] });
  refuse(/inventory does not match the Playwright capture/, 'test-results/results.json');
  git('restore', 'portal-rs/e2e/inventory.json');

  write('route-expectations.json', []);
  refuse(/clean portal-rs source tree/);
  git('restore', 'portal-rs/e2e/route-expectations.json');

  for (const badCapture of [undefined, { ...capture, revision: 'invalid' }]) {
    save(badCapture);
    refuse(/Missing or invalid ledger capture provenance/);
  }
  save({ ...capture, clean: false });
  refuse(/clean checkout at capture time/);
  save(capture);
  publish();
  assert.deepEqual(evidenceFiles.map(read), published);
});
