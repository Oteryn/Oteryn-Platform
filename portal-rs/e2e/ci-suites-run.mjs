// Runs profiles from ci-suites.mjs one after another, each on its own disposable stack:
//   node ci-suites-run.mjs <profile name>... | --leg <name> | --matrix
// Needs PORTAL_E2E_ADMIN_DATABASE_URL and an absolute PORTAL_E2E_BINARY.
import { appendFileSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { legs, profiles } from './ci-suites.mjs';
import { runNode, startLauncher } from './support/launcher.mjs';
import { listTests, reportTests, runProblems } from './support/playwright-report.mjs';

const redact = text => text
  .replace(/postgres(ql)?:\/\/[^\s"']+/g, 'postgres://REDACTED')
  .replace(/\b[a-f0-9]{64}\b/gi, 'REDACTED');

function printLogs(directory) {
  for (const entry of readdirSync(directory, { recursive: true, withFileTypes: true })) {
    if (!entry.isFile() || !entry.name.endsWith('.log')) continue;
    const file = path.join(entry.parentPath, entry.name);
    const lines = readFileSync(file, 'utf8').trimEnd().split('\n').slice(-60).join('\n');
    if (lines) console.log(`== ${path.relative(directory, file)}\n${redact(lines)}`);
  }
}

async function runProfile(profile) {
  const scratch = mkdtempSync(path.join(tmpdir(), 's-'));
  const results = path.join(scratch, 'results.json');
  const env = {
    ...process.env, ...profile.env,
    TMPDIR: scratch,
    PORTAL_E2E_CHROMIUM_HOME: scratch,
    PLAYWRIGHT_JSON_OUTPUT_FILE: results,
    // Commands with their own scratch keep their logs in ours, for printLogs.
    PORTAL_E2E_KEEP_LOGS: '1',
  };
  // Playwright empties its output directory first, so each profile gets its own.
  const output = path.join(import.meta.dirname, 'test-results', profile.name.replaceAll(' ', '-'));
  const options = ['--reporter=list,json', ...profile.privateOutput ? [] : ['--output', output]];
  const started = Date.now();
  const found = [];
  let listed = [];
  let passed = 0;
  try {
    listed = await listTests(profile);
    let code;
    if (profile.command) {
      code = await runNode([...profile.command, ...options], env);
    } else {
      const local = path.join(scratch, 'local');
      mkdirSync(local, { mode: 0o700 });
      const launcher = await startLauncher(
        (profile.launch ?? ['local.mjs']).map(value => value === '$PORTAL_E2E_BINARY' ? env.PORTAL_E2E_BINARY : value),
        { env: { ...env, PORTAL_E2E_SCRATCH: local, PORTAL_E2E_OUT: path.join(scratch, 'harness') }, log: path.join(scratch, 'launcher.log') },
      );
      try {
        code = await runNode(['run.mjs', launcher.env, 'test', '--config', profile.config, ...profile.args ?? [], ...options],
          { ...process.env, PLAYWRIGHT_JSON_OUTPUT_FILE: results });
        if (!launcher.running()) found.push('the stack stopped during the run');
      } finally {
        await launcher.stop();
      }
    }
    if (code !== 0) found.push(`exit code ${code}`);
    const report = JSON.parse(readFileSync(results, 'utf8'));
    passed = reportTests(report).filter(({ status }) => status === 'expected').length;
    found.push(...runProblems(listed, report));
  } catch (error) {
    found.push(error.message);
  }
  const line = `${profile.name}: listed=${listed.length} passed=${passed} failed=${listed.length - passed} seconds=${Math.round((Date.now() - started) / 1000)}`;
  console.log(line);
  for (const problem of found) console.log(redact(problem));
  if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${found.length ? 'FAILED ' : ''}${line}\n\n`);
  if (found.length) {
    printLogs(scratch);
    console.log(`Private logs: ${scratch}`);
  } else {
    rmSync(scratch, { recursive: true, force: true });
  }
  return found.length === 0;
}

const args = process.argv.slice(2);
if (args[0] === '--matrix') {
  console.log(JSON.stringify({ include: Object.keys(legs).filter(leg => leg === 'login-burst').map(leg => ({ leg })) }));
} else if (args[0] === '--leg' && args[1] === 'login-burst') {
  // Measurement branch: this leg compares several settings of one build.
  await import('./login-burst/limits/run.mjs');
} else {
  const names = args[0] === '--leg' ? legs[args[1]] : args;
  const selected = names?.map(name => profiles.find(profile => profile.name === name));
  if (!selected?.length || selected.includes(undefined)) throw new Error('Name profiles or one leg from ci-suites.mjs');
  // Report every profile of the leg before failing it.
  for (const profile of selected) {
    if (!await runProfile(profile)) process.exitCode = 1;
  }
}
