import {test, expect} from '../fixtures.mjs';
import {action, query, seededStaff, unique} from '../staff-rbac-helpers.mjs';

test('staff publish an incident and maintenance for players', async ({page, browser}, info) => {
  const lang = info.project.metadata.locale;
  const t = (pl, en) => lang === 'pl' ? pl : en;
  const status = `/${lang}/status`;
  expect((await page.goto(status)).status()).toBe(200);
  const staff = await seededStaff(page, lang, 'platform_admin');
  const suffix = unique();
  const world = (await query('INSERT INTO world_status (id,name) VALUES (uuidv7(),$1) RETURNING id',
    [`Aster ${suffix}`]))[0].id;
  try {
    const title = t(`Incydent ${suffix}`, `Incident ${suffix}`);
    const message = t(`Prace ${suffix}`, `Maintenance ${suffix}`);
    const resolution = t('Usługa przywrócona & monitorowana', 'Service restored & monitored');
    const update = t('Trwa weryfikacja', 'Verification in progress');
    const admin = `/admin/status?lang=${lang}`;
    await page.goto('/admin');
    await page.locator('main a[href^="/admin/status"]').click();
    await expect(page).toHaveURL(new RegExp('/admin/status'));
    await page.goto(admin);
    const fitsViewport = async (screen) => {
      expect(await screen.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(info.project.use.viewport.width);
    };
    await fitsViewport(page);
    const create = '#create-incident';
    const draft = {
      scope: world, severity: 'major',
      title_pl: `Incydent ${suffix}`, title_en: `Incident ${suffix}`,
      message_pl: 'Analizujemy <protokół> & dane.', message_en: 'Investigating <protocol> & data.',
    };
    const post = async (selector, values) => {
      const form = page.locator(selector);
      const body = await form.evaluate(node => Object.fromEntries(new FormData(node)));
      return page.request.post(await form.getAttribute('action'), {
        form: {...body, ...values}, headers: {origin: new URL(page.url()).origin}, maxRedirects: 0,
      });
    };
    expect((await post(create, {...draft, message_pl: ' '})).status()).toBe(422);
    const publication_key = await page.locator(`${create} input[name=publication_key]`).inputValue();
    await action(page, create, draft);
    await expect(page.locator('main')).toContainText(title);
    const id = new URL(page.url()).hash.slice('#incident-'.length);
    expect(id).toMatch(/^[a-f0-9-]{36}$/);
    const incident = `#incident-${id}`;
    const retry = await post(create, {...draft, publication_key});
    expect(retry.status()).toBe(303);
    expect(retry.headers().location).toBe(`${admin}${incident}`);
    expect((await post(create, {...draft, publication_key, title_en: 'A different title'})).status()).toBe(409);
    await expect(page.locator('#active-incidents h3').filter({hasText: title})).toHaveCount(1);

    const minute = offset => new Date(Date.now() + offset * 60_000).toISOString().slice(0, 16);
    await action(page, '#schedule-maintenance', {
      scope: world, starts_at: minute(60), ends_at: minute(120),
      message_pl: `Prace ${suffix}`, message_en: `Maintenance ${suffix}`,
    });
    await expect(page.locator('main')).toContainText(message);
    await action(page, `${incident} form[data-update]`, {
      message_pl: 'Trwa weryfikacja', message_en: 'Verification in progress',
    });

    const player = await browser.newContext({
      baseURL: new URL(page.url()).origin, ignoreHTTPSErrors: true, locale: lang,
      timezoneId: 'America/New_York', viewport: info.project.use.viewport,
    });
    try {
      const viewer = await player.newPage();
      await viewer.goto(`/${lang}/`);
      await expect(viewer.locator(`#portal-navigation a[href="${status}"]`)).toHaveCount(1);
      const banner = viewer.locator('#status-notices');
      await expect(banner).toContainText(title);
      await expect(banner).toContainText(message);
      const notices = `${status}/notices`;
      const current = await (await viewer.request.get(notices)).json();
      const dismiss = form => viewer.request.post(notices, {
        form, headers: {origin: new URL(viewer.url()).origin}, maxRedirects: 0,
      });
      expect((await dismiss({edition: current.edition})).status()).toBe(403);
      expect((await dismiss({_csrf: current.csrf, edition: 'invalid'})).status()).toBe(422);
      await banner.getByRole('button').click();
      await expect(banner).toBeHidden();
      const reloadedNotices = viewer.waitForResponse(response =>
        new URL(response.url()).pathname === `${status}/notices`);
      await viewer.reload();
      expect((await reloadedNotices).status()).toBe(204);
      await expect(banner).toBeHidden();

      if (info.project.use.viewport.width <= 960) {
        await viewer.locator('#portal-menu-toggle').click();
      }
      await viewer.locator('#portal-world-button').click();
      await viewer.locator(`#portal-navigation a[href="${status}"]`).click();
      await expect(viewer).toHaveURL(new URL(status, viewer.url()).href);
      await expect(viewer.getByRole('link', {name: t('Kanał Atom', 'Atom feed')})).toBeVisible();
      await expect(viewer.locator('#portal-header')).toBeVisible();
      await expect(viewer.locator('footer.foot')).toBeVisible();
      await viewer.locator('a.skip').focus();
      await viewer.keyboard.press('Enter');
      await expect(viewer.locator('#main')).toBeFocused();
      await expect(viewer.locator(`#portal-navigation a[href="${status}"]`)).toHaveAttribute('aria-current', 'page');
      const component = viewer.locator(`[data-component="${world}"]`);
      await expect(component).toContainText(`Aster ${suffix}`);
      await expect(component).toContainText(t('Poważna awaria', 'Major outage'));
      await expect(component).toContainText('%');
      const localTime = viewer.locator('#maintenance article').filter({hasText: message}).locator('time').first();
      const displayedTime = await localTime.evaluate((time, locale) =>
        new Intl.DateTimeFormat(locale, {
          year: 'numeric', month: 'short', day: 'numeric', hour: 'numeric',
          minute: '2-digit', timeZone: 'America/New_York', timeZoneName: 'short',
        }).format(new Date(time.dateTime)), t('pl-PL', 'en'));
      await expect(localTime).toHaveText(displayedTime);
      await expect(viewer.locator('#active-incidents')).toContainText(update);
      await fitsViewport(viewer);
      await viewer.getByRole('link', {name: title}).click();
      await expect(viewer.locator('main')).toContainText(t('Analizujemy <protokół> & dane.', 'Investigating <protocol> & data.'));
      await expect(viewer.locator('main')).toContainText(update);
      await fitsViewport(viewer);

      await action(page, `${incident} form[data-resolve]`, {
        message_pl: 'Usługa przywrócona & monitorowana', message_en: 'Service restored & monitored',
      });
      await viewer.goto(status);
      await expect(viewer.locator('#active-incidents')).not.toContainText(title);
      await expect(viewer.locator('#incident-history')).toContainText(title);
      await expect(viewer.locator(`[data-component="${world}"]`)).toContainText(t('Działa', 'Operational'));
      const feed = await viewer.request.get(`${status}/incidents.atom`);
      expect(feed.status()).toBe(200);
      expect(feed.headers()['content-type']).toContain('application/atom+xml');
      const xml = await feed.text();
      const entry = await viewer.evaluate(({source, id}) => {
        const parsed = new DOMParser().parseFromString(source, 'application/xml');
        if (parsed.querySelector('parsererror')) throw new Error('Invalid Atom XML');
        const match = Array.from(parsed.querySelectorAll('entry')).find(entry =>
          entry.querySelector('id').textContent === `urn:uuid:${id}`);
        return match && {
          title: match.querySelector('title').textContent,
          message: match.querySelector('summary').textContent,
        };
      }, {source: xml, id});
      expect(entry).toEqual({title, message: resolution});
      expect((await viewer.request.get(`${status}?page=4294967295`)).status()).toBe(404);
      expect((await viewer.request.get(`${status}?page=-1`)).status()).toBe(400);
      expect((await viewer.request.get(`${status}/incidents/not-a-uuid`)).status()).toBe(400);
      const directory = await viewer.request.get(`/${lang}/worlds`);
      expect(directory.status()).toBe(200);
      expect(directory.headers()['content-security-policy']).toContain("default-src 'none'");
      expect(await directory.text()).not.toContain('src="/static/status/status.js"');
    } finally {
      await player.close();
    }

    const audit = await query("SELECT action FROM audit_log WHERE actor=$1 AND action LIKE 'status.%' ORDER BY created_at,id", [staff]);
    expect(audit.map(row => row.action)).toEqual([
      'status.incident.create', 'status.maintenance.schedule', 'status.incident.update', 'status.incident.resolve',
    ]);
    expect((await post(create, {...draft, _csrf: 'invalid'})).status()).toBe(403);
    await query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=(SELECT id FROM roles WHERE key='platform_admin')", [staff]);
    expect((await post(create, draft)).status()).toBe(403);
  } finally {
    // The world and staff account are unique to this test, even if a publish succeeds
    // before the browser observes its response.
    await query('DELETE FROM status_publications WHERE actor_id=$1', [staff]);
    await query('DELETE FROM status_maintenance WHERE world_id=$1', [world]);
    await query(`DELETE FROM status_incident_updates WHERE incident_id IN
      (SELECT id FROM status_incidents WHERE world_id=$1)`, [world]);
    await query('DELETE FROM status_incidents WHERE world_id=$1', [world]);
    await query('DELETE FROM world_status WHERE id=$1', [world]);
  }
});

test('i18n-parity for public status and its feed', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  await page.goto(`/${lang}/status`);
  await expect(page.locator('html')).toHaveAttribute('lang', lang);
  await expect(page.locator('main h1')).toHaveText(lang === 'pl' ? 'Status usług' : 'Service status');
  await expect(page.locator('#active-incidents h2')).toHaveText(lang === 'pl' ? 'Aktywne incydenty' : 'Active incidents');
  await expect(page.locator('#maintenance h2')).toHaveText(lang === 'pl' ? 'Prace techniczne' : 'Maintenance');
  const feed = await page.request.get(`/${lang}/status/incidents.atom`);
  expect(await feed.text()).toContain(`xml:lang="${lang}"`);
});
