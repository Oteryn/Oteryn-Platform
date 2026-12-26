'use strict';
// Optional PostgreSQL-backed browser qualification; dependencies are supplied by the caller.
const {chromium} = require(process.env.PORTAL_ATLAS_PLAYWRIGHT_MODULE || 'playwright');
const assert = require('node:assert/strict');

async function huntingPlacesRejectsRedirectAndUnexpectedHtml(browser, origin) {
  const page = await browser.newPage();
  try {
    const atlasUrl = `${origin}/en/atlas?x=100&y=200&z=7&zoom=0`;
    const placesRoute = '**/en/atlas/places';
    const layer = page.locator('.hunting-places-layer');
    let placesFetches = 0;
    let redirectTargets = 0;
    page.on('request', request => {
      if (request.redirectedFrom()?.url() === `${origin}/en/atlas/places`) redirectTargets++;
    });

    // The Atlas fixture serves a successful HTML page at the redirect target.
    await page.route(placesRoute, route => {
      placesFetches++;
      return route.fulfill({status:303, headers:{location:atlasUrl}});
    });
    await page.goto(atlasUrl, {waitUntil:'networkidle'});
    assert.equal(placesFetches, 1);
    assert.equal(redirectTargets, 0, 'the viewer must not follow a hunting-places redirect');
    assert.equal(await layer.count(), 0);

    await page.unroute(placesRoute);
    await page.route(placesRoute, route => route.fulfill({
      contentType:'text/html',
      body:'<main><h1>Sign in</h1></main>',
    }));
    const [response] = await Promise.all([
      page.waitForResponse(`${origin}/en/atlas/places`),
      page.goto(atlasUrl, {waitUntil:'networkidle'}),
    ]);
    assert.equal(response.status(), 200);
    assert.equal(await layer.count(), 0, 'unrelated HTML must not mount as a hunting-places layer');
  } finally {
    await page.close();
  }
}

async function huntingPlacesLayer(browser, page, origin) {
  const atlas = `${origin}/en/atlas?x=100&y=200&z=7&zoom=0`;
  const placesUrl = `${origin}/en/atlas/places`;
  const places = '**/en/atlas/places';
  const anonymous = await browser.newPage();
  try {
    let loginRequests = 0;
    anonymous.on('request', request => {
      if (new URL(request.url()).pathname === '/en/login') loginRequests++;
    });
    const placesRequest = anonymous.waitForRequest(placesUrl);
    await anonymous.goto(atlas, {waitUntil:'networkidle'});
    await placesRequest;
    const response = await anonymous.request.get(placesUrl, {maxRedirects:0});
    assert.equal(response.status(), 303);
    assert.equal(response.headers().location, '/en/login');
    assert.equal(await anonymous.locator('.hunting-places-layer').count(), 0, 'anonymous atlas must not mount the login heading');
    assert.equal(loginRequests, 0, 'the viewer must not follow the login redirect');
  } finally {
    await anonymous.close();
  }

  const layer = page.locator('.hunting-places-layer');
  let placesFetches = 0;
  await page.route(places, async route => {
    placesFetches++;
    await route.fulfill({
      contentType:'text/html',
      body:'<main class="journal-places"><h1>Hunting places</h1><p>Daily results</p><ul class="places"><li>Test place</li></ul></main>',
    });
  });
  await page.goto(atlas);
  await layer.waitFor();
  assert.equal(placesFetches, 1);
  assert.equal(await layer.count(), 1);
  assert.equal(await layer.locator('summary').textContent(), 'Hunting places');
  assert.equal(await layer.locator('a').getAttribute('href'), '/en/atlas/places');
  assert.equal(await layer.locator('p').textContent(), 'Daily results');
  assert.equal(await layer.locator('ul.places > li').textContent(), 'Test place');
  await page.unroute(places);

  await page.route(places, route => route.fulfill({
    contentType:'text/html',
    body:'<main><h1>Sign in</h1></main>',
  }));
  const unexpectedHtml = page.waitForResponse(placesUrl);
  await page.goto(atlas, {waitUntil:'networkidle'});
  assert.equal((await unexpectedHtml).status(), 200);
  assert.equal(await layer.count(), 0, 'a successful response with unrelated HTML must not mount a hunting-places layer');
  await page.unroute(places);
  console.log('Browser: huntingPlacesLayer passed');
}

