import AxeBuilder from '@axe-core/playwright';
import { expect } from '../fixtures.mjs';

export async function checkNarrowPage(page, info, state, keyboard = false) {
  const viewport = page.viewportSize();
  await page.setViewportSize({width: 360, height: 800});
  try {
    await expect(page.locator('html')).toHaveAttribute('lang', info.project.metadata.locale);
    const main = page.getByRole('main');
    await expect(main.getByRole('heading', {level: 1})).toHaveCount(1);
    await page.evaluate(() => document.fonts.ready.then(() => true));
    const fits = async () => expect(await page.evaluate(() =>
      Math.max(document.body.scrollWidth, document.documentElement.scrollWidth)
    ), state).toBeLessThanOrEqual(360);
    await fits();
    const {violations} = await new AxeBuilder({page})
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa']).analyze();
    await info.attach(state, {body: await main.ariaSnapshot(), contentType: 'text/plain'});
    expect(violations.map(({id, nodes}) => [id, nodes.map(node => node.target)]), state).toEqual([]);
    if (keyboard) {
      const menu = page.locator('.om-fallback-menu > summary');
      const world = page.locator('#portal-world-panel');
      const section = world.locator('..').locator('summary');
      const tab = async (target, key = 'Tab') => {
        await page.keyboard.press(key);
        await expect(target).toBeFocused();
        expect(await target.evaluate(node => {
          const style = getComputedStyle(node);
          return node.matches(':focus-visible') && (style.outlineStyle !== 'none' || style.boxShadow !== 'none');
        })).toBe(true);
      };
      await tab(page.locator('a.skip'));
      await tab(page.locator('#portal-header .om-brand'));
      await tab(menu);
      await page.keyboard.press('Enter');
      await tab(section);
      await page.keyboard.press('Enter');
      await expect(world).toBeVisible();
      await fits();
      await tab(world.locator('a').first());
      await tab(section, 'Shift+Tab');
      await page.keyboard.press('Space');
      await expect(world).toBeHidden();
      await tab(menu, 'Shift+Tab');
      await page.keyboard.press('Enter');
      await expect(page.locator('#portal-navigation')).toBeHidden();
      await expect(menu).toBeFocused();
      await info.attach('menu-focus', {body: await page.screenshot(), contentType: 'image/png'});
    }
  } finally {
    await page.setViewportSize(viewport);
  }
}
