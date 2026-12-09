import { readFileSync } from 'node:fs';
import { expect, test } from '@playwright/test';
import { matchedRouteHeader } from '../sec-headers/registrations.mjs';
import { actorDefinitions, openActor } from './actors.mjs';

const { roles } = JSON.parse(readFileSync(new URL('./routes.json', import.meta.url)));
const cases = JSON.parse(readFileSync(new URL('./actor-cases.json', import.meta.url)));
const definitions = new Map(actorDefinitions(roles).map(definition => [definition.key, definition]));
const routes = new Map();
for (const row of cases) {
  if (!routes.has(row.path)) routes.set(row.path, []);
  routes.get(row.path).push(row);
}

for (const [path, probes] of routes) {
  test.describe(`generated authorization ${path}`, () => {
    for (const actor of new Set(probes.map(row => row.actor))) {
      test(actor, async ({}, { project }) => {
        const { locale } = project.metadata;
        const target = path.replaceAll(/\{(?:lang|language|locale|code)\}/g, locale);
        const { request } = await openActor(locale, definitions.get(actor));
        try {
          for (const row of probes.filter(probe => probe.actor === actor)) {
            await test.step(`${row.method} ${target}`, async () => {
              const response = await request.fetch(target, { method: row.method, maxRedirects: 0 });
              try {
                expect(response.status(), `${row.expectation} (${row.source})`).toBe(row.status);
                expect(response.headers()[matchedRouteHeader]).toBe(path);
                if (row.method === 'HEAD') expect((await response.body()).length).toBe(0);
              } finally {
                await response.dispose();
              }
            });
          }
        } finally {
          await request.dispose();
        }
      });
    }
  });
}
