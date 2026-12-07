import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { join, relative } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('..', import.meta.url));

function* catalogueFiles(directory) {
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    const path = join(directory, entry.name);
    if (entry.isDirectory()) yield* catalogueFiles(path);
    else if (entry.isFile() && /(?:pl|en)\.(?:ftl|tsv)$/.test(entry.name)) yield path;
  }
}

function placeholders(path) {
  const entries = new Map();
  const fluent = path.endsWith('.ftl');
  let message;
  let variables;
  for (const line of readFileSync(path, 'utf8').split(/\r?\n/)) {
    if (!line.trim() || line.trimStart().startsWith('#')) continue;
    const entry = fluent
      ? /^(-?[a-z][\w-]*)\s*=(.*)$/i.exec(line)
      : /^([^\t]+)\t(.*)$/.exec(line);
    const attribute = fluent && /^\s+\.([a-z][\w-]*)\s*=(.*)$/i.exec(line);
    if (entry || attribute) {
      const [, name, value] = entry || attribute;
      if (entry) message = name;
      variables = new Set();
      entries.set(attribute ? `${message}.${name}` : message, variables);
      collect(value);
    } else {
      collect(line);
    }
  }
  return entries;

  function collect(value) {
    const pattern = fluent ? /\$([a-z][\w-]*)/gi : /\{\s*([a-z][\w-]*)\s*\}/gi;
    for (const [, name] of value.matchAll(pattern)) variables.add(name);
  }
}

test('Polish and English catalogues have matching keys and placeholders', () => {
  // The oteryn-ui Rust parity tests also validate Fluent syntax in Rust CI.
  const files = ['crates', 'bin', 'templates', 'static/design/locales']
    .flatMap(directory => [...catalogueFiles(join(root, directory))]);
  const pairs = new Set(files.map(path => path.replace(/en\.(ftl|tsv)$/, 'pl.$1')));
  assert.ok(pairs.size, 'expected Polish and English catalogues');
  const mismatches = [];
  for (const path of pairs) {
    const englishPath = path.replace(/pl\.(ftl|tsv)$/, 'en.$1');
    const pl = placeholders(path);
    const en = placeholders(englishPath);
    for (const key of new Set([...pl.keys(), ...en.keys()])) {
      if (!pl.has(key) || !en.has(key)) {
        mismatches.push(`${relative(root, path)}:${key}: missing in ${pl.has(key) ? 'en' : 'pl'}`);
        continue;
      }
      const plVariables = pl.get(key);
      const enVariables = en.get(key);
      const plNames = [...plVariables].sort().join(', ');
      const enNames = [...enVariables].sort().join(', ');
      if (plNames !== enNames) {
        mismatches.push(`${relative(root, path)}:${key}: pl=[${plNames}], en=[${enNames}]`);
      }
    }
  }
  assert.deepEqual(mismatches, []);
});
