import { readFileSync } from 'node:fs';
import { expect, test } from '@playwright/test';
import { waitForWikiBudget } from '../helpers.mjs';

const { routes } = JSON.parse(readFileSync(new URL('./routes.json', import.meta.url), 'utf8'));
const heads = new Map(routes.filter(({ listener, method }) => listener === 'public' && method === 'HEAD')
  .map(route => [route.path, route.registrations[0].source]));
// Every OAuth sign-in redirect names a new attempt.
const stable = location => location?.replace(
  /(\?native_login=)[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/, '$1{attempt}');

export async function mirrorHead(request, pattern, target, get, expected = get.status(), headers) {
  const source = heads.get(pattern);
  if (!source) throw new Error(`No HEAD registration for ${pattern}`);
  await test.step(`HEAD ${pattern}`, async () => {
    await waitForWikiBudget(target);
    const head = await request.head(target, { headers, maxRedirects: 0 });
    try {
      expect(head.status(), `HEAD ${target} (${source})`).toBe(expected);
      expect((await head.body()).length).toBe(0);
      if (expected === get.status()) expect(stable(head.headers().location)).toBe(stable(get.headers().location));
    } finally {
      await head.dispose();
    }
  });
}