(async()=>{
  const browser=await chromium.launch({headless:true,executablePath:process.env.PORTAL_ATLAS_CHROMIUM});
  try {
    const context=await browser.newContext({viewport:{width:360,height:800}});
    const [origin,token]=process.argv.slice(2);
    await huntingPlacesRejectsRedirectAndUnexpectedHtml(browser, origin);
    await context.addCookies([{name:'__Host-oteryn_session',value:token,domain:new URL(origin).hostname,path:'/',secure:true,httpOnly:true,sameSite:'Lax'}]);
    const page=await context.newPage(), errors=[];
    page.on('pageerror',error=>errors.push(error.message));
    await huntingPlacesLayer(browser, page, origin);
    const coordinates = await page.goto(`${origin}/en/atlas/7/100/200?zoom=0`);
    assert.equal(coordinates.status(), 200);
    assert.match(coordinates.headers()['content-security-policy'], /connect-src 'self'/);
    await page.locator('#atlas').focus();
    await page.keyboard.press('ArrowRight');
    await page.waitForURL(url => url.pathname === '/en/atlas/7/228/200');
    async function focused(locator) {
      assert.equal(await locator.evaluate(node => node === document.activeElement), true);
    }
    async function openDrawer(id) {
      const drawer = page.locator(id);
      await drawer.waitFor();
      if (page.viewportSize().width <= 640) {
        assert.equal(await drawer.evaluate(node => node.open), false);
        await drawer.locator(':scope > summary').click();
      }
      assert.equal(await drawer.evaluate(node => node.open), true);
    }
    for (const width of [360, 390, 1440]) {
      await page.setViewportSize({ width, height: 900 });
      for (const lang of ['en', 'pl']) {
        const response = await page.goto(`${origin}/${lang}/atlas?x=100&y=200&z=7&zoom=0`);
        assert.equal(response.status(), 200);
        assert.match(response.headers()['content-security-policy'], /connect-src 'self'/);
        const labels = await (await page.request.get(`${origin}/atlas/spawns-text/${lang}`)).json();
        await page.waitForFunction(() => document.querySelector('.spawn-panel>p')?.textContent.includes(': 2;'));
        await openDrawer('#atlas-spawns');
        const groups = page.locator('.spawn-panel>ul').first().locator(':scope >li');
        assert.equal(await groups.count(), 1);
        const spawnDetails = groups.first().locator('details');
        await spawnDetails.locator('summary').click();
        assert.match(await spawnDetails.locator('p').first().textContent(), /^visible;/);
        assert.equal(await spawnDetails.locator('a[href*="/wiki/creatures/"]').count(), 0);
        await spawnDetails.locator('summary').click();
        assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
        const omitted = page.locator('#private-markers-title + ul li').filter({hasText: 'Omitted floor'});
        await omitted.waitFor();
        assert.equal(await omitted.getByRole('link').count(), 0, 'omitted floor must have no waypoint link');
        assert.equal(await omitted.locator('span').textContent(), 'Omitted floor (100, 200, 8)');
        assert.equal(await omitted.getByRole('button', {name: labels.remove}).count(), 1);
        const place = page.getByRole('link', { name: labels.place });
        assert.match(await place.getAttribute('href'), /x=100.*y=200.*z=7.*zoom=0/);

        await openDrawer('#atlas-controls');
        await page.locator('#out').focus();
        await page.keyboard.press('Tab');
        const zoom = page.locator('#in');
        await focused(zoom);
        await page.keyboard.press('Enter');
        await page.waitForFunction(() => document.querySelector('.spawn-panel>ul').children.length === 2);
        assert.equal(await zoom.getAttribute('aria-disabled'), 'true');
        await focused(zoom);
        await page.keyboard.press('Tab');
        await focused(page.locator('#north'));
        await page.locator('#markers').focus();
        await page.keyboard.press('Tab');
        await focused(page.locator('#atlas'));
        await page.keyboard.press('ArrowRight');
        await page.waitForURL(url => url.searchParams.get('x') === '164');
        assert.match(await page.locator('#status').ariaSnapshot(), /X: 164/);
        await page.keyboard.press('ArrowLeft');
        await page.keyboard.press('Tab');
        const fullscreen = page.getByRole('button', { name: labels.fullscreen, exact: true });
        await focused(fullscreen);
        await page.keyboard.press('Enter');
        const exit = page.getByRole('button', { name: labels['exit-fullscreen'], exact: true });
        await exit.waitFor();
        await focused(exit);
        assert.equal(await page.evaluate(() => document.fullscreenElement.id), 'atlas-viewer');
        await page.keyboard.press('Shift+Tab');
        await focused(page.locator('#atlas'));
        await page.keyboard.press('Tab');
        await page.keyboard.press('Enter');
        await fullscreen.waitFor();
        await focused(fullscreen);
        const spawnLayer = page.getByRole('checkbox', { name: labels.spawns });
        await page.keyboard.press('Tab');
        await focused(page.locator('#atlas-spawns > summary'));
        await page.keyboard.press('Tab');
        await focused(spawnLayer);
        await page.keyboard.press('Space');
        assert.equal(await spawnLayer.isChecked(), false);
        assert.equal(await page.locator('.spawn-panel>ul').first().locator(':scope >li').count(), 0);
        await page.locator('#atlas').focus();
        await page.keyboard.press('ArrowRight');
        assert.equal(await page.locator('.spawn-panel').getByRole('status').nth(1).textContent(), '');
        await spawnLayer.focus();
        await page.keyboard.press('Space');
        assert.equal(await spawnLayer.isChecked(), true);
        await page.locator('#atlas').focus();
        await page.keyboard.press('ArrowLeft');
        await page.locator('.spawn-panel>ul').first().locator(':scope >li').first().waitFor();
      }
    }
    await page.setViewportSize({ width: 390, height: 900 });
    const spawnPath = '**/atlas/spawns?*';
    await page.route(spawnPath, async route => {
      await route.continue({ headers: {...route.request().headers(), 'x-atlas-test-wiki': 'true'} });
    });
    await page.goto(`${origin}/en/atlas?x=100&y=200&z=7&zoom=0`);
    await page.waitForFunction(() => document.querySelector('.spawn-panel>p')?.textContent.includes(': 2;'));
    await openDrawer('#atlas-spawns');
    await openDrawer('#atlas-controls');
    const linkedSpawn = page.locator('.spawn-panel details').first();
    await linkedSpawn.locator('summary').click();
    const publication = new URL(page.url()).searchParams.get('version');
    assert.ok(publication);
    assert.equal(await linkedSpawn.getByRole('link', { name: 'visible' }).first().getAttribute('href'), `/en/wiki/creatures/visible?version=${publication}`);
    await page.unroute(spawnPath);
    await page.evaluate(() => {
      window.historyThrottleAttempts = 0;
      history.replaceState = () => {
        window.historyThrottleAttempts++;
        throw new DOMException('History throttled', 'SecurityError');
      };
      document.getElementById('in').click();
    });
    assert.equal(await page.locator('#in').getAttribute('aria-disabled'), 'true');
    await page.waitForFunction(() => document.querySelector('.spawn-panel>ul').children.length === 2);
    await page.waitForFunction(() => window.historyThrottleAttempts > 0);
    assert.match(await page.locator('.spawn-panel nav a').getAttribute('href'), /zoom=1/);
    assert.deepEqual(errors, []);
    await page.goto(`${origin}/en/atlas?x=100&y=200&z=7&zoom=0`);
    await openDrawer('#atlas-spawns');
    const markerInput = page.getByRole('textbox', {name:'Marker label (1–80 characters)'});
    await markerInput.focus();
    await page.keyboard.type('Browser marker');
    await page.keyboard.press('Tab');
    const save = page.getByRole('button',{name:'Save marker at map centre'});
    await focused(save);
    const markerPath = '**/atlas/private-markers';
    const attempts = [];
    await page.route(markerPath, async route => {
      if (route.request().method() !== 'POST') return route.continue();
      attempts.push(route.request().postDataJSON());
      if (attempts.length === 1) {
        const committed = await route.fetch();
        assert.equal(committed.status(), 201);
        return route.abort();
      }
      return route.continue();
    });
    await page.keyboard.press('Enter');
    await page.getByRole('status').filter({hasText:'Unavailable or invalid input. Please try again.'}).waitFor();
    await save.focus();
    await page.keyboard.press('Enter');
    await page.getByRole('link',{name:'Browser marker',exact:true}).waitFor();
    assert.equal(attempts.length, 2);
    assert.deepEqual(attempts[0], attempts[1]);
    await page.unroute(markerPath);
    const waypoint = await page.getByRole('link',{name:'Browser marker',exact:true}).getAttribute('href');
    assert.equal((await page.request.get(new URL(waypoint, origin).href)).status(), 200);
    await focused(save);
    const movedAttempts = [];
    await page.route(markerPath, async route => {
      if (route.request().method() !== 'POST') return route.continue();
      movedAttempts.push(route.request().postDataJSON());
      if (movedAttempts.length === 1) return route.fulfill({status: 422});
      return route.continue();
    });
    await markerInput.fill('Moved marker');
    await save.click();
    await page.getByRole('status').filter({hasText:'Unavailable or invalid input. Please try again.'}).waitFor();
    await page.locator('#atlas').focus();
    await page.keyboard.press('ArrowRight');
    await page.waitForURL(url => url.searchParams.get('x') === '228');
    await save.click();
    const moved = page.getByRole('link', {name:'Moved marker', exact:true});
    await moved.waitFor();
    assert.equal(movedAttempts.length, 2);
    assert.equal(movedAttempts[0].x, 100);
    assert.equal(movedAttempts[1].x, 228);
    assert.equal(movedAttempts[0].text, movedAttempts[1].text);
    assert.notEqual(movedAttempts[0].operation_id, movedAttempts[1].operation_id);
    assert.match(await moved.getAttribute('href'), /\/7\/228\/200\?/);
    await page.unroute(markerPath);
    // Hold the spawns load behind the report refusal: a late load must not erase the refusal.
    let release; const held=new Promise(resolve=>{release=resolve;});
    await page.route('**/atlas/spawns?*',async route=>{await held; await route.continue();});
    await page.reload();
    await openDrawer('#atlas-spawns');
    await page.getByRole('link',{name:'Browser marker',exact:true}).waitFor();
    const item = page.getByRole('listitem').filter({has:page.getByRole('link',{name:'Browser marker',exact:true})});
    const remove = item.getByRole('button',{name:'Delete marker'});
    assert.match(await remove.ariaSnapshot(), /Delete marker/);
    assert.equal(await remove.getAttribute('aria-describedby'), await item.getByRole('link').getAttribute('id'));
    await remove.focus();
    await page.keyboard.press('Enter');
    await page.getByRole('link',{name:'Browser marker',exact:true}).waitFor({state:'detached'});
    assert.equal(await page.evaluate(() => {
      const active=document.activeElement;
      return active.id==='private-markers-title' || active.matches('#private-markers-title + ul button');
    }), true);
    const refused=await page.evaluate(async()=> (await fetch('/atlas/map-reports',{method:'POST',headers:{'Content-Type':'application/json'},body:'{}'})).status);
    assert.equal(refused,403);
    // The fixture has already reached its five-report limit: the UI must surface refusal.
    await page.getByLabel('Describe the error (10–2000 characters)').fill('The map floor is incorrect.');
    await page.getByRole('button',{name:'Send report'}).click();
    const refusal=page.getByRole('status').filter({hasText:'Unavailable or invalid input. Please try again.'});
    await refusal.waitFor();
    release(); // the route stays: a later spawns load passes straight through it
    await page.waitForFunction(()=>document.querySelector('.spawn-panel>p')?.textContent.includes(': 2;'));
    await refusal.waitFor();
    await page.route('**/atlas/spawns?*', async route => {
      const response = await route.fetch();
      const points = await response.json();
      await route.fulfill({response, json: points.map(point => ({...point, respawn_ms: null}))});
    });
    for (const [lang, label] of [['en', 'No ordinary respawn'], ['pl', 'Brak zwykłego odrodzenia']]) {
      await page.goto(`${origin}/${lang}/atlas?x=100&y=200&z=7&zoom=0`);
      await openDrawer('#atlas-spawns');
      const details = page.locator('.spawn-panel>ul details').first();
      await details.locator('summary').click();
      assert.ok((await details.locator('p').first().textContent()).includes(label),
        `fixed-at-reset spawn must show "${label}"`);
    }
    assert.deepEqual(errors,[]);
    console.log('Browser: 360/390/1440 px, PL/EN, grouping, viewport counts, place link, keyboard, private marker persistence/deletion, CSRF and report refusal passed');
  } finally { await browser.close(); }
})().catch(error=>{console.error(error);process.exitCode=1;});
