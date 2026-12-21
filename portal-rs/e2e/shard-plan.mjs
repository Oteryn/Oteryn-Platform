import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

// Per-spec seconds: medians of the en-1440 shards in runs 50774993329, 50838424510
// and 50864067078 (2026-12-21). The test file holds the same medians per test, for
// split files whose tests differ too much for an even share of the file's time.
export const durations = JSON.parse(readFileSync(new URL('./shard-durations.json', import.meta.url), 'utf8'));
export const testDurations = JSON.parse(readFileSync(new URL('./shard-test-durations.json', import.meta.url), 'utf8'));

// Opt in files whose tests can run independently in separate workers. The
// JSON list reporter does not expose suite execution mode.
const perTestFiles = new Set(['specs/routes.spec.mjs', 'mutation/matrix.spec.mjs']);

export function planShards(files, shardCount, measured = durations, measuredTests = testDurations) {
  if (!Number.isInteger(shardCount) || shardCount < 1) {
    throw new Error('Shard count must be a positive integer');
  }

  const samples = Object.values(measured).sort((a, b) => a - b);
  const middle = Math.floor(samples.length / 2);
  const median = (samples[Math.floor((samples.length - 1) / 2)] + samples[middle]) / 2;
  const units = files.flatMap(({ file, tests }) => {
    const seconds = Object.hasOwn(measured, file) ? measured[file] : median;
    // Playwright matches a listed test by the file that declares it, so a file selector
    // misses the tests that a spec imports from another module.
    if (perTestFiles.has(file) || tests.some(test => !test.selector.startsWith(`${file} › `))) {
      return tests.map(test => ({
        selector: test.selector,
        ids: [test.id],
        seconds: Object.hasOwn(measuredTests, test.selector) ? measuredTests[test.selector] : seconds / tests.length,
      }));
    }
    return [{ selector: file, ids: tests.map(test => test.id).sort(), seconds }];
  });
  units.sort((a, b) => b.seconds - a.seconds || (a.selector < b.selector ? -1 : a.selector > b.selector ? 1 : 0));

  const shards = Array.from({ length: shardCount }, () => ({ selectors: [], ids: [], seconds: 0 }));
  for (const { selector, ids, seconds } of units) {
    const shard = shards.reduce((lightest, candidate) =>
      candidate.seconds < lightest.seconds ||
      (candidate.seconds === lightest.seconds && candidate.ids.length < lightest.ids.length)
        ? candidate : lightest,
    );
    shard.selectors.push(selector);
    shard.ids.push(...ids);
    shard.seconds += seconds;
  }

  const assigned = shards.flatMap(shard => shard.ids);
  const unique = new Set(assigned);
  const listed = files.flatMap(file => file.tests.map(test => test.id));
  if (unique.size !== assigned.length || unique.size !== listed.length || listed.some(id => !unique.has(id)) ||
      new Set(units.map(unit => unit.selector)).size !== units.length) {
    throw new Error('Each listed test must be assigned to exactly one shard with an unambiguous selector');
  }
  return shards;
}

function collectTests(suite, path, project) {
  return [
    ...suite.specs.flatMap(spec => spec.tests.map(test => {
      if (test.projectName !== project) {
        throw new Error(`Expected a successful Playwright list for project ${project}`);
      }
      return { id: spec.id, selector: [spec.file, ...path, spec.title].join(' › ') };
    })),
    ...(suite.suites ?? []).flatMap(child => collectTests(child, [...path, child.title], project)),
  ];
}

export function planShard(project, shardIndex, shardCount, report) {
  if (!Number.isInteger(shardIndex) || shardIndex < 1 || shardIndex > shardCount) {
    throw new Error('Shard index must be between 1 and the shard count');
  }
  if (report.errors.length || !report.config.projects.some(config => config.name === project)) {
    throw new Error(`Expected a successful Playwright list for project ${project}`);
  }

  const files = report.suites.map(suite => ({
    file: suite.file,
    tests: collectTests(suite, [], project),
  })).filter(file => file.tests.length);
  const shard = planShards(files, shardCount)[shardIndex - 1];
  if (!shard.ids.length) {
    throw new Error(`No tests assigned to ${project} shard ${shardIndex}/${shardCount}`);
  }
  return shard;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [project, shard] = process.argv.slice(2);
  const [shardIndex, shardCount] = shard.split('/').map(Number);
  const report = JSON.parse(readFileSync(0, 'utf8'));
  const plan = planShard(project, shardIndex, shardCount, report);
  process.stderr.write(`${project} ${shard}: ${plan.ids.length} tests, ${plan.seconds.toFixed(1)} estimated seconds\n`);
  // Playwright skips the comment; the workflow compares its count with the tests that matched.
  process.stdout.write([`# ${plan.ids.length} tests`, ...plan.selectors].join('\n') + '\n');
}
