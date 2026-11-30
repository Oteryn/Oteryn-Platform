import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { expect, test } from '../../fixtures.mjs';
import { heading, openPage, ui } from '../checks.mjs';

const productionConfig = new URL('../../../../deploy/oracle/Caddyfile', import.meta.url);

async function freePort() {
  const listener = createServer().listen(0, '127.0.0.1');
  await once(listener, 'listening');
  const { port } = listener.address();
  await new Promise((resolve, reject) => listener.close(error => error ? reject(error) : resolve()));
  return port;
}

test('the Oracle edge serves bilingual maintenance and restores the public portal when cleared', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const binary = process.env.OTERYN_EDGE_CADDY;
  const upstream = process.env.OTERYN_BIND;
  expect(binary, 'set OTERYN_EDGE_CADDY to a local Caddy executable').toBeTruthy();
  expect(upstream, 'use the loopback portal address from local.mjs').toMatch(/^127\.0\.0\.1:\d+$/);

  // Run the deployed maintenance block in Caddy. Adapt its marker directory
  // the same way as deploy/oracle/test_edge_layer4.py.
  const source = await readFile(productionConfig, 'utf8');
  const block = /^\(portal_maintenance\) \{\n[\s\S]*?^\}/m.exec(source)?.[0];
  expect(block, 'deployed portal_maintenance block').toBeDefined();
  expect(block).toContain('root /config');
  const port = await freePort();
  const root = await mkdtemp(join(tmpdir(), 'portal-maintenance-'));
  const marker = join(root, 'portal-maintenance');
  const config = join(root, 'Caddyfile');
  const origin = `http://127.0.0.1:${port}`;
  const path = `${origin}/${lang}/`;
  let edge;
  try {
    await writeFile(config, `{
  admin off
  auto_https off
}

${block.replace('root /config', `root "${root}"`)}

${origin} {
  import portal_maintenance
  reverse_proxy ${upstream}
}
`);
    edge = spawn(binary, ['run', '--config', config, '--adapter', 'caddyfile'], {
      cwd: root,
      env: { PATH: process.env.PATH, XDG_CONFIG_HOME: root, XDG_DATA_HOME: root },
      stdio: ['ignore', 'ignore', 'pipe'],
    });
    let stderr = '';
    edge.stderr.setEncoding('utf8').on('data', chunk => { stderr += chunk; });
    await once(edge, 'spawn');
    await expect.poll(async () => {
      if (edge.exitCode !== null) throw new Error(`Caddy exited (${edge.exitCode}): ${stderr}`);
      try {
        const response = await page.request.get(path, { timeout: 1000 });
        return await response.text();
      } catch {
        return '';
      }
    }).toContain('id="portal-header"');
    await openPage(page, lang, path);
    await heading(page, ui(lang)['home-link']);

    await writeFile(marker, '');
    // The deployed interstitial has both languages, with Polish as the
    // document language and the English copy marked on its own section.
    const maintenance = await openPage(page, 'pl', path, 503);
    expect(maintenance.headers()['retry-after']).toBe('300');
    expect(maintenance.headers()['content-language']).toBe('pl, en');
    await expect(page).toHaveURL(path);
    const main = page.getByRole('main');
    await expect(main.getByRole('heading', { level: 1 })).toHaveText('Przerwa techniczna');
    await expect(main).toContainText('Aktualizujemy portal Oteryn. Spróbuj ponownie za kilka minut.');
    const english = main.locator('section[lang=en]');
    await expect(english.getByRole('heading', { level: 2 })).toHaveText('Scheduled maintenance');
    await expect(english).toContainText('We are updating the Oteryn portal. Please try again in a few minutes.');
    await expect(page.locator('#portal-header')).toHaveCount(0);

    await rm(marker);
    const restored = await openPage(page, lang, path);
    expect(restored.headers()['retry-after']).toBeUndefined();
    await heading(page, ui(lang)['home-link']);
    await expect(page.locator('#portal-header')).toHaveCount(1);
  } finally {
    if (edge?.pid && edge.exitCode === null && edge.signalCode === null) {
      const stopped = once(edge, 'exit');
      edge.kill('SIGTERM');
      await stopped;
    }
    await rm(root, { recursive: true, force: true });
  }
});
