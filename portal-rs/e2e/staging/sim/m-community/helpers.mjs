import { randomBytes, randomUUID } from 'node:crypto';
import { test as base, expect } from '@playwright/test';
import { downloadsOrigin, origin } from './targets.mjs';

function accessHeaders() {
  const id = process.env.STAGING_CF_ACCESS_CLIENT_ID;
  const secret = process.env.STAGING_CF_ACCESS_CLIENT_SECRET;
  if (Boolean(id) !== Boolean(secret)) {
    throw new Error('Set both staging Access credentials together');
  }
  return id ? { 'CF-Access-Client-Id': id, 'CF-Access-Client-Secret': secret } : {};
}

export const test = base.extend({
  context: async ({ context }, use) => {
    const access = accessHeaders();
    await context.route('**/*', async route => {
      const request = route.request();
      if (new URL(request.url()).origin !== origin) {
        if (request.isNavigationRequest() && request.resourceType() === 'document') {
          await route.abort();
        } else {
          await route.continue();
        }
        return;
      }

      try {
        // Return each redirect to the browser before attaching Access headers again.
        const response = await route.fetch({
          headers: { ...await request.allHeaders(), ...access },
          maxRedirects: 0,
          timeout: 15_000,
        });
        try {
          await route.fulfill({ response });
        } finally {
          await response.dispose();
        }
      } catch {
        await route.abort();
      }
    });
    await use(context);
  },
});

export { expect, origin };

test.beforeAll(() => {
  if (!origin) throw new Error('Set STAGING_PORTAL_URL to the deployed staging portal origin');
  accessHeaders();
});

async function send(client, path, { method = 'GET', form, headers = {}, target = origin } = {}) {
  const url = new URL(path, target);
  if (url.origin !== target || ![origin, downloadsOrigin].includes(target)) {
    throw new Error('Request must target a configured staging origin');
  }
  try {
    return await client.fetch(url.href, {
      method,
      headers: { ...headers, ...accessHeaders() },
      ...(form === undefined ? {} : { form }),
      maxRedirects: 0,
      timeout: 12_000,
    });
  } catch {
    throw new Error(`Staging request failed for ${method} ${url.pathname}`);
  }
}

test.beforeEach(async ({ request }) => {
  const response = await send(request, '/readyz');
  try {
    expect(response.status(), 'Staging readiness').toBe(200);
  } finally {
    await response.dispose();
  }
});

export async function status(client, method, path, expected, options) {
  const response = await send(client, path, { ...options, method });
  expect.soft(response.status(), `${method} ${path}`).toBe(expected);
  return response;
}

export async function submit(page, path, fields) {
  try {
    const form = page.locator(`main form[action^="${path}"]`);
    for (const [name, value] of Object.entries(fields)) {
      const input = form.locator(`[name="${name}"]`);
      if (typeof value === 'boolean') await input.setChecked(value);
      else await input.fill(value);
    }
    const [response] = await Promise.all([
      page.waitForResponse(r => new URL(r.url()).pathname === path && r.request().method() === 'POST',
        { timeout: 90_000 }),
      form.locator('button[type="submit"]').click(),
    ]);
    return response.status();
  } catch {
    throw new Error(`Could not submit staging form at ${path}`);
  }
}

export function newPlayer() {
  return {
    email: `sim-m-community-${randomUUID()}@example.test`,
    password: `Sim!-${randomBytes(24).toString('base64url')}`,
  };
}

export async function verifyPlayer(page, account, since, lang) {
  const query = new URLSearchParams({ query: `to:${account.email}` });
  let messageId;
  await expect.poll(async () => {
    const response = await send(page.request, `/__mailpit/api/v1/search?${query}`);
    try {
      expect(response.status(), 'Staging Mailpit search').toBe(200);
      const { messages = [] } = await response.json();
      messageId = messages.find(message =>
        message.To?.some(to => to.Address.toLowerCase() === account.email)
        && ['Verify your email address', 'Potwierdź adres e-mail'].includes(message.Subject)
        && Date.parse(message.Created) >= since
      )?.ID;
      return Boolean(messageId);
    } finally {
      await response.dispose();
    }
  }, { timeout: 60_000, intervals: [2000], message: 'Player verification email arrived' }).toBe(true);

  try {
    const response = await send(page.request, `/__mailpit/api/v1/message/${encodeURIComponent(messageId)}`);
    let candidate;
    try {
      expect(response.status()).toBe(200);
      const { Text = '', HTML = '' } = await response.json();
      candidate = `${Text}\n${HTML}`.match(/https:\/\/[^\s"'<>]+\/(?:en|pl)\/verify-email\?token=[a-f0-9]{64}/i)?.[0];
    } finally {
      await response.dispose();
    }

    const link = new URL(candidate);
    const path = `/${lang}/verify-email`;
    expect(link.origin).toBe(origin);
    expect(link.pathname).toBe(path);
    expect((await page.goto(path + link.search)).status()).toBe(200);
    expect(await submit(page, path, { password: account.password })).toBe(200);
    const success = lang === 'pl'
      ? 'Twój adres e-mail został zweryfikowany.'
      : 'Your e-mail has been verified.';
    await expect(page.locator('main')).toContainText(success);
  } catch {
    throw new Error('Player verification could not be completed');
  }
}
