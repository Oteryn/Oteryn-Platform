import { readdirSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import AxeBuilder from '@axe-core/playwright';
import { expect, test } from '../fixtures.mjs';
import { waitForWikiBudget } from '../helpers.mjs';
import { messages } from '../public-depth-helpers.mjs';

export const ui = lang => messages('crates/ui/i18n', lang);

const compoundId = /\b[a-zA-Z][a-zA-Z0-9]*(?:[-_][a-zA-Z0-9]+)+\b/g;

function fluentCopy() {
  const root = fileURLToPath(new URL('../../', import.meta.url));
  const ids = new Set();
  const translations = new Set();
  for (const directory of [resolve(root, 'crates'), resolve(root, 'templates')]) {
    for (const file of readdirSync(directory, { recursive: true }).filter(name => name.endsWith('.ftl'))) {
      const source = readFileSync(join(directory, file), 'utf8');
      for (const [, id, value] of source.matchAll(/^([a-zA-Z][\w-]*)[ \t]*=[ \t]*([^{}\r\n]*)/gm)) {
        ids.add(id);
        if (value) translations.add(value.trim());
      }
    }
  }
  const phrases = new Set([...translations].filter(text =>
    [...text.matchAll(compoundId)].some(([id]) => ids.has(id) && text !== id),
  ));
  return { ids, phrases, translations };
}

const fluent = fluentCopy();
const unresolved = /\{\{[^{}]+\}\}|\{\s*\$[\w-]+\s*\}|\b(?:missing translation|untranslated key)\b/gi;

export async function quality(page, lang) {
  await test.step('Document language, accessible content, width and translation', async () => {
    const pathname = new URL(page.url()).pathname;
    await expect.soft(page.locator('html'), pathname).toHaveAttribute('lang', lang);
    await expect.soft(page.getByRole('main'), pathname).toBeVisible();
    await expect.soft(page.getByRole('heading', { level: 1 }), pathname).toHaveCount(1);

    const layout = await page.evaluate(async () => {
      await document.fonts.ready;
      return {
        documentWidth: document.documentElement.scrollWidth,
        bodyWidth: document.body.scrollWidth,
        available: document.documentElement.clientWidth,
      };
    });
    expect.soft(Math.max(layout.documentWidth, layout.bodyWidth), pathname).toBeLessThanOrEqual(layout.available);

    const text = await page.locator('body').innerText();
    const visibleLabels = await page.locator(':is([aria-label], [placeholder], img[alt], [title]):visible')
      .evaluateAll(nodes => nodes.flatMap(node => ['aria-label', 'placeholder', 'alt', 'title']
        .map(attribute => node.getAttribute(attribute)).filter(Boolean)));
    const visibleCopy = [await page.title(), text, ...visibleLabels].join('\n');
    // Some Fluent IDs are ordinary words, or occur in full translated sentences.
    // Check the rendered text outside those phrases and exact untranslated labels.
    const outsidePhrases = [...fluent.phrases].reduce((copy, phrase) => copy.replaceAll(phrase, ' '), visibleCopy);
    const compounds = [...outsidePhrases.matchAll(compoundId)].map(([id]) => id)
      .filter(id => fluent.ids.has(id) && id !== 'sign-in');
    // "sign-in" is also ordinary English prose in the legal editions.
    // The exact-label check below still catches that ID when rendered as a label.
    const bareLabels = visibleCopy.split('\n').map(line => line.trim())
      .filter(line => fluent.ids.has(line) && !fluent.translations.has(line));
    const rawIds = [...compounds, ...bareLabels];
    const placeholders = [...visibleCopy.matchAll(unresolved)].map(([placeholder]) => placeholder);
    expect.soft([...new Set([...rawIds, ...placeholders])], `${pathname} unresolved translations`).toEqual([]);

    const { violations } = await new AxeBuilder({ page }).analyze();
    const severe = violations.filter(({ impact }) => impact === 'serious' || impact === 'critical')
      .map(({ id, impact, nodes }) => ({ id, impact, targets: nodes.map(({ target }) => target) }));
    expect.soft(severe, `${pathname} serious or critical axe violations`).toEqual([]);
  });
}

export async function openPage(page, lang, path, status = 200) {
  await waitForWikiBudget(path, 4);
  const response = await page.goto(path);
  expect.soft(response.status(), path).toBe(status);
  expect.soft(response.headers()['content-type'], path).toMatch(/^text\/html\b/);
  if (status >= 400) expect.soft(response.headers()['cache-control'], path).toContain('no-store');
  await quality(page, lang);
  return response;
}

export async function heading(page, text) {
  expect(text, 'expected heading text must be defined').toBeTruthy();
  await expect.soft(page.getByRole('heading', { level: 1 })).toHaveText(text);
}

export async function refusal(page, lang, status, detail = ui(lang)[`error-${status}-description`]) {
  const main = page.getByRole('main');
  await heading(page, ui(lang)[`error-${status}-title`]);
  await expect.soft(main.locator('.op-eyebrow')).toHaveText(String(status));
  expect(detail, 'expected refusal text must be defined').toBeTruthy();
  await expect.soft(main).toContainText(detail);
  await expect.soft(main.getByRole('link', { name: ui(lang)['shell-back'], exact: true }))
    .toHaveAttribute('href', `/${lang}/`);
}
