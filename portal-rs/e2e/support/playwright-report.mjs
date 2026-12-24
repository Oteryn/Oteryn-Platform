// Reads Playwright JSON reports: one entry per test and project.
import { execFile } from 'node:child_process';
import { mkdtemp, rm } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { promisify } from 'node:util';

const e2e = path.resolve(import.meta.dirname, '..');
const run = promisify(execFile);

export function reportTests({ suites }) {
  // The outermost suite is the file, which each test names itself.
  const walk = (suite, groups) => [
    ...(suite.specs ?? []).flatMap(({ title, file, line, tests }) => tests.map(({ projectName, status, results }) => ({
      id: `[${projectName}] ${file}:${line} ${[...groups, title].join(' › ')}`,
      file, status,
      error: results.findLast(result => result.error)?.error.message,
    }))),
    ...(suite.suites ?? []).flatMap(child => walk(child, [...groups, child.title])),
  ];
  return suites.flatMap(suite => walk(suite, []));
}

// Lists the tests that a config selects, without starting a stack.
export async function listReport({ config, args = [], listEnv }) {
  const env = { ...process.env, ...listEnv };
  delete env.PLAYWRIGHT_JSON_OUTPUT_FILE;
  // Playwright writes its shared transform cache without locking: a listing that
  // runs beside another one can read a file the other has only begun to write.
  env.PWTEST_CACHE_DIR = await mkdtemp(path.join(os.tmpdir(), 'playwright-list-'));
  try {
    const { stdout } = await run(process.execPath, [
      'node_modules/@playwright/test/cli.js', 'test', '--config', config, ...args, '--list', '--reporter=json',
    ], { cwd: e2e, env, maxBuffer: 256 << 20 });
    return JSON.parse(stdout);
  } finally {
    await rm(env.PWTEST_CACHE_DIR, { recursive: true, force: true });
  }
}

export async function listTests(profile) {
  return reportTests(await listReport(profile)).map(({ id }) => id);
}

// Compares a finished run with an independent listing: every listed test ran and passed.
export function runProblems(listed, report) {
  const ran = reportTests(report);
  const ids = new Set(ran.map(({ id }) => id));
  const expected = new Set(listed);
  return [
    ...(listed.length === 0 ? ['the listing has no tests'] : []),
    ...(ran.length !== listed.length ? [`listed ${listed.length} tests, reported ${ran.length}`] : []),
    ...report.errors.map(({ message }) => `error: ${message}`),
    ...listed.filter(id => !ids.has(id)).map(id => `missing: ${id}`),
    ...ran.filter(({ id }) => !expected.has(id)).map(({ id }) => `not listed: ${id}`),
    ...ran.filter(({ status }) => status !== 'expected')
      .map(({ id, status, error }) => `${status}: ${id}${error ? `\n  ${error}` : ''}`),
  ];
}
