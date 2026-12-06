import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

// Per-spec seconds from en-1440 in main run 47511746144.
export const durations = JSON.parse(readFileSync(new URL('./shard-durations.json', import.meta.url), 'utf8'));

export function planShards(files, shardCount, measured = durations) {
  if (!Number.isInteger(shardCount) || shardCount < 1) {
    throw new Error('Shard count must be a positive integer');
  }

  const samples = Object.values(measured).sort((a, b) => a - b);
  const middle = Math.floor(samples.length / 2);
  const median = (samples[Math.floor((samples.length - 1) / 2)] + samples[middle]) / 2;
  const specs = files.map(file => ({
    file,
    seconds: Object.hasOwn(measured, file) ? measured[file] : median,
  }));
  specs.sort((a, b) => b.seconds - a.seconds || (a.file < b.file ? -1 : a.file > b.file ? 1 : 0));

  const shards = Array.from({ length: shardCount }, () => ({ files: [], seconds: 0 }));
  for (const { file, seconds } of specs) {
    const shard = shards.reduce((lightest, candidate) =>
      candidate.seconds < lightest.seconds ||
      (candidate.seconds === lightest.seconds && candidate.files.length < lightest.files.length)
        ? candidate : lightest,
    );
    shard.files.push(file);
    shard.seconds += seconds;
  }

  const assigned = shards.flatMap(shard => shard.files);
  const unique = new Set(assigned);
  if (unique.size !== assigned.length || unique.size !== files.length || files.some(file => !unique.has(file))) {
    throw new Error('Each listed spec file must be assigned to exactly one shard');
  }
  return shards;
}

function suiteMatchesProject(suite, project) {
  return suite.specs.every(spec => spec.tests.every(test => test.projectName === project)) &&
    (suite.suites ?? []).every(child => suiteMatchesProject(child, project));
}

export function planShard(project, shardIndex, shardCount, report) {
  if (!Number.isInteger(shardIndex) || shardIndex < 1 || shardIndex > shardCount) {
    throw new Error('Shard index must be between 1 and the shard count');
  }
  if (report.errors.length || !report.config.projects.some(config => config.name === project) ||
      !report.suites.every(suite => suiteMatchesProject(suite, project))) {
    throw new Error(`Expected a successful Playwright list for project ${project}`);
  }

  // The JSON reporter puts file suites at the top level, including nested describes.
  const files = report.suites.map(suite => suite.file);
  const shard = planShards(files, shardCount)[shardIndex - 1];
  if (!shard.files.length) {
    throw new Error(`No tests assigned to ${project} shard ${shardIndex}/${shardCount}`);
  }
  return shard.files;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [project, shard] = process.argv.slice(2);
  const [shardIndex, shardCount] = shard.split('/').map(Number);
  const report = JSON.parse(readFileSync(0, 'utf8'));
  process.stdout.write(planShard(project, shardIndex, shardCount, report).join('\n') + '\n');
}
