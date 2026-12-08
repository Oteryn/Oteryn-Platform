import {test, expect} from '../fixtures.mjs';
import {submit} from '../helpers.mjs';
import {query, seededStaff} from '../staff-rbac-helpers.mjs';
import {adminControlAgent, agentId, nodeId, worldId} from '../support/admin-control-fixture.mjs';

test('GM submits agent and target selectors and character lookup @i18n @layout', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  const staff = await seededStaff(page, lang, 'platform_admin');
  await query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_support'", [staff]);
  const agent = adminControlAgent();
  await agent.connect();
  try {
    for (const [route, target, operation, result] of [
      ['dashboard', '', 'ops.overview.get', '137'],
      ['worlds', worldId, 'world.get', 'Verified frontier'],
      ['nodes', nodeId, 'node.get', 'verified-build-42'],
      ['database', '', 'db.status', 'verified-runtime: 7'],
    ]) {
      await agent.heartbeat();
      expect((await page.goto(`/console/${route}?lang=${lang}`)).status()).toBe(200);
      const selector = page.locator('main form[method=get]');
      await selector.locator('[name=agent]').fill(agentId);
      await selector.locator('[name=target]').fill(target);
      await selector.getByRole('button').click();
      await expect(page).toHaveURL(url => url.searchParams.get('agent') === agentId
        && url.searchParams.get('target') === target && url.searchParams.get('lang') === lang);

      await submit(page, `main form[method=post]:has([name=operation][value="${operation}"])`);
      await expect(page).toHaveURL(url => url.searchParams.has('request'));
      const [request, ...otherRequests] = await agent.poll();
      expect(otherRequests).toEqual([]);
      expect(request).toMatchObject({operation, request_id: new URL(page.url()).searchParams.get('request')});
      expect(agent.authentic(request)).toBe(true);
      await agent.complete(request);
      expect((await page.reload()).status()).toBe(200);
      await expect(page.locator('main article').getByText(result)).toBeVisible();
      await expect(page.locator('html')).toHaveAttribute('lang', lang);
    }

    expect((await page.goto(`/admin/console/players?lang=${lang}`)).status()).toBe(200);
    const lookup = page.locator('main form[method=get]:has([name=character])');
    const character = '019289ab-cdef-7123-8123-456789abcdef';
    await lookup.locator('[name=character]').fill(character);
    await lookup.locator('[name=world]').fill(worldId);
    const [response] = await Promise.all([
      page.waitForNavigation(),
      lookup.getByRole('button').click(),
    ]);
    expect(response.status()).toBe(200);
    await expect(page).toHaveURL(url => url.searchParams.get('character') === character
      && url.searchParams.get('world') === worldId && url.searchParams.get('lang') === lang);
    await expect(page.locator('main')).toContainText(lang === 'pl' ? 'Niedostępne' : 'Unavailable');
    expect(await agent.poll()).toEqual([]);
  } finally {
    await agent.close();
  }
});
