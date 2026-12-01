import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PORTAL_VERIFICATION_PLAYWRIGHT_MODULE);
const [origin, enToken, plToken] = process.argv.slice(2);
const browser = await chromium.launch({
  executablePath: process.env.PORTAL_VERIFICATION_CHROMIUM,
  headless: true,
});
try {
  for (const [lang, token] of [['en', enToken], ['pl', plToken]]) {
    const page = await browser.newPage();
    const target = `${origin}/${lang}/verify-email?token=${token}`;
    assert.equal((await page.goto(target)).status(), 200);
    const form = page.locator('form').filter({ has: page.locator('input[name="_csrf"]') });
    const [response] = await Promise.all([
      page.waitForResponse(reply => reply.request().method() === 'POST'),
      form.locator('button[type="submit"]').click(),
    ]);
    const headers = await response.request().allHeaders();
    assert.equal(headers.origin, origin);
    assert.equal(headers.referer, `${origin}/`);
    assert.equal(headers['sec-fetch-site'], 'same-origin');
    assert.equal(response.status(), 200);
    assert.equal((await page.goto(target)).status(), 422);
    await page.close();
  }
} finally {
  await browser.close();
}
