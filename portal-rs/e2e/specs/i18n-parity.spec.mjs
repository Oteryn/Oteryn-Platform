import fs from 'node:fs';
import https from 'node:https';
import path from 'node:path';
import { randomBytes } from 'node:crypto';
import * as OTPAuth from 'otpauth';
import { test, expect } from '../fixtures.mjs';
import { escapeRegex } from '../regex.mjs';
import { login, pool, register, seedPasswordRange, submit, waitForColdPublicProfiles, waitForWikiBudget } from '../helpers.mjs';
import { catalogCommand, importGameCatalog, uuid7 } from '../staff-commerce-helpers.mjs';
import { actor as bazaarActor, listing, publishFixturePortfolio } from '../game-sim-helpers.mjs';
import { action, freshTotpCode, isolatedAdmin, loginWithRecoveryCode, player, query, seedAccount, seededAccount, seededStaff, unique } from '../staff-rbac-helpers.mjs';

const read = (path) => fs.readFileSync(new URL(path, import.meta.url), 'utf8');
const inventory = JSON.parse(read('../inventory.json'));
const expectations = JSON.parse(read('../route-expectations.json'));
const portalOrigin = new URL(process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443');
const workspace = new URL('../../', import.meta.url);
const htmlDocument = /<html(?:\s|>)/iu;
const announcementsPath = '/admin/announcements';
const announcementEditor = `${announcementsPath}/create`;
const announcementEdit = /^\/admin\/announcements\/[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\/edit$/u;
const normalize = (value) => value.normalize('NFC').replace(/\s+/gu, ' ').trim();
const catalogs = Object.fromEntries(['pl', 'en'].map((locale) => [locale, new Map()]));
const catalogKeys = new Set();

function readCatalogs(directory) {
  for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
    const url = new URL(entry.name + (entry.isDirectory() ? '/' : ''), directory);
    if (entry.isDirectory()) {
      readCatalogs(url);
      continue;
    }
    const locale = /(?:^|[._])(pl|en)\.ftl$/u.exec(entry.name)?.[1];
    if (!locale) continue;
    for (const [, key, text] of fs.readFileSync(url, 'utf8').matchAll(/^([a-z][\w-]*)\s*=[ \t]*([^\r\n]*)/gmu)) {
      catalogKeys.add(key);
      const value = normalize(text);
      if (value && !/[{}]/u.test(value)) {
        const names = catalogs[locale].get(value) ?? [];
        names.push(key);
        catalogs[locale].set(value, names);
      }
    }
  }
}
for (const path of ['crates/', 'templates/']) readCatalogs(new URL(path, workspace));

// A translation can legitimately contain a word that is a key in another
// catalog. Approve the exact rendered prose on its own route.
const signInProse = new Map([
  ['/account', 'Game sign-in'],
  ['/en/account/profile', 'Game sign-in'],
  ['/en/account/passkeys', 'Adding or removing a passkey signs out all browser sessions. Your password remains available for sign-in.'],
  ['/en/account/passkeys/manage', 'Adding or removing a passkey signs out all browser sessions. Your password remains available for sign-in.'],
  ['/en/legal/cookies', 'You can delete or block cookies in your browser settings. Blocking the session cookie may prevent you from signing in and submitting forms. Deleting the other cookies clears the saved language or means you have to verify your sign-in again.'],
  ['/en/legal/terms', "Keep your details current, protect your sign-in credentials and report suspected account compromise. Do not share, sell or buy accounts. Minors may use the service subject to the rules on legal capacity that apply to them. Obtain a legal representative's consent before entering into an agreement or making a purchase whenever the law requires it."],
  ['/oauth/authorize', 'Authorize game sign-in'],
]);

// Feature flag descriptions on the system page are English prose.
const systemFlagProse = new Set([
  'Enables account sign-in.',
  'Enables passkey management and sign-in.',
  'Enables remembered devices for native sign-in.',
]);

const searchRoute = /^\/(?:(?:pl|en)\/)?search$/u;
const searchCopy = { pl: 'Szukaj', en: 'Search' };
const nativeSignInHelp = catalogText('templates/account/overview.en.ftl', 'native-login-help');
const pageEditorPath = /^\/admin\/pages\/([a-z0-9-]+)\/(pl|en)$/u;
const legalPageSlugs = new Set(['terms-of-service', 'privacy-policy', 'cookie-policy']);
// English catalog prose that uses "sign-in" as a word, approved on its own route.
const signInCatalogProse = new Map([
  ['/en/start', [catalogText('crates/ui/i18n/en.ftl', 'onboarding-first-login')]],
  ['/admin/native-login', ['native-login-blocked', 'native-login-u7']
    .map((key) => catalogText('templates/admin/en.ftl', key))],
]);
// The setup step is followed by its register/sign-in or account links, whose
// labels are separate text nodes checked on their own.
const approvedSignInProse = (text, pathname) => (signInCatalogProse.get(pathname) ?? [])
  .some((prose) => text === prose || (pathname === '/en/start' && text.startsWith(`${prose} `)
    && !/(?<![\w/-])sign-in(?![\w/-])/u.test(text.slice(prose.length))));

// The rate-limit column names the staff step-up limiter in English prose.
const stepUpCatalogProse = new Map([
  ['/admin/operations/rate-limits', catalogText('crates/ui/i18n/en.ftl', 'ops-saturated')],
]);

function rawKeysIn(text, pathname) {
  const legalSlug = pathname === '/admin/console/audit'
    ? /^[a-f0-9-]{36} ·(?: [^·]+)? · [^·]+ · (terms-of-service|privacy-policy|cookie-policy)(?: · |$)/u.exec(text)?.[1]
    : undefined;
  const editor = pageEditorPath.exec(pathname);
  const editorSlug = editor && text === `${editor[1]} / ${editor[2]}` ? editor[1] : undefined;
  const nativeSignInPage = pathname === '/account' || pathname === '/en/account/profile';
  if (text === 'search' && searchRoute.test(pathname) && catalogKeys.has(text)) return [text];
  const tokens = text.match(/(?<![\w/-])[a-z][\w]*(?:-[\w]+)+(?![\w/-])/gu) ?? [];
  return tokens.filter((token) =>
    catalogKeys.has(token) && token !== legalSlug && token !== editorSlug
      && !(token === 'step-up' && text === stepUpCatalogProse.get(pathname))
      && !(token === 'sign-in' && (text === signInProse.get(pathname)
        || (pathname === '/admin/system' && systemFlagProse.has(text)) || (nativeSignInPage && text === nativeSignInHelp)
        || approvedSignInProse(text, pathname))));
}

// Exact labels and longer diagnostic phrases are deliberately chosen to avoid
// flagging words shared by both languages, proper names or editorial content.
const markerKeys = new Set([
  'skip', 'shell-register', 'shell-login', 'shell-logout',
  'login-error', 'reset-error', 'mfa-error', 'error-403-description',
  'error-404-description', 'error-422-description', 'error-503-description',
  'announcements-heading', 'announcements-save', 'coin-checkout-title', 'refused', 'error', 'invalid',
]);
const opposite = (locale) => locale === 'en' ? 'pl' : 'en';
const markers = Object.fromEntries(['pl', 'en'].map((locale) => {
  const unique = [...catalogs[opposite(locale)]]
    .filter(([value]) => !catalogs[locale].has(value))
    .flatMap(([value, names]) => names.map((name) => [value, name]));
  return [locale, {
    body: unique.filter(([, key]) => markerKeys.has(key)),
    title: new Map(unique.filter(([, key]) => /(?:^|-)title(?:-|$)/u.test(key) || ['announcements-heading', 'home-link'].includes(key))),
  }];
}));

function wrongLocale(value, locale, title = false) {
  const text = normalize(value);
  if (title) {
    for (const part of text.split(/ [·|–—] /u)) {
      if (markers[locale].title.has(part)) return markers[locale].title.get(part);
    }
  }
  return markers[locale].body.find(([marker]) =>
    text === marker || (/[.!?]$/u.test(marker) && text.includes(marker)))?.[1];
}

function catalogText(path, key) {
  const source = fs.readFileSync(new URL(path, workspace), 'utf8');
  const value = source.split(/\r?\n/u).find((line) => line.startsWith(`${key} = `))?.slice(key.length + 3);
  if (!value) throw new Error(`Missing catalog marker ${key} in ${path}`);
  return value;
}

function assertText(value, locale, scope, pathname, title = false) {
  const text = normalize(value);
  expect.soft(rawKeysIn(text, pathname), `${scope}: rendered Fluent keys`).toEqual([]);
  expect.soft(/\{\{\s*[\w.]|\{\s*\$[\w-]+/u.test(text), `${scope}: unresolved interpolation`).toBe(false);
  expect.soft(wrongLocale(text, locale, title), `${scope}: opposite-locale catalog marker`).toBeUndefined();
}

async function assertDocument(page, locale, target, actor = 'anonymous') {
  expect.soft(await page.locator('html').getAttribute('lang'), `${target}: document language`).toBe(locale);
  const title = await page.title();
  const titleLabel = normalize(title).replace(/ ?[·|–—] ?Oteryn$/u, '').trim();
  expect.soft(titleLabel.length, `${target}: localized document title`).toBeGreaterThan(0);
  const pathname = new URL(page.url()).pathname;
  assertText(titleLabel, locale, `${target}: title`, pathname, true);
  // Text nodes preserve boundaries between labels and include closed menus.
  const values = await page.locator('body').evaluate((body, locale) => {
    const values = [];
    const append = (element, value, label = value) => {
      const declaredLanguage = element.closest('[lang]:not(html), [hreflang]');
      const declaredLocale = declaredLanguage?.getAttribute('lang') ?? declaredLanguage?.getAttribute('hreflang');
      values.push({ value, label, checkLocale: !declaredLocale || declaredLocale === locale });
    };
    const walker = document.createTreeWalker(body, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      if (node.textContent.trim() && !node.parentElement.closest('script, style, template, noscript, code, pre, textarea')) {
        append(node.parentElement, node.textContent, node.parentElement.textContent);
      }
    }
    for (const element of body.querySelectorAll('[aria-label], [alt], [title], [placeholder], input[type=submit]')) {
      for (const attribute of ['aria-label', 'alt', 'title', 'placeholder']) {
        if (element.hasAttribute(attribute)) append(element, element.getAttribute(attribute));
      }
      if (element.matches('input[type=submit]')) append(element, element.value);
    }
    return values;
  }, locale);
  const rawKeys = new Set();
  const leaks = new Set();
  let interpolation = false;
  for (const { value, label, checkLocale } of values) {
    const text = normalize(value);
    const wholeLabel = normalize(label);
    for (const token of [...rawKeysIn(text, pathname), ...rawKeysIn(wholeLabel, pathname)]) rawKeys.add(token);
    const leak = checkLocale && wrongLocale(text, locale);
    if (leak) leaks.add(leak);
    interpolation ||= /\{\{\s*[\w.]|\{\s*\$[\w-]+/u.test(text);
  }
  expect.soft([...rawKeys], `${target}: rendered Fluent keys`).toEqual([]);
  expect.soft([...leaks], `${target}: opposite-locale catalog markers`).toEqual([]);
  expect.soft(interpolation, `${target}: unresolved interpolation`).toBe(false);
  await assertShellCopy(page, locale, target, actor);
}

// The shell and checkout expectations are pinned independently of the catalogs.
const shellCopy = {
  "onboarding-guide": ["Jak zainstalować klienta", "Client setup guide"],
  "service-status": ["Status usług", "Service status"],
  "shell-account-badges": ["Odznaki profilu", "Profile badges"],
  "shell-account-closure": ["Zamknij konto", "Close account"],
  "shell-account-consents": ["Zgody opcjonalne", "Optional consents"],
  "shell-account-dashboard": ["Pulpit konta", "Account dashboard"],
  "shell-account-display": ["Ustawienia wyświetlania konta", "Account display settings"],
  "shell-account-email-change": ["Zmień adres e-mail", "Change email address"],
  "shell-account-export": ["Pobierz dane konta", "Download account data"],
  "shell-account-export-start": ["Przygotuj eksport danych konta", "Prepare an account data export"],
  "shell-account-mfa": ["Uwierzytelnianie dwuskładnikowe", "Two-factor authentication"],
  "shell-account-native-devices": ["Zapamiętane urządzenia klienta gry", "Native remembered devices"],
  "shell-account-remembered-devices": ["Zapamiętane urządzenia", "Remembered devices"],
  "shell-atlas-bestiary": ["Mój bestiariusz i bossowie", "My bestiary and bosses"],
  "shell-collection-pvp": ["Walki i zestawy kolekcji", "Collection battles and sets"],
  "shell-downloads": ["Pobierz klienta", "Client downloads"],
  "shell-faq": ["FAQ", "FAQ"],
  "shell-forum": ["Forum społeczności", "Community forum"],
  "shell-item-journal": ["Przedmioty i historia", "Inventory and history"],
  "shell-login": ["Zaloguj się", "Sign in"],
  "shell-player-journal": ["Dziennik gracza", "Player journal"],
  "shell-public-characters": ["Postacie", "Characters"],
  "shell-referrals": ["Polecenia", "Referrals"],
  "shell-sanctions": ["Historia kar", "Sanction history"],
  "shell-sandbox-coin-checkout": ["Testowy zakup coinów", "Sandbox coin checkout"],
  "shell-staff-dashboard": ["Panel administracyjny", "Staff dashboard"],
  "shell-stats-readiness": ["Dostępność statystyk", "Statistics availability"],
  "shell-stats-watch-access": ["Dostęp do API obserwacji", "Watch API access"],
  "shell-weekly-notes": ["Prywatne notatki tygodniowe", "Private weekly notes"],
  "shell-wiki-places": ["Miejsca polowań", "Hunting places"],
  "shell-appeals": ["Odwołania od sankcji", "Sanction appeals"],
  "home-link": ["Strona główna", "Home"],
  "navigation": ["Nawigacja główna", "Main navigation"],
  "panel-admin": ["Panel administracyjny", "Staff dashboard"],
  "shell-abuse-reports": ["Zgłoszenia naruszeń", "Abuse reports"],
  "shell-account-bazaar": ["Moje aukcje", "My auctions"],
  "shell-account-notifications": ["Powiadomienia", "Notifications"],
  "shell-account-overview": ["Przegląd konta", "Account overview"],
  "shell-account-passkeys": ["Klucze dostępu", "Passkeys"],
  "shell-account-privacy": ["Prywatność konta", "Account privacy"],
  "shell-account-recovery-key": ["Klucz odzyskiwania", "Recovery key"],
  "shell-account-sessions": ["Sesje konta", "Account sessions"],
  "shell-account-wizard": ["Kreator bezpieczeństwa", "Security wizard"],
  "shell-atlas": ["Atlas", "Atlas"],
  "shell-bazaar": ["Bazar postaci", "Character bazaar"],
  "shell-calculators": ["Kalkulatory", "Calculators"],
  "shell-collection": ["Kolekcja", "Collection"],
  "shell-community": ["Społeczność", "Community"],
  "shell-compare": ["Porównaj postacie", "Compare characters"],
  "shell-create-character": ["Utwórz postać", "Create a character"],
  "shell-deaths": ["Ostatnie zgony", "Recent deaths"],
  "shell-delivery": ["Trasy dostaw", "Delivery routes"],
  "shell-events": ["Wydarzenia", "Events"],
  "shell-growth-rankings": ["Rankingi rozwoju", "Growth rankings"],
  "shell-guild-stats": ["Statystyki gildii", "Guild statistics"],
  "shell-guilds": ["Gildie", "Guilds"],
  "shell-hirelings": ["Pomocnicy", "Hirelings"],
  "shell-houses": ["Domy", "Houses"],
  "shell-hunts": ["Polowania", "Hunts"],
  "shell-league": ["Rozgrywki", "Leagues"],
  "shell-logout": ["Wyloguj", "Sign out"],
  "shell-menu": ["Menu", "Menu"],
  "shell-news": ["Aktualności", "News"],
  "shell-online": ["Gracze online", "Online players"],
  "shell-party": ["Znajdź drużynę", "Find a party"],
  "shell-pass": ["Przepustka sezonowa", "Season pass"],
  "shell-payments": ["Płatności", "Payments"],
  "shell-places": ["Miejsca", "Places"],
  "shell-premium": ["Premium", "Premium"],
  "shell-privacy": ["Polityka prywatności", "Privacy policy"],
  "shell-puzzles": ["Codzienne zagadki", "Daily puzzles"],
  "shell-reports": ["Raporty dziennika", "Journal reports"],
  "shell-rules": ["Zasady gry", "Game rules"],
  "shell-server": ["Informacje o serwerze", "Server information"],
  "shell-shop": ["Sklep", "Shop"],
  "shell-support": ["Pomoc", "Support"],
  "shell-terms": ["Regulamin", "Terms of service"],
  "shell-tickets": ["Zgłoszenia pomocy", "Support tickets"],
  "shell-wiki": ["Wiki", "Wiki"],
  "shell-world-stats": ["Statystyki świata", "World statistics"],
  "shell-worlds": ["Światy", "Worlds"],
  "skip": ["Przejdź do treści", "Skip to content"],
  "stage-login": ["Zaloguj się", "Log in"],
  "stage-my-account": ["Moje konto", "My account"],
  "thais-account-close": ["Zamknij menu konta", "Close account menu"],
  "thais-account-game-logins": ["Historia logowań do gry", "Game login history"],
  "thais-account-nav": ["Nawigacja konta", "Account navigation"],
  "thais-account-password": ["Zmień hasło", "Change password"],
  "thais-account-play": ["Postacie i gra", "Characters and gameplay"],
  "thais-account-requests": ["Moje zgłoszenia", "My requests"],
  "thais-account-security": ["Bezpieczeństwo", "Security"],
  "thais-account-settings": ["Ustawienia", "Settings"],
  "thais-foot-cookies": ["Polityka plików cookie", "Cookie policy"],
  "thais-foot-discord-unavailable": ["Discord · zaproszenie niedostępne", "Discord · invitation unavailable"],
  "thais-foot-external": ["Serwisy zewnętrzne", "External resources"],
  "thais-foot-language": ["Język portalu", "Portal language"],
  "thais-foot-legal": ["Informacje prawne", "Legal information"],
  "thais-foot-links": ["Nawigacja w stopce", "Footer navigation"],
  "thais-foot-player-help": ["Pomoc dla graczy", "Player support"],
  "thais-foot-report": ["Zgłoś błąd", "Report a bug"],
  "thais-foot-twitch": ["Twitch · kategoria Tibia", "Twitch · Tibia category"],
  "thais-home-today": ["Dzisiaj w Oterynie", "Today in Oteryn"],
  "thais-nav-activities": ["Aktywności", "Activities"],
  "thais-nav-bestiary": ["Bestiariusz", "Bestiary"],
  "thais-nav-experience": ["Ranking doświadczenia", "Experience ranking"],
  "thais-nav-explore": ["Poznaj świat", "Explore the world"],
  "thais-nav-players": ["Gracze", "Players"],
  "thais-nav-professions": ["Profesje", "Vocations"],
  "thais-nav-rankings": ["Rankingi i porównania", "Rankings and comparisons"],
  "thais-nav-start": ["Jak zacząć", "Getting started"],
  "thais-nav-world": ["Świat gry", "Game world"],
  "worlds-title": ["Status światów", "World status"],
};

const shellLinkKeys = new Map(inventory.sections.map(({ path, label }) => ['/' + path.replace(/^\//u, ''), label]));
for (const [path, key] of Object.entries({
  '/account/game-logins': 'thais-account-game-logins',
  '/account/privacy/delete': 'shell-account-closure',
  '/admin': 'panel-admin',
  '/download': 'shell-downloads',
  '/forum': 'shell-forum',
  '/help': 'shell-support',
  '/legal/cookies': 'thais-foot-cookies',
  '/password/change': 'thais-account-password',
  '/rankings/experience': 'thais-nav-experience',
  '/support/appeals': 'shell-appeals',
  '/support/report-a-bug': 'thais-foot-report',
  '/status': 'service-status',
  '/support': 'thais-foot-report',
  '/today': 'thais-home-today',
  '/wiki/creatures': 'thais-nav-bestiary',
})) shellLinkKeys.set(path, key);
const shellFragmentKeys = new Map([
  ['#bestiariusz', 'thais-nav-bestiary'],
  ['#jak-zaczac', 'thais-nav-start'],
  ['#profesje', 'thais-nav-professions'],
  ['#status', 'worlds-title'],
]);

function shellHeading(selector, routes, heading = 'h2') {
  const anchors = routes.flatMap((route) => ['', '/pl', '/en'].map((prefix) => 'a[href="' + prefix + route + '"]'));
  return selector + ':has(' + anchors.join(', ') + ') ' + heading;
}

// Each entry names a stable element and the authored text or accessible label
// it exposes. Optional controls depend on the mounted modules and session.
const interiorWorld = '.om-section:has(#portal-world-panel) > summary';
const interiorCommunity = '.om-section:has(#portal-community-panel) > summary';
const shellControls = [
  ['a.skip[href="#main"]', 'skip'],
  ['#portal-menu-toggle span, header#portal-header .om-fallback-menu > summary', 'shell-menu'],
  ['#portal-navigation', 'navigation', 'aria-label'],
  [`#portal-world-button .om-label, ${interiorWorld} .om-label, footer.foot .foot-links .foot-group:first-child h2`, 'thais-nav-world'],
  [`#portal-community-button .om-label, ${interiorCommunity} .om-label, footer.foot .foot-links .foot-group:has(a[href$="/news"]) h2`, 'shell-community'],
  ['#portal-world-panel .om-column:nth-child(1) h2', 'thais-nav-explore'],
  ['#portal-world-panel .om-column:nth-child(2) h2', 'thais-nav-activities'],
  [shellHeading('#portal-community-panel .om-column', ['/online', '/party', '/bazaar', '/guilds', '/deaths']), 'thais-nav-players'],
  [shellHeading('#portal-community-panel .om-column', ['/rankings/experience', '/stats/compare', '/stats/guilds', '/stats/rankings/yesterday']), 'thais-nav-rankings'],
  ['#account-heading, header#portal-header .om-fallback-account > summary', 'stage-my-account'],
  ['#podglad-konta .account-close', 'thais-account-close', 'aria-label'],
  ['#podglad-konta .account-grid, header#portal-header .account-grid', 'thais-account-nav', 'aria-label'],
  [shellHeading(':is(#podglad-konta, #portal-header) .account-grid section', ['/account/characters/new', '/panel/hirelings', '/account/hunts', '/account/journal/reports', '/account/bazaar', '/account/game-logins'], 'h3'), 'thais-account-play'],
  [shellHeading(':is(#podglad-konta, #portal-header) .account-grid section', ['/password/change', '/account/security/wizard', '/account/passkeys', '/account/passkeys/manage', '/account/recovery-key', '/account/sessions'], 'h3'), 'thais-account-security'],
  [shellHeading(':is(#podglad-konta, #portal-header) .account-grid section', ['/account/privacy', '/account/notifications', '/panel/premium', '/panel/payments'], 'h3'), 'thais-account-settings'],
  [shellHeading(':is(#podglad-konta, #portal-header) .account-grid section', ['/support/tickets', '/support/reports'], 'h3'), 'thais-account-requests'],
  ['#podglad-konta form[action$="/logout"] button, header#portal-header form[action$="/logout"] button', 'shell-logout'],
  ['footer.foot .foot-links', 'thais-foot-links', 'aria-label'],
  ['footer.foot .foot-social', 'thais-foot-external', 'aria-label'],
  ['footer.foot .foot-community-status', 'thais-foot-discord-unavailable'],
  [shellHeading('footer.foot .foot-links .foot-group', ['/help']), 'thais-foot-player-help'],
  ['footer.foot .foot-legal', 'thais-foot-legal', 'aria-label'],
  ['footer.foot .foot-langs', 'thais-foot-language', 'aria-label'],
];

async function assertShellCopy(page, locale, target, actor) {
  const caption = (key) => shellCopy[key]?.[locale === 'pl' ? 0 : 1];
  const path = new URL(page.url()).pathname;
  if (path === `/static/thais/shop-${locale}.html`) {
    const alternate = opposite(locale);
    const header = page.locator('header#portal-header');
    const skip = page.locator('a.skip[href="#main"]');
    await expect(skip).toHaveCount(1);
    await expect(skip).toHaveText(caption('skip'));
    const brand = header.locator('a.om-brand');
    await expect(brand).toHaveAttribute('href', `/${locale}/`);
    await expect(brand).toHaveAttribute('aria-label', `Oteryn · ${caption('home-link')}`);
    const navigation = header.locator('nav#portal-navigation');
    await expect(navigation).toHaveAttribute('aria-label', caption('navigation'));
    await expect(navigation.locator(`a.om-top-link[href="/${locale}/news"]`)).toHaveText(caption('shell-news'));
    if (actor === 'anonymous') {
      await expect(navigation.locator(`a.om-login[href="/${locale}/login"]`)).toHaveText(caption('shell-login'));
    }
    const language = page.locator(`footer.foot .foot-langs a[hreflang="${alternate}"]`);
    await expect(language).toHaveAttribute('aria-label', alternate === 'en' ? 'English' : 'Polski');
    await expect(language).toHaveAttribute('href', `/static/thais/shop-${alternate}.html?lang=${alternate}`);
    const legal = page.locator('footer.foot .foot-legal a');
    await expect(legal).toHaveText([caption('shell-terms'), caption('shell-privacy'), caption('thais-foot-cookies')]);
    await expect(legal.first()).toHaveAttribute('href', `/${locale}/legal/terms`);
    await expect(legal.nth(1)).toHaveAttribute('href', `/${locale}/legal/privacy`);
    await expect(legal.last()).toHaveAttribute('href', `/${locale}/legal/cookies`);
  }
  const home = /^\/(?:pl|en)\/?$/u.test(new URL(page.url()).pathname);
  const mobile = page.viewportSize().width <= 960;
  const shell = await page.evaluate(({ controls, home, mobile, signedIn, interiorWorld, interiorCommunity }) => {
    const landmarks = [
      'a.skip[href="#main"]',
      'header#portal-header',
      'header#portal-header a.om-brand',
      'header#portal-header nav#portal-navigation',
      home ? '#portal-navigation #portal-world-button' : interiorWorld,
      home ? '#portal-navigation #portal-community-button' : interiorCommunity,
      '#portal-navigation .om-shop',
      'footer.foot',
      'footer.foot nav.foot-links',
      'footer.foot nav.foot-legal',
      'footer.foot nav.foot-langs a[hreflang="pl"]',
      'footer.foot nav.foot-langs a[hreflang="en"]',
      signedIn ? '#portal-navigation a.om-login[data-account-link]' : '#portal-navigation a.om-login[href$="/login"]',
    ];
    if (signedIn) landmarks.push('dialog#podglad-konta', '#podglad-konta .account-close', '#podglad-konta form[action$="/logout"] button');
    const expectedControl = mobile
      ? (home ? '#portal-menu-toggle[aria-controls="portal-navigation"]' : 'header#portal-header .om-fallback-menu > summary')
      : (home ? '#portal-navigation #portal-world-button' : interiorWorld);
    const missing = landmarks.filter((selector) => document.querySelectorAll(selector).length !== 1);
    if (!document.querySelector(expectedControl)?.checkVisibility()) missing.push(expectedControl + ' (visible)');
    const captions = controls.flatMap(([selector, key, attribute]) =>
      [...document.querySelectorAll(selector)].map((node) =>
        [key, attribute ? node.getAttribute(attribute) : node.textContent]));
    const links = [...document.querySelectorAll('header#portal-header a[href], #podglad-konta a[href], footer.foot a[href]')].map((link) => {
      const { pathname, search, hash } = new URL(link.href);
      let key;
      let text = link.textContent;
      if (link.matches('.brand')) {
        key = 'home-link';
        text = link.getAttribute('aria-label');
      } else if (link.matches('.om-shop')) key = 'shell-shop';
      else if (link.matches('.om-login')) key = link.hasAttribute('data-account-link') ? 'stage-my-account' : 'shell-login';
      else if (link.matches('.om-mobile-only')) key = 'worlds-title';
      else if (link.closest('.foot-social')) key = 'thais-foot-twitch';
      return { pathname, search, hash, key, text, language: link.getAttribute('hreflang'), legal: Boolean(link.closest('footer.foot .foot-legal')) };
    });
    return { missing, captions, links };
  }, { controls: shellControls, home, mobile, signedIn: actor !== 'anonymous', interiorWorld, interiorCommunity });
  expect.soft(shell.missing, target + ': shared shell controls for ' + actor).toEqual([]);
  const errors = [];
  const compare = (where, actual, expected) => {
    if (expected === undefined || normalize(actual ?? '') !== expected) errors.push({ where, actual, expected });
  };
  for (const [key, text] of shell.captions) compare(key, text, caption(key));
  const legalLinks = new Set();
  for (const { pathname, search, hash, key, text, language, legal } of shell.links) {
    const route = pathname.replace(/^\/(?:pl|en)(?=\/|$)/u, '');
    const label = key ?? shellLinkKeys.get(route + search + hash)
      ?? (hash ? shellFragmentKeys.get(hash) : shellLinkKeys.get(route));
    const expected = language?.toUpperCase() ?? (label === 'home-link' ? 'Oteryn · ' + caption(label) : caption(label));
    compare(pathname + search + hash, text, expected);
    if (legal) legalLinks.add(route);
  }
  expect.soft([...legalLinks].sort(), target + ': shared legal links').toEqual(['/legal/cookies', '/legal/privacy', '/legal/terms']);
  expect.soft(errors, target + ': shared navigation and footer copy').toEqual([]);
}

async function assertRouteResponse(response, target, contract = {}) {
  const { status = 200, pathname = target, mediaType = 'text/html', document = true } = contract;
  expect(response?.status(), `${target}: response status`).toBe(status);
  const final = new URL(response.url());
  expect(final.origin, `${target}: final origin`).toBe(portalOrigin.origin);
  expect(final.pathname, `${target}: final path`).toBe(pathname);
  expect(response.headers()['content-type']?.split(';')[0] ?? '', `${target}: content type`).toBe(mediaType);
  if (mediaType === 'text/html') {
    expect(htmlDocument.test(await response.text()), `${target}: HTML ${document ? 'document' : 'fragment'}`).toBe(document);
  }
}

async function assertProfileControls(page, locale) {
  const language = locale === 'pl' ? 0 : 1;
  const form = page.locator('main form');
  const labels = {
    show_guild: ['Pokaż gildię, jeśli gra na to pozwala', 'Show guild when the game permits it'],
    is_main_character: ['Wybierz jako postać główną', 'Select as main character'],
    hidden: ['Ukryj postać', 'Hide character'],
    hide_all_characters: ['Ukryj wszystkie moje postacie', 'Hide all my characters'],
    show_account: ['Pokaż powiązanie z kontem', 'Show account association'],
    show_status: ['Pokaż status', 'Show status'],
    show_house: ['Pokaż dom', 'Show house'],
    show_skills: ['Pokaż umiejętności', 'Show skills'],
    show_deaths: ['Pokaż zgony', 'Show deaths'],
    show_kills: ['Pokaż zabójstwa', 'Show kills'],
    show_online_time: ['Pokaż czas online', 'Show online time'],
    comment: ['Komentarz publiczny (500 znaków)', 'Public comment (500 characters)'],
  };
  for (const [field, copy] of Object.entries(labels)) {
    await expect(form.locator(`label[for="${field}"]`)).toHaveText(copy[language]);
  }
  await expect(form.locator('button[type=submit]')).toHaveText(locale === 'pl' ? 'Zapisz ustawienia' : 'Save settings');
}

const signInCopy = {
  pl: {
    email: 'Adres e-mail',
    password: 'Obecne hasło',
    submit: 'Zaloguj się',
    error: 'Nie udało się zweryfikować żądania. Sprawdź dane i spróbuj ponownie.',
  },
  en: {
    email: 'Email address',
    password: 'Current password',
    submit: 'Sign in',
    error: 'The request could not be verified. Check your details and try again.',
  },
};

async function assertSignInControls(page, locale) {
  const copy = signInCopy[locale];
  const form = page.locator('main form:is([action$="/login"], [action*="/login?next="], [action*="/login?report="])');
  await expect(form.locator('label[for=email]')).toHaveText(copy.email);
  await expect(form.locator('label[for=password]')).toHaveText(copy.password);
  await expect(form.getByRole('button')).toHaveText(copy.submit);
  for (const field of ['email', 'password']) {
    await expect(form.locator(`input[name="${field}"]`), `sign-in requires ${field}`).toHaveJSProperty('required', true);
  }
  const blankSubmissions = await form.evaluate((form) => {
    const email = form.elements.namedItem('email');
    const password = form.elements.namedItem('password');
    const button = form.querySelector('button');
    const original = [email.value, password.value];
    try {
      return [email, password].map((input) => {
        email.value = 'parity@example.invalid';
        password.value = 'Local validation fixture';
        input.value = '';
        const other = input === email ? password : email;
        let invalid = false;
        const onInvalid = () => { invalid = true; };
        // Only exercise the browser submission when the blank field blocks it.
        if (!form.noValidate && !button.formNoValidate && input.validity.valueMissing && other.validity.valid) {
          input.addEventListener('invalid', onInvalid);
          try {
            HTMLFormElement.prototype.requestSubmit.call(form, button);
          } finally {
            input.removeEventListener('invalid', onInvalid);
          }
        }
        return { field: input.name, invalid, message: input.validationMessage };
      });
    } finally {
      [email.value, password.value] = original;
    }
  });
  for (const { field, invalid, message } of blankSubmissions) {
    expect(invalid, `blank sign-in ${field} blocks submission`).toBe(true);
    expect(message, `blank sign-in ${field} has a native validation message`).not.toBe('');
  }
}

const missingSampleId = '019a541b-a000-7000-8000-000000000001';

function sample(route, locale) {
  return route
    .replace(/\{(?:lang|locale|language)\}/gu, locale)
    .replace(/^\/\{code\}(?=\/)/u, `/${locale}`)
    .replaceAll('{DISABLE_PATH}', '/mfa/disable')
    .replaceAll('{revision}', '0')
    .replaceAll('{kind}', route.includes('stats/rankings') ? 'yesterday' : route.includes('rankings') ? 'experience' : 'items')
    .replaceAll('{tab}', 'experience')
    .replaceAll('{title}', 'players')
    .replace('/static/status/{asset}', '/static/status/status.css')
    .replace('/news/{slug}/discussion', '/news/browser-lantern-festival/discussion')
    .replaceAll('{slug}', route.startsWith('/admin/pages/') ? 'rules' : 'missing-e2e')
    .replace(/\{(?:floor|zoom|x|y)\}/gu, '0')
    .replace(/\{(?:name|key|family|channel|filename|\*target|\*rest)\}/gu, 'missing-e2e')
    .replace(/\{[^{}]+\}/gu, missingSampleId);
}

// Inventory statuses describe the authenticated actors. Login redirects and
// public protocol refusals have their own expectations for the anonymous crawl.
const signInRequired = /^\/(?:account(?:$|\/(?!passkeys$))|mfa(?:\/challenge)?$|atlas\/places$|(?:panel|collection|collection-pvp|pass|puzzles|shop)(?:\/|$)|support\/(?:reports|tickets)(?:\/|$))/u;
const fragments = new Set(['/announcements/ticker', '/today/widget']);
// Requests for unavailable assets that negotiate an HTML refusal keep the
// document contract. This list covers resources served outside the HTML shell.
const resources = new Map([
  ['/forum-assets/forum.css', 'text/css'],
  ['/forum-assets/forum.js', 'application/javascript'],
  ['/admin/analytics/data', 'application/json'],
  ['/admin/system/data', 'application/json'],
  ['/admin/charts/charts.css', 'text/css'],
  ['/admin/charts/tickets-opened.csv', 'text/csv'],
  ['/admin/operations/rate-limits.csv', 'text/csv'],
  ['/admin/analytics/creatures/data', 'application/json'],
  ['/admin/analytics/activity/data', 'application/json'],
  ['/admin/analytics/levels/data', 'application/json'],
  ['/admin/analytics/health/data', 'application/json'],
  ['/admin/analytics/economy/data', 'application/json'],
  ['/console/monitoring/logs.js', 'text/javascript'],
  ['/admin/console/world-ops.js', 'text/javascript'],
  ['/api/v1/account/summary', ''],
  ['/api/v1/feed', ''],
  ['/api/v1/game-auth/native-characters', 'application/json'],
  ['/api/v1/stats/watches', ''],
  ['/api/v1/worlds', 'application/json'],
  ['/v1/client/directory', 'application/json'],
  ['/atlas/delivery.css', 'text/css'],
  ['/favicon.ico', 'image/svg+xml'],
  ['/news/rss.xml', 'application/rss+xml'],
  ['/events/calendar.css', 'text/css'],
  ['/events/upcoming.ics', 'text/calendar'],
  ['/healthz', 'text/plain'],
  ['/metrics', ''],
  ['/oauth/authorize', 'application/json'],
  ['/readyz', ''],
  ['/register/abuse.js', 'text/javascript'],
  ['/robots.txt', 'text/plain'],
  ['/sitemap.xml', 'application/xml'],
  ['/status/incidents.atom', 'application/atom+xml'],
  ['/static/playerdata/hunts.css', 'text/css'],
  ['/static/css/support-tickets.css', 'text/css'],
  ['/static/status/status.css', 'text/css'],
]);
const screenshotPath = /^\/(?:admin\/)?support\/tickets\/([^/]+)\/attachments\/([^/]+)$/u;
const packagePath = /^\/download\/(stable|beta)\/([a-z0-9][a-z0-9.-]*)\/(windows|macos|linux)\/(x86_64|arm64|x86)$/u;
const playerJson = new Set(['/account/journal/reports/notes/export', '/account/journal/reports/weekly-note/export', '/atlas/places/participation', '/atlas/private-markers']);

function routeContract(target, inventoryStatus, actor, locale) {
  const [, prefix] = /^\/(en|pl)(?=\/|$)/u.exec(target) ?? [];
  const lang = prefix ?? locale;
  const route = prefix ? target.slice(prefix.length + 1) : target;
  // The overview links the owned character, but the local stack has no G-10 source evidence.
  const coldOwnerPanel = actor === 'player' && /^\/panel\/(?:items\/[^/]+\/[^/]+|history\/[^/]+\/(?:bank|(?:market|trades)\/[^/]+))$/u.test(route);
  // These pages read Game projections the browser crawl leaves cold.
  const coldProjection = coldOwnerPanel || route === '/wiki/creatures' || route === '/console/worlds/daily'
    || /^\/characters\/[^/]+\/(?:skills|deaths)$/u.test(route);
  const missingFixture = /^\/(?:shop\/test-checkout\/[^/]+|account\/characters\/[^/]+\/(?:achievements|equipment|outfit))$/u.test(route);
  const missingInvite = route === '/staff-invite' || /^\/referrals\/[^/]+$/u.test(route);
  let status = inventoryStatus ?? (coldProjection ? 503 : missingFixture ? 404 : missingInvite ? 403 : 200);
  // The portal does not mount these routes (the death history: authz/local-limitations.json),
  // and the anonymous sign-in gate answers only routes the router matches.
  const unmounted = ['/oauth/challenge', '/metrics', '/journal-reminders/worker.js', '/account/journal/reminders'].includes(route)
    || /^\/account\/journal\/[^/]+\/deaths$/u.test(route);
  if (unmounted) status = 404;
  if (route === `/forum/profiles/${missingSampleId}`) status = 404;
  if (route === `/admin/world-status/${lang}/${missingSampleId}`) status = 404;
  const missingEditorialRecord = new RegExp(`^/admin/(?:discovery/(?:pages|news|events|announcements)/${missingSampleId}|(?:announcements|news)/${missingSampleId}/revisions|(?:announcements|events|news)/${missingSampleId}/preview/${lang}/0|pages/rules/preview/${lang}/0)$`, 'u');
  if (missingEditorialRecord.test(route)) status = 404;
  if (['/denied', '/invalid', `/worlds/${missingSampleId}/uptime`, `/admin/charts/${missingSampleId}`,
    `/admin/errors/${missingSampleId}`, `/admin/incidents/${missingSampleId}`, `/admin/newsletter/${missingSampleId}`,
    `/admin/support/tickets/${missingSampleId}`, `/admin/world-operations/${missingSampleId}`,
    `/admin/news/discussions/${missingSampleId}`, `/announcements/${missingSampleId}`, `/news/media/${missingSampleId}`].includes(route)) status = 404;
  if (['/characters/missing-e2e', '/faq/missing-e2e', '/wiki/missing-e2e',
    '/admin/console/enforcement', '/admin/moderation/enforcement/confirm',
    '/admin/world/import', '/sitemap-wiki.xml', `/console/commands/${missingSampleId}`,
    `/console/reports/${missingSampleId}`].includes(route)) status = 404;
  // The inventory probes the OAuth step-up route without a return parameter.
  if (route === '/mfa/oauth') status = 400;
  if (route === '/admin/commerce/wallet') status = 422;
  if (/^\/(?:rankings\/loyalty\/[^/]+|account\/sanctions\/[^/]+|(?:admin\/)?support\/tickets\/[^/]+\/attachments\/[^/]+)$/u.test(route)) status = 404;
  if (route === '/admin/pass/operator' && actor !== 'staff') status = 403;
  let pathname = target;
  if (target === '/') pathname = `/${locale}/`;
  if (target === '/forgot-password') pathname = `/${locale}${target}`;
  if (target === '/events') pathname = `/${locale}/events`;
  const consoleRoute = /^\/console(?:\/|$)/u.test(route);
  if (actor === 'staff') {
    if (route === '/console') return { status: 200, pathname: '/console/dashboard', document: true };
    if (/^\/admin\/operational-mail(?:\/|$)/u.test(route)) status = 403;
    // The crawl's staff roles lack the integrity case and analytics grants.
    if (/^\/console\/integrity(?:\/(?:accounts\/[^/]+|alerts|cases\/[^/]+|rules(?:\/[^/]+)?|watchlist))?$/u.test(route)) status = 403;
    // OTERYN_ADMIN_INTEGRITY_FLAGS is off in the harness, so the flags page is not routed.
    if (route === '/console/integrity/flags') status = 404;
    // PORTAL_ADMIN_ANALYTICS_OVERVIEW_ENABLED is off in the harness, so the overview is not routed.
    if (/^\/console\/analytics\/overview(?:\.css)?$/u.test(route)) status = 404;
  }
  // World operation planning needs a per-world grant the crawl actor does not hold.
  if (actor === 'staff' && route === '/admin/world-operations') status = 403;
  // The sampled channel, platform and architecture are not valid package selectors.
  if (route === `/download/missing-e2e/${missingSampleId}/${missingSampleId}/${missingSampleId}`) status = 400;
  if (route === `/download/${missingSampleId}` || route === '/download/missing-e2e') status = 404;
  if (actor === 'anonymous') {
    if (consoleRoute) return { status: 200, pathname: '/login', document: true };
    if (!unmounted && ((signInRequired.test(route) && route !== '/admin/pass/operator') || route === '/password/change')) {
      return { status: 200, pathname: route === '/password/change' ? '/login' : `/${lang}/login`, document: true };
    }
    if (route === '/atlas/private-markers' || route.startsWith('/atlas/bestiary/')) status = 401;
    if (route === '/atlas/places/participation' || route === '/bazaar/items/new' || route.startsWith('/support/appeals')) status = 403;
  }
  if (actor === 'player') {
    if (route === '/atlas/bestiary') status = 503;
    if (consoleRoute) return { status: 403, pathname, document: true };
    if (['/login', '/mfa/login', '/mfa/challenge'].includes(route)) pathname = `/${lang}/`;
    if (route === '/register') pathname = '/account';
    if (route === '/mfa/disable') pathname = `/${lang}/mfa`;
    if (route === '/email-change/recover') pathname = `/${lang}/account/security/email`;
    if (route === '/account/security') pathname = `/${lang}/password/change`;
    if (route === '/account/privacy/export') pathname = `/${lang}/account/sudo`;
  }
  const packageMatch = packagePath.exec(route);
  if (packageMatch) {
    const [, channel, build, platform, architecture] = packageMatch;
    const target = `https://downloads.oteryn.com/updates/${channel}/targets/channels/${channel}/releases/${build}/${platform}/${architecture}/`;
    return { status: 307, pathname, mediaType: '', document: false,
      packageLocation: new RegExp(`^${escapeRegex(target)}[a-f0-9]{64}\\.client\\.zip$`) };
  }
  if (fragments.has(route)) return { status, pathname, document: false };
  // The parity crawl uses a published news article while the route probe uses an absent slug.
  if (route === '/news/browser-lantern-festival/discussion') return { status: 200, pathname, document: true };
  if (route === '/status/notices') return { status: 204, pathname, mediaType: '', document: false };
  if (route === `/status/incidents/${missingSampleId}`) return { status: 404, pathname, mediaType: 'text/plain', document: false };
  if (route === '/events/missing-e2e/event.ics') return { status: 404, pathname, mediaType: '', document: false };
  const json = /^\/atlas\/spawns-text\/(?:pl|en)$/u.test(route) || (actor === 'player' && playerJson.has(route));
  const mediaType = json ? 'application/json' : resources.get(route);
  if (mediaType !== undefined) return { status, pathname, mediaType, document: false };
  return { status, pathname, document: true };
}

function destinations(actor, locale) {
  const targets = new Map();
  for (const row of expectations) {
    if (row.actor === 'gm') continue;
    if (row.method !== 'GET' || (row.actor === 'staff') !== (actor === 'staff')) continue;
    const staffRoute = /^\/(?:\{lang\}\/)?(?:admin|console)(?:\/|$)/u.test(row.route);
    // Dedicated route probes can exercise staff-only URLs with a nonstaff actor.
    // Keep those refusals out of the public navigation parity check.
    if (staffRoute && actor !== 'staff' && row.actor !== 'game_master_senior') continue;
    targets.set(sample(row.route, locale), row.crawlStatus ?? row.status);
  }
  for (const row of inventory.routes) {
    const staff = /^\/(?:\{lang\}\/)?(?:admin|console)(?:\/|$)/u.test(row.route);
    if (row.methods.includes('GET') && staff === (actor === 'staff')) {
      const path = sample(row.route, locale);
      if (!targets.has(path)) targets.set(path, undefined);
    }
  }
  if (actor === 'staff') {
    for (const path of [announcementsPath, announcementEditor, `${announcementsPath}/{id}/edit`]) {
      targets.set(sample(path, locale), path.endsWith('/edit') ? 404 : 200);
    }
  } else {
    targets.set(`/${locale}/wiki/creatures`, 503);
  }
  return targets;
}

async function addLinkedPages(page, targets, knownRoutes, locale, actor) {
  const paths = await page.locator('a[href]:not([hreflang], [download])').evaluateAll((links) =>
    links.flatMap((link) => {
      const href = link.getAttribute('href');
      if (!URL.canParse(href, link.baseURI)) return [];
      const url = new URL(href, link.baseURI);
      // Do not replay links carrying query parameters, fragments or signed tokens.
      return url.origin === location.origin && !url.search && !url.hash ? [url.pathname] : [];
    }));
  for (const path of paths) {
    if (new RegExp(`^/(?:admin/)?${opposite(locale)}(?:/|$)`, 'u').test(path)) continue;
    if (/^\/language\/|\/(?:confirm|revert|reset-password)\/[^/]+$/u.test(path)) continue;
    const staff = /^\/(?:pl\/|en\/)?(?:admin|console)(?:\/|$)/u.test(path);
    // Another group owns known routes. Newly discovered destinations stay
    // with the group that found them so rendered links still extend coverage.
    if (staff !== (actor === 'staff') || knownRoutes.has(path) || targets.has(path)) continue;
    targets.set(path, undefined);
  }
}

const localeQueryRoute = /^\/(?:news(?:\/[^/]+)?|today(?:\/(?:data|widget))?|announcements\/ticker|console\/(?:agents|analytics-catalog)|admin\/(?:news(?:\/.*)?|media|console\/(?:access|approvals|audit|players|sanctions)))$/u;

const validationMessages = 'main [role=alert], main .op-error, main [aria-live]:not([aria-live=off])';

async function nativeValidation(page, locale, checked, uncovered) {
  const pathname = new URL(page.url()).pathname;
  const forms = page.locator('form');
  for (let index = 0; index < await forms.count(); index++) {
    const form = forms.nth(index);
    const { method, action, result } = await form.evaluate((form) => {
      const field = Array.from(form.elements).find((element) =>
        element.willValidate && (element.required || element.type === 'email') &&
        element.matches('input:not([type=hidden], [type=radio]), textarea, select') && element.getClientRects().length &&
        !element.closest('details:not([open])'));
      const button = Array.from(form.elements).find((element) =>
        element.type === 'submit' && !element.disabled && !element.formNoValidate && element.getClientRects().length &&
        !element.closest('details:not([open])'));
      // Named controls such as "action" shadow HTMLFormElement properties.
      const action = button?.getAttribute('formaction') ?? form.getAttribute('action') ?? '';
      const method = button?.getAttribute('formmethod') ?? form.getAttribute('method') ?? 'get';
      const details = { action: new URL(action || location.href, form.baseURI).pathname, method, result: null };
      if (!field || !button || form.noValidate) return details;
      const original = { value: field.value, checked: field.checked, selectedIndex: field.selectedIndex };
      if (field.type === 'checkbox') field.checked = false;
      else if (field.tagName === 'SELECT') field.selectedIndex = -1;
      else field.value = field.required ? '' : 'invalid-email';

      try {
        // Submit only if the real browser constraint already rejects the input.
        if (field.validity.valid) return details;
        let invalidEvent = false;
        field.addEventListener('invalid', () => { invalidEvent = true; }, { once: true });
        HTMLFormElement.prototype.requestSubmit.call(form, button);
        details.result = { invalidEvent, message: field.validationMessage, custom: field.validity.customError };
        return details;
      } finally {
        if (field.type === 'checkbox') field.checked = original.checked;
        else if (field.tagName === 'SELECT') field.selectedIndex = original.selectedIndex;
        else field.value = original.value;
      }
    });
    const name = `${method.toUpperCase()} ${action} (form ${index + 1})`;
    if (!result) {
      uncovered.add(name);
      continue;
    }
    expect.soft(result.invalidEvent, name).toBe(true);
    expect.soft(result.message.length, name).toBeGreaterThan(0);
    // The browser supplies native UI strings. Check authored custom messages
    // and DOM feedback against the portal's catalogs.
    if (result.custom) assertText(result.message, locale, name, pathname);
    for (const message of await page.locator(validationMessages).allInnerTexts()) {
      assertText(message, locale, name, pathname);
    }
    checked.add(name);
  }
}

function posted(page, path) {
  return page.waitForResponse((response) =>
    response.request().method() === 'POST' && new URL(response.url()).pathname === path);
}

// Keep the editorial expectations independent of the Fluent resources.
const announcementLabels = {
  heading: ["Ogłoszenia", "Announcements"],
  list: ["Lista", "List"],
  create: ["Utwórz ogłoszenie", "Create announcement"],
  instructions: ["Szkice są prywatne. Opublikowane ogłoszenia są publiczne. Daty wpisuj w formacie RFC3339 (UTC). Edytuj jednocześnie tekst angielski i polskie tłumaczenie. Aby zatwierdzić bieżące tłumaczenie, ustaw nową datę zatwierdzenia.", "Drafts are private. Published announcements are public. Enter dates in RFC3339 (UTC). Edit the English source and Polish translation together. Set a new approval timestamp to approve the current translation."],
  draft: ["Szkic", "Draft"],
  published: ["Opublikowane", "Published"],
  info: ["Informacja", "Information"],
  maintenance: ["Prace techniczne", "Maintenance"],
  warning: ["Ostrzeżenie", "Warning"],
  save: ["Zapisz ogłoszenie", "Save announcement"],
  publication_state: ["Publikacja", "Publication"],
  severity: ["Ważność", "Severity"],
  starts_at: ["Początek (UTC)", "Starts at (UTC)"],
  ends_at: ["Koniec (UTC, opcjonalny)", "Ends at (UTC, optional)"],
  title: ["Tytuł (angielski)", "Title (English)"],
  body: ["Treść (angielska)", "Body (English)"],
  action_label: ["Etykieta akcji (angielska)", "Action label (English)"],
  action_url: ["Ścieżka akcji", "Action path"],
  title_pl: ["Tytuł (polski)", "Title (Polish)"],
  body_pl: ["Treść (polska)", "Body (Polish)"],
  action_label_pl: ["Etykieta akcji (polska)", "Action label (Polish)"],
  translation_published_at: ["Data zatwierdzenia tłumaczenia (UTC)", "Translation approved at (UTC)"],
};
const announcementCopy = (locale, key) => announcementLabels[key][locale === 'pl' ? 0 : 1];

async function assertAnnouncements(page, locale, target) {
  const copy = (key) => announcementCopy(locale, key);
  const main = page.locator('main');
  await expect(page).toHaveTitle(`${copy('heading')} · Oteryn`);
  await expect(main.locator('h1')).toHaveText(copy('heading'));
  await expect(main.locator(`a[href="${announcementsPath}"]`)).toHaveText(copy('list'));
  await expect(main.locator(`a[href="${announcementEditor}"]`)).toHaveText(copy('create'));
  if (target !== announcementsPath) {
    const action = target === announcementEditor ? announcementsPath : target;
    const form = main.locator(`form[action="${action}"]`);
    await expect(form.locator('p')).toHaveText(copy('instructions'));
    for (const field of [
      'publication_state', 'severity', 'starts_at', 'ends_at', 'title', 'body', 'action_label',
      'action_url', 'title_pl', 'body_pl', 'action_label_pl', 'translation_published_at',
    ]) {
      await expect(form.locator(`label[for="${field}"]`)).toHaveText(copy(field));
    }
    await expect(form.locator('select[name=publication_state] option')).toHaveText(['draft', 'published'].map(copy));
    await expect(form.locator('select[name=severity] option')).toHaveText(['info', 'maintenance', 'warning'].map(copy));
    await expect(form.getByRole('button')).toHaveText(copy('save'));
  }
}

async function refusedForm(page, locale, form, fields, status, message) {
  const { url, data } = await form.evaluate(form => ({
    url: new URL(form.getAttribute('action') || document.location.href, form.baseURI).href,
    data: Object.fromEntries(new FormData(form)),
  }));
  expect(data._csrf, 'the rendered form supplies its own CSRF proof').toBeTruthy();
  const response = await page.request.post(url, {
    form: { ...data, ...fields },
    headers: { origin: new URL(url).origin, accept: 'text/html', 'accept-language': locale },
    maxRedirects: 0,
  });
  try {
    expect(response.status(), new URL(response.url()).pathname).toBe(status);
    expect(response.headers()['content-type']).toContain('text/html');
    const html = await response.text();
    expect(html).toContain(`<html lang="${locale}"`);
    expect(html).toContain(message ?? catalogText(`crates/ui/i18n/${locale}.ftl`, `error-${status}-description`));
  } finally {
    await response.dispose();
  }
}

async function assertPasswordRefusal(page, locale, actor, staffAccount) {
  const requiresTotp = Boolean(staffAccount);
  await submit(page, 'main form', {
    current_password: 'Incorrect local password!',
    ...(requiresTotp ? { totp: await freshTotpCode(staffAccount) } : {}),
  });
  await expect(page.locator('main [role=alert]')).toHaveText(
    catalogText(`crates/identity/src/credentials_${locale}.ftl`, requiresTotp ? 'sudo-mfa-refused' : 'sudo-refused'),
  );
  await assertDocument(page, locale, 'password confirmation refusal', actor);
}

async function serverValidation(page, locale, actor, target, targets, staffAccount) {
  const pathname = new URL(page.url()).pathname;
  const ui = `crates/ui/i18n/${locale}.ftl`;
  if ((actor === 'player' && pathname === `/${locale}/account/sudo`)
      || (actor === 'staff' && pathname === `/${locale}/admin/roles/confirm`)) {
    await assertPasswordRefusal(page, locale, actor, staffAccount);
  }
  if (actor === 'player' && pathname === `/${locale}/account/privacy/delete`) {
    await refusedForm(page, locale, page.locator('main form'), {
      current_password: 'Incorrect local password!', confirmation: 'NOT_TERMINATE',
    }, 422);
  }
  if (actor === 'staff' && pathname === '/admin/roles') {
    const roleForm = action => page.locator(`main form:has(button[value="${action}"])`);
    for (const [action, fields, status, description] of [
      ['create', { permissions: 'unknown.permission' }, 400],
      ['create-grant-role', { key: 'invalid-grant', reason: 'unknown_reason' }, 422, 'staff-action-reason-invalid'],
      ['set-permissions', { permissions: 'unknown.permission' }, 400],
      ['grant', { account: 'not-an-account-id', reason: 'role_assignment' }, 422],
      ['revoke', { account: 'not-an-account-id' }, 422],
    ]) {
      await test.step(`refuse invalid role ${action}`, () => refusedForm(
        page, locale, roleForm(action), { action, ...fields }, status,
        description && catalogText(ui, description),
      ));
    }
  }
  if (actor === 'staff' && pathname === '/admin/commerce') {
    const invalid = catalogText(`crates/admin/src/commerce/${locale}.ftl`, 'invalid');
    for (const [action, fields] of [
      ['grant', { days: '400' }],
      ['revoke', { target: 'not-an-account-id' }],
      ['adjust', { amount: '0' }],
      ['refund', { target: 'not-a-payment-id' }],
    ]) {
      const form = page.locator(`main form[action="/admin/commerce/${action}"]`);
      await refusedForm(page, locale, form, {
        target: '019a541b-a000-7000-8000-000000000001',
        reason: 'Localized validation fixture',
        ...fields,
      }, 422, invalid);
    }
  }
  if (actor === 'staff' && announcementEdit.test(pathname)) {
    await refusedForm(page, locale, page.locator('main form'), { starts_at: 'invalid-date' }, 422);
  }
  if (actor === 'player' && target === `/${locale}/password/change`) {
    await submit(page, 'main form', {
      current_password: 'Incorrect local password!',
      password: 'Synthetic replacement password!',
      password_confirmation: 'Mismatched replacement password!',
    });
    await expect(page.locator('main [role=alert]')).toHaveText(
      catalogText(`crates/identity/src/credentials_${locale}.ftl`, 'refused'),
    );
    await assertDocument(page, locale, 'password change refusal', actor);
  }
  if (actor === 'player' && target === `/${locale}/support/reports/create`) {
    await submit(page, 'main form', { target_reference: ' ', evidence_summary: 'Parity fixture' });
    await expect(page.locator('main [role=alert]')).toHaveText(
      catalogText(`crates/support/src/reports/${locale}.ftl`, 'invalid'),
    );
    await assertDocument(page, locale, 'report validation refusal', actor);
  }
  if (actor === 'player' && target === `/${locale}/support/tickets/create`) {
    const response = posted(page, `/${locale}/support/tickets`);
    await submit(page, 'main form', { subject: ' ', body: 'Parity fixture' });
    expect((await response).status()).toBe(422);
    await expect(page.locator('main h1')).toHaveText(catalogText(ui, 'error-422-title'));
    await expect(page.locator('main h1 + p')).toHaveText(catalogText(ui, 'error-422-description'));
    await assertDocument(page, locale, 'ticket validation refusal', actor);
    expect((await page.goto(target)).status()).toBe(200);
    await submit(page, 'main form', { subject: 'Parity fixture', body: 'Synthetic support inquiry' });
    await expect(page).toHaveURL(/support\/tickets\/[a-f0-9-]+$/u);
    targets.set(new URL(page.url()).pathname, 200);
  }
  if (actor === 'staff' && target === announcementEditor) {
    const valid = { starts_at: new Date().toISOString(), title: 'Parity fixture', body: 'Parity fixture' };
    for (const [name, fields] of [
      ['all required fields blank', { starts_at: '', title: '', body: '' }],
      ['malformed start date', { ...valid, starts_at: 'invalid-date' }],
      ['blank start date with valid title and body', { ...valid, starts_at: '' }],
      ['blank title', { ...valid, title: '' }],
      ['blank body', { ...valid, body: '' }],
    ]) {
      await test.step(name, async () => {
        await assertRouteResponse(await page.goto(target), target);
        const [response] = await Promise.all([
          posted(page, announcementsPath),
          submit(page, 'main form', fields),
        ]);
        expect(response.status()).toBe(422);
        await expect(page.locator('main')).toContainText(catalogText(`crates/ui/i18n/${locale}.ftl`, 'error-422-description'));
        await assertDocument(page, locale, 'announcement validation refusal', actor);
      });
    }
    await test.step('save and reopen a maintenance draft', async () => {
      await assertRouteResponse(await page.goto(target), target);
      const selector = `main form[action="${announcementsPath}"]`;
      const form = page.locator(selector);
      await form.locator('[name=publication_state]').selectOption('draft');
      await form.locator('[name=severity]').selectOption('maintenance');
      const [response, navigation] = await Promise.all([
        posted(page, announcementsPath),
        page.waitForNavigation(),
        submit(page, selector, valid),
      ]);
      expect(response.status()).toBe(303);
      const editPath = response.headers().location;
      expect(editPath).toMatch(announcementEdit);
      await assertRouteResponse(navigation, editPath);
      await assertDocument(page, locale, editPath, actor);
      await assertAnnouncements(page, locale, editPath);
      const editor = page.locator(`main form[action="${editPath}"]`);
      for (const [field, value] of [['publication_state', 'draft'], ['severity', 'maintenance']]) {
        const select = editor.locator(`select[name="${field}"]`);
        await expect(select).toHaveValue(value);
        await expect(select.locator('option:checked')).toHaveText(announcementCopy(locale, value));
      }
      await expect(editor.locator('[name=title]')).toHaveValue(valid.title);
      await expect(editor.locator('[name=body]')).toHaveValue(valid.body);
      expect(Date.parse(await editor.locator('[name=starts_at]').inputValue())).toBe(Date.parse(valid.starts_at));
      targets.set(editPath, 200);
    });
  }
}

const missingProfile = '/account/characters/missing-e2e/profile';
const projectionEpoch = '3';
const checkoutPrefix = '/native-account/coin-checkout/';

async function publishGameFixture(route, fields, identity) {
  const base = new URL(process.env.PORTAL_ACCOUNT_CLOSURE_BASE_URL);
  if (!['localhost', '127.0.0.1', '[::1]'].includes(base.hostname)) {
    throw new Error('Ownership fixtures require a loopback authority');
  }
  const directory = path.dirname(process.env.OTERYN_INTERNAL_TLS_CLIENT_CA_FILE);
  const payload = JSON.stringify(fields);
  const { status, body } = await new Promise((resolve, reject) => {
    const request = https.request(new URL(route, base), {
      method: 'POST',
      agent: false, // see gamePeer in ../outbox-helpers.mjs
      ca: fs.readFileSync(process.env.OTERYN_INTERNAL_TLS_CLIENT_CA_FILE),
      cert: fs.readFileSync(path.join(directory, `${identity}.pem`)),
      key: fs.readFileSync(path.join(directory, `${identity}-key.pem`)),
      minVersion: 'TLSv1.3',
      ALPNProtocols: ['http/1.1'],
      headers: { 'content-type': 'application/json', 'content-length': Buffer.byteLength(payload) },
      timeout: 10_000,
    }, (response) => {
      let body = '';
      response.setEncoding('utf8');
      response.on('data', (chunk) => { body += chunk; });
      response.on('end', () => resolve({ status: response.statusCode, body }));
      response.on('error', reject);
    });
    request.on('error', reject);
    request.on('timeout', () => request.destroy(new Error('Ownership fixture publication timed out')));
    request.end(payload);
  });
  expect(status, fields.operation).toBe(200);
  return JSON.parse(body);
}

async function publishOwnershipFixture(route, fields) {
  return publishGameFixture(`/internal/v1/game-auth/native-account-characters${route}`, {
    contract_version: 1,
    source_authority: process.env.OTERYN_LCFA_SOURCE_AUTHORITY,
    projection_epoch: projectionEpoch,
    ...fields,
  }, 'closure-portfolio');
}

const unixSeconds = () => String(Math.floor(Date.now() / 1000));

async function publicProfileWitness() {
  const [projection] = await query('SELECT highest_epoch::text AS epoch FROM public_projection_state WHERE id=1');
  return {
    contract_version: 1,
    source_authority: process.env.PORTAL_PUBLIC_PROJECTIONS_AUTHORITY,
    projection_epoch: projection.epoch || '1',
  };
}

async function publishPublicProfileWatermark() {
  const observed = unixSeconds();
  const reply = await publishGameFixture('/internal/v1/game-public/watermark', {
    ...await publicProfileWitness(), operation: 'PublishPublicProjectionWatermarkV1', family: 'character_profile',
    complete_through: observed, observed_at: observed,
  }, 'panel-public-projections');
  expect(reply, 'public profile watermark').toEqual({
    contract_version: 1, result: expect.stringMatching(/^(?:accepted|superseded)$/u),
  });
}

async function publishOwnership(email, ownedCharacterName) {
  const [character] = await query(`
    SELECT a.id AS account_id, uuidv7() AS character_id, w.id AS world_id
    FROM accounts a CROSS JOIN world_status w
    WHERE a.email = $1 AND w.name = 'Local Bazaar World'
    ORDER BY w.id LIMIT 1
  `, [email]);
  expect(character, 'local harness world for the ownership fixture').toBeDefined();
  const reply = await publishOwnershipFixture('', {
    operation: 'PublishAccountCharactersV1',
    account_id: character.account_id,
    projection_revision: '1',
    source_observed_at: unixSeconds(),
    characters: [{
      character_id: character.character_id,
      world_id: character.world_id,
      name: ownedCharacterName,
      availability: 'AVAILABLE',
    }],
  });
  expect(reply, 'owned character snapshot').toEqual({ contract_version: 1, result: 'accepted' });
  const baseline = await query(`INSERT INTO pd_ownership_baselines(
    character_id, account_id, world_id, character_revision, from_projection_revision,
    to_projection_revision, projection_epoch, recovery_generation
  ) SELECT c.character_id, c.account_id, c.world_id, 1, s.projection_revision::numeric,
      s.projection_revision::numeric, s.projection_epoch::numeric, 3
    FROM account_characters c JOIN account_character_snapshots s USING (account_id)
    WHERE c.character_id=$1 AND c.account_id=$2 AND c.world_id=$3 AND NOT s.invalid
    RETURNING character_id`, [character.character_id, character.account_id, character.world_id]);
  expect(baseline).toEqual([{ character_id: character.character_id }]);
  const profile = await publishGameFixture('/internal/v1/game-public/character-profile', {
    ...await publicProfileWitness(), operation: 'PublishCharacterProfileV1', character_id: character.character_id,
    projection_revision: '1', source_observed_at: unixSeconds(),
    profile: [{world_id: character.world_id, name: ownedCharacterName, vocation: 4, level: '412',
      guild: [], guild_visible: false}],
  }, 'panel-public-projections');
  expect(profile, 'public profile snapshot').toEqual({ contract_version: 1, result: 'accepted' });
  await publishPublicProfileWatermark();
  return character;
}

async function ownershipWatermark() {
  const [watermark] = await query(`
    SELECT stamp, COALESCE(
      highest_epoch = $1 AND watermark_epoch = $1 AND source_authority = $2
      AND complete_through BETWEEN stamp - 5 AND stamp,
      false
    ) AS fresh
    FROM account_character_feed
    CROSS JOIN (SELECT floor(extract(epoch FROM clock_timestamp()))::bigint AS stamp) clock
    WHERE id = 1
  `, [projectionEpoch, process.env.OTERYN_LCFA_SOURCE_AUTHORITY]);
  expect(watermark, 'local ownership feed').toBeDefined();
  return watermark;
}

async function ensureFreshOwnership() {
  const watermark = await ownershipWatermark();
  // Reuse the verified watermark while it is recent. Publishing the same
  // second twice is superseded by the authority.
  if (watermark.fresh) return;
  const reply = await publishOwnershipFixture('/watermark', {
    operation: 'PublishProjectionWatermarkV1',
    complete_through: watermark.stamp,
    observed_at: watermark.stamp,
  });
  expect(reply, 'ownership watermark publication').toEqual({
    contract_version: 1,
    result: expect.stringMatching(/^(?:accepted|superseded)$/u),
  });
  expect((await ownershipWatermark()).fresh, `ownership watermark after ${reply.result}`).toBe(true);
}

async function seedCheckout(page, email) {
  const db = pool();
  try {
    // Persist the same quote and awaiting-payment order shape as the native API
    // in the disposable database. The browser GET binds the real sandbox intent.
    const { rows: [order] } = await db.query(`
      WITH quote AS (
        INSERT INTO coin_purchase_quotes
          (id, payer_account_id, package_id, coins, minor_units, currency, exponent, environment, expires_at, consumed_at)
        SELECT uuidv7(), id, uuidv7(), 12, 1000, 'PLN', 2, 'testing', now() + interval '5 minutes', now()
        FROM accounts WHERE email = $1
        RETURNING id, payer_account_id, package_id, coins, minor_units, currency, exponent, environment
      ), fixture AS (SELECT *, uuidv7() AS order_id FROM quote)
      INSERT INTO coin_purchase_orders
        (id, payer_account_id, request_id, quote_id, package_id, coins, minor_units, currency, exponent,
         environment, payment_intent_id, state, checkout_url, code)
      SELECT order_id, payer_account_id, uuidv7(), id, package_id, coins, minor_units, currency, exponent,
        environment, uuidv7(), 'awaiting_payment', $2 || order_id, 'COIN_ORDER_AWAITING_PAYMENT'
      FROM fixture
      RETURNING id, payer_account_id
    `, [email, new URL(checkoutPrefix, page.url()).href]);
    expect(order, 'disposable order belongs to the registered player').toBeDefined();
    return order;
  } finally {
    await db.end();
  }
}

const checkoutCopy = {
  pl: {
    title: "Testowy zakup coinów",
    description: "Płatności testowe używają testowych coinów. Nie pobieramy prawdziwych pieniędzy.",
    order: "Numer zamówienia",
    coins: "Coiny",
    price: "Kwota",
    status: "Status",
    pay: "Dokończ płatność testową",
    fail: "Odrzuć płatność testową",
    awaiting_payment: "Oczekuje na płatność",
    failed: "Nieudana",
  },
  en: {
    title: "Sandbox coin checkout",
    description: "Test payments use sandbox coins. No real money is charged.",
    order: "Order reference",
    coins: "Coins",
    price: "Amount",
    status: "Status",
    pay: "Complete test payment",
    fail: "Decline test payment",
    awaiting_payment: "Awaiting payment",
    failed: "Failed",
  },
};

async function assertCheckout(page, locale, state) {
  const copy = (key) => checkoutCopy[locale][key];
  await expect(page).toHaveTitle(`${copy('title')} · Oteryn`);
  await expect(page.locator('main h1')).toHaveText(copy('title'));
  await expect(page.locator('main dt')).toHaveText(['order', 'coins', 'price', 'status'].map(copy));
  await expect(page.locator('main dt').filter({ hasText: new RegExp(`^${copy('price')}$`, 'u') }).locator('+ dd'))
    .toHaveText(locale === 'pl' ? '10,00 PLN' : '10.00 PLN');
  await expect(page.locator('main dt').filter({ hasText: new RegExp(`^${copy('status')}$`, 'u') }).locator('+ dd'))
    .toHaveText(copy(state));
  await expect(page.locator('main > p').first()).toHaveText(copy('description'));
  await expect(page.locator(`main a[href="/${locale}/panel/payments/coin-checkout"]`))
    .toHaveText(locale === 'pl' ? 'Wróć do zamówień testowych' : 'Back to sandbox orders');
  if (state === 'awaiting_payment') {
    await expect(page.locator('main form').filter({ has: page.locator('input[name=action][value=pay]') }).getByRole('button'))
      .toHaveText(copy('pay'));
    await expect(page.locator('main form').filter({ has: page.locator('input[name=action][value=fail]') }).getByRole('button'))
      .toHaveText(copy('fail'));
  } else {
    await expect(page.locator('main form')).toHaveCount(0);
  }
}

async function assertAnonymousCheckoutRedirects(page, locale) {
  const target = sample(`${checkoutPrefix}{id}`, locale);
  const languagePath = `/language/${locale}`;
  await assertRouteResponse(await page.goto(languagePath), languagePath, { pathname: `/${locale}/` });
  expect((await page.goto(`/${locale}/login`)).status()).toBe(200);
  const csrf = await page.locator('main form input[name=_csrf]').first().inputValue();
  const options = { maxRedirects: 0, headers: { origin: new URL(page.url()).origin, 'accept-language': opposite(locale) } };
  for (const response of [
    await page.request.get(target, options),
    await page.request.post(target, { ...options, form: { _csrf: csrf, action: 'pay' } }),
  ]) {
    expect(response.status()).toBe(303);
    expect(response.headers().location).toBe(`/${locale}/login`);
  }
}

async function signInStaff(page, locale) {
  const account = await register(page, locale);
  await query(
    "INSERT INTO account_roles(account_id,role_id) SELECT a.id,r.id FROM accounts a CROSS JOIN roles r WHERE a.email=$1 AND r.key IN ('platform_admin', 'game_master_senior')",
    [account.email],
  );
  await login(page, locale, account);
  expect((await page.goto(`/${locale}/mfa`)).status()).toBe(200);
  await submit(page, 'main form[action$="/mfa/enroll"]', { password: account.password });
  const provisioning = await page.locator('main .op-prose').innerText();
  const totp = provisioning.startsWith('otpauth:')
    ? OTPAuth.URI.parse(provisioning)
    : new OTPAuth.TOTP({ secret: provisioning, algorithm: 'SHA1', digits: 6, period: 30 });
  account.totpSecret = totp.secret.base32;
  await submit(page, 'main form[action$="/mfa/confirm"]', { password: account.password, code: totp.generate() });
  // The confirmation replaces the document. Wait for the recovery-code view
  // before reading it, since a count on the old DOM can return zero.
  const recovery = page.locator('textarea[readonly]').first();
  await expect(recovery).toBeVisible();
  await loginWithRecoveryCode(page, locale, account, await recovery.inputValue());
  await expect(page).toHaveURL(new RegExp(`/${locale}/$`, 'u'));
  expect((await page.goto(`/admin?lang=${locale}`)).status()).toBe(200);
  return account;
}

test('panel detail forms return localized server validation', async ({ page, browser }, info) => {
  test.setTimeout(300_000);
  const locale = info.project.metadata.locale;
  const owner = await player(page, locale);
  const staff = await isolatedAdmin(browser, info);
  try {
    const [{ id: staffId }] = await query('SELECT id FROM accounts WHERE email=$1', [staff.account.email]);
    await test.step('catalog price staging and activation', async () => {
      const offer = `parity.${unique()}`;
      const current = importGameCatalog(staffId, offer, 21);
      const { accountId: importer } = await seedAccount(locale, 'platform_admin');
      const candidate = importGameCatalog(importer, offer, 41);
      const [previous] = await query('SELECT catalog_revision, activated_by, updated_at::text FROM store_active_catalog WHERE id=1');
      const request = catalogCommand(['activate', current], staffId);
      expect(catalogCommand(['approve', request], importer)).toBe(current);
      try {
        const staged = `/admin/store-catalog?lang=${locale}`;
        await assertRouteResponse(await staff.page.goto(staged), '/admin/store-catalog');
        const stageForm = staff.page.locator('main article').filter({ hasText: offer }).locator('form');
        await refusedForm(staff.page, locale, stageForm, { price: '0', reason: 'price_correction' }, 422);

        const activation = `/admin/store-activation?lang=${locale}`;
        await assertRouteResponse(await staff.page.goto(activation), '/admin/store-activation');
        const activationForm = staff.page.locator('main article').filter({ hasText: candidate }).locator('form');
        await refusedForm(staff.page, locale, activationForm, { revision: 'invalid-revision', reason: 'game_catalog_verified' }, 422);
        expect(await query('SELECT catalog_revision FROM store_active_catalog WHERE id=1')).toEqual([{ catalog_revision: current }]);
        expect(await query('SELECT 1 FROM store_price_proposals WHERE base_revision=$1 AND offer_key=$2', [current, offer])).toEqual([]);
      } finally {
        const restored = await query(`
          UPDATE store_active_catalog SET catalog_revision=$1, activated_by=$2, updated_at=$3
          WHERE id=1 AND catalog_revision=$4 RETURNING id
        `, [previous.catalog_revision, previous.activated_by, previous.updated_at, current]);
        expect(restored).toHaveLength(1);
      }
    });

    await test.step('payment review and reconciliation alias', async () => {
      const intent = uuid7();
      await query(`
        INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
        VALUES($1,$2,'test',$3,250,'PLN','succeeded')
      `, [intent, owner.id, `test-${intent}`]);
      for (const path of ['/admin/payment-review', '/admin/commerce/reconcile']) {
        await assertRouteResponse(await staff.page.goto(`${path}?lang=${locale}&id=${intent}`), path);
        await refusedForm(staff.page, locale, staff.page.locator('main form[method=post]'), {
          version: 'invalid-review-version', reason: 'evidence_reviewed',
        }, 422);
      }
      expect(await query('SELECT 1 FROM commerce_operations WHERE target_id=$1', [intent])).toEqual([]);
    });

    await test.step('owner sanction appeal', async () => {
      await assertRouteResponse(await staff.page.goto('/admin/moderation/enforcement/create'), '/admin/moderation/enforcement/create');
      const now = Math.floor(Date.now() / 1000);
      await action(staff.page, 'form:has(input[value=sanction])', {
        target: owner.id, category: 'restriction', status: 'active', public_reason: unique(),
        effective_at: String(now - 1), expires_at: String(now + 3600),
      });
      await expect(staff.page).toHaveURL(/enforcement\/[a-f0-9-]+$/u);
      const sanction = new URL(staff.page.url()).pathname.split('/').at(-1);
      const path = `/${locale}/support/appeals/${sanction}`;
      await assertRouteResponse(await page.goto(path), path);
      const form = page.locator('main form');
      const workflow = () => query(`
        SELECT status, message, outcome, version FROM support_appeal_workflows WHERE sanction_id=$1
      `, [sanction]);
      const before = await workflow();
      expect(before).toEqual([{ status: 'none', message: null, outcome: null, version: '1' }]);
      await refusedForm(page, locale, form, { message: '   ' }, 422);
      expect(await workflow()).toEqual(before);
    });
  } finally {
    await staff.context.close();
  }
});

const playerGroups = {
  account: ['account', 'password', 'support'],
  commerce: ['native-account', 'panel', 'shop', 'collection', 'collection-pvp', 'league', 'pass', 'puzzles'],
  community: ['atlas', 'bazaar', 'characters', 'deaths', 'events', 'guilds', 'houses', 'online', 'party', 'rankings', 'stats', 'worlds'],
  search: ['search', 'wiki'],
};
const playerRouteGroups = new Map(Object.entries(playerGroups).flatMap(([group, segments]) =>
  segments.map((segment) => [segment, group])));

function playerRouteGroup(route) {
  const [, segment] = route.replace(/^\/(?:pl|en)(?=\/|$)/u, '').split('/');
  return playerRouteGroups.get(segment) ?? 'general';
}

test('static shop renders the localized shared header and footer', async ({ page }) => {
  for (const locale of ['en', 'pl']) {
    const target = `/static/thais/shop-${locale}.html`;
    await assertRouteResponse(await page.goto(`${target}?lang=${locale}`), target);
    await assertShellCopy(page, locale, target, 'anonymous');
  }
});

const crawls = [
  { actor: 'anonymous' },
  ...[...Object.keys(playerGroups), 'general'].map((group) => ({ actor: 'player', group })),
  { actor: 'staff' },
];

test('Game catalogs use the requested language', async ({ page }, info) => {
  const locale = info.project.metadata.locale;
  await seededStaff(page, locale, 'game_master_senior');
  for (const [target, pl, en] of [
    ['/console/agents', 'Katalog agentów gry', 'Game agent catalog'],
    ['/console/analytics-catalog', 'Katalog analityki gry', 'Game analytics catalog'],
  ]) {
    await assertRouteResponse(await page.goto(`${target}?lang=${locale}`), target);
    await assertDocument(page, locale, target, 'staff');
    await expect(page.locator('main h1')).toHaveText(locale === 'pl' ? pl : en);
  }
});

test('Code redemption history uses the requested language', async ({ page }, info) => {
  const locale = info.project.metadata.locale;
  await login(page, locale, await seededAccount(locale));
  const target = `/${locale}/shop/history/redemptions`;
  await assertRouteResponse(await page.goto(target), target);
  await assertDocument(page, locale, target, 'player');
  await expect(page.locator('main h1')).toHaveText(locale === 'pl'
    ? 'Historia realizacji kodów' : 'Code redemption history');
  await expect(page.locator('main')).toContainText(locale === 'pl'
    ? 'Brak zrealizowanych kodów.' : 'No code redemptions.');
});

test('owner journal links show localized unavailable projections', async ({ page }, info) => {
  const locale = info.project.metadata.locale;
  const account = await register(page, locale);
  await login(page, locale, account);
  const name = `Parity ${uuid7()}`;
  const { character_id: character, world_id: world } = await publishOwnership(account.email, name);
  const index = `/${locale}/account/journal/items`;
  await ensureFreshOwnership();
  await assertRouteResponse(await page.goto(index), index);
  await expect(page.locator('main').getByRole('heading', { name, exact: true })).toBeVisible();
  await assertDocument(page, locale, index, 'player');

  const destinations = [
    `/${locale}/panel/items/${world}/${character}`,
    `/${locale}/panel/history/${world}/bank`,
    `/${locale}/panel/history/${world}/market/${character}`,
    `/${locale}/panel/history/${world}/trades/${character}`,
  ];
  const links = [];
  for (const path of destinations) {
    const link = page.locator(`main a[href="${path}"]`);
    await expect(link).toBeVisible();
    links.push(await link.getAttribute('href'));
  }
  for (const path of links) {
    await ensureFreshOwnership();
    await assertRouteResponse(await page.goto(path), path, { status: 503, pathname: path });
    await assertDocument(page, locale, path, 'player');
  }
});

for (const { actor, group } of crawls) {
  const scope = group ? `${actor} ${group}` : actor;
  test(`${scope} HTML pages use the requested language`, async ({ page, browser, context }, info) => {
    test.setTimeout(600_000);
    const locale = info.project.metadata.locale;
    const source = `2001:db8:${randomBytes(2).toString('hex')}:${randomBytes(2).toString('hex')}::1`;
    await context.setExtraHTTPHeaders({ 'x-forwarded-for': source });
    const ownedCharacterName = `Parity ${uuid7()}`;
    const staffAccount = actor === 'staff' ? await signInStaff(page, locale) : undefined;
    let checkout;
    let playerAccount;
    if (actor === 'player') {
      const account = await register(page, locale);
      playerAccount = account;
      await login(page, locale, account);
      if (group === 'commerce') {
        const order = await seedCheckout(page, account.email);
        checkout = checkoutPrefix + order.id;
      }
      if (group === 'account') await publishOwnership(account.email, ownedCharacterName);
    }
    if (actor === 'anonymous') {
      await seedPasswordRange('signup');
      await assertAnonymousCheckoutRedirects(page, locale);
    }
    const origin = new URL(`/${locale}/`, portalOrigin);
    const languagePath = `/language/${locale}`;
    await assertRouteResponse(await page.goto(languagePath), languagePath, { pathname: origin.pathname });
    const targets = new Map(checkout ? [[checkout, 200]] : []);
    const knownRoutes = destinations(actor, locale);
    for (const [route, status] of knownRoutes) {
      if (!group || playerRouteGroup(route) === group) targets.set(route, status);
    }
    const probed = [];
    const documents = new Set();
    const checked = new Set();
    const uncovered = new Set();
    const missingProfiles = [missingProfile, `/${locale}${missingProfile}`];
    const missingProfilesChecked = [];
    const publicProfile = `/${locale}/characters/${encodeURIComponent(ownedCharacterName)}`;
    let ownedProfileChecked = false;
    for (const [target, status] of targets) {
      if (target === languagePath) continue;
      await test.step(target, async () => {
        const url = new URL(target, origin);
        expect(url.origin, `${target}: crawl origin`).toBe(origin.origin);
        // These screens expose a locale query parameter. Other routes use
        // the language cookie or Accept-Language and can reject extra queries.
        if (localeQueryRoute.test(url.pathname)) {
          url.searchParams.set('lang', locale);
        }
        await waitForWikiBudget(target, 2);
        if (url.pathname.endsWith('/verify-email')) {
          await expect.poll(async () => {
            const [budget] = await query(
              "SELECT COALESCE(max(count),0) AS used FROM web_rate_limits WHERE limiter_name='identity-verification-source' AND window_start=date_trunc('minute',clock_timestamp())",
            );
            return Number(budget.used);
          }, {timeout: 65_000, intervals: [1000]}).toBeLessThanOrEqual(7);
        }
        const accountOverview = group === 'account' && url.pathname === '/account';
        if (url.pathname === `/${locale}/characters/missing-e2e`) {
          await ensureFreshOwnership();
          await publishPublicProfileWatermark();
        }
        if (group === 'commerce' && url.pathname === `/${locale}/collection/${missingSampleId}`) {
          const [{ id }] = await query('SELECT id FROM accounts WHERE email=$1', [playerAccount.email]);
          await publishFixturePortfolio(id);
        }
        if (url.pathname === `/${locale}/stats/characters/${missingSampleId}/experience` && status === 503) {
          await waitForColdPublicProfiles();
        }
        const missingOwnedProfile = actor === 'player' && missingProfiles.includes(url.pathname);
        if (accountOverview || missingOwnedProfile) {
          if (!ownedProfileChecked) {
            const ownedProfile = `/${locale}/account/characters/${encodeURIComponent(ownedCharacterName)}/profile`;
            await ensureFreshOwnership();
            await assertRouteResponse(await page.goto(ownedProfile), ownedProfile);
            await expect(page.locator('main')).toContainText(ownedCharacterName);
            await expect(page.locator('main textarea[name=comment]')).toBeVisible();
            await assertDocument(page, locale, ownedProfile, actor);
            await assertProfileControls(page, locale);
            await ensureFreshOwnership();
            const save = posted(page, ownedProfile);
            await submit(page, 'main form[method=post]', { hidden: false, hide_all_characters: false, comment: 'Parity fixture' });
            expect((await save).status()).toBe(303);
            documents.add(ownedProfile);
            ownedProfileChecked = true;
          }
          if (missingOwnedProfile) await ensureFreshOwnership();
        }
        if (accountOverview || (group === 'account' && url.pathname === publicProfile)) {
          await ensureFreshOwnership();
          await publishPublicProfileWatermark();
        }
        if (group === 'account' && url.pathname === `/${locale}/account/bazaar/${missingSampleId}/report`) {
          expect((await page.request.get(url.href)).status()).toBe(404);
          const seller = await bazaarActor(browser, info, { mfa: true });
          try {
            // The crawl player already has a portfolio from the direct projection fixture.
            const buyer = await seededAccount(locale);
            const active = await listing(seller, buyer, locale);
            url.pathname = `/${locale}/account/bazaar/${active.id}/report`;
          } finally {
            await seller.context.close();
          }
        }
        const [, ticket, attachment] = screenshotPath.exec(url.pathname.replace(/^\/(?:en|pl)(?=\/)/u, '')) ?? [];
        // The inventory samples a missing screenshot. Links found on an
        // authenticated ticket page refer to actual inline images.
        const linkedScreenshot = attachment && !knownRoutes.has(target);
        if (linkedScreenshot) {
          const screenshots = await query(
            'SELECT mime_type, content FROM ticket_screenshots WHERE ticket_id=$1 AND id=$2', [ticket, attachment],
          );
          expect(screenshots).toHaveLength(1);
          const imageContract = { status: 200, pathname: url.pathname, document: false, mediaType: screenshots[0].mime_type };
          const image = await page.request.get(url.href);
          await assertRouteResponse(image, url.pathname, imageContract);
          expect(image.headers()).toMatchObject({
            'cache-control': 'no-store', 'content-disposition': 'inline', 'x-content-type-options': 'nosniff',
          });
          expect(await image.body()).toEqual(screenshots[0].content);
          probed.push(url.pathname);
          return;
        }
        const contract = routeContract(url.pathname, status, actor, locale);
        const headers = {
          accept: url.pathname === '/oauth/authorize' ? 'text/html' : contract.mediaType ?? 'text/html',
          'accept-language': locale,
          'x-forwarded-for': source,
        };
        if (url.pathname === `/${locale}/league`) {
          await expect.poll(async () => (await page.request.get(url.href, { headers })).status()).toBe(200);
        }
        if (['/admin/control/step-up', '/console/commands/step-up'].includes(url.pathname)) {
          const missing = await page.request.get(url.href, { headers });
          expect(missing.status()).toBe(422);
          url.searchParams.set('request_id', uuid7());
        }
        const probe = await page.request.get(url.href, {
          headers, ...(contract.packageLocation && { maxRedirects: 0 }),
        });
        if (missingOwnedProfile) {
          expect(probe.status(), target).toBe(404);
          expect(new URL(probe.url()).pathname, target).toBe(url.pathname);
          missingProfilesChecked.push(url.pathname);
        }
        const announcements = actor === 'staff' && [announcementsPath, announcementEditor].includes(target);
        const required = target === checkout || announcements;
        await assertRouteResponse(probe, url.pathname, contract);
        probed.push(url.pathname);
        if (!contract.document) {
          if (contract.packageLocation) {
            expect(probe.headers().location).toMatch(contract.packageLocation);
            expect(probe.headers()['cache-control']).toBe('no-store');
          }
          if (url.pathname === '/oauth/authorize') {
            expect(probe.headers()['cache-control']).toBe('no-store');
            expect(await probe.json()).toEqual({
              error: 'invalid_request',
              error_description: 'The request is missing a required parameter or is malformed.',
            });
          }
          return;
        }
        if (target === checkout) {
          expect(probe.headers()['referrer-policy']).toBe('same-origin');
          await assertRouteResponse(await page.goto(url.href), url.pathname);
          await assertDocument(page, locale, target, actor);
          await assertCheckout(page, locale, 'awaiting_payment');
          documents.add(url.pathname);
          await nativeValidation(page, locale, checked, uncovered);
          for (const action of ['pay', 'fail']) {
            await refusedForm(page, locale, page.locator(`main form:has(input[name=action][value=${action}])`),
              { action: 'unsupported-payment-action' }, 400);
          }
          await test.step('failed native sandbox payment shows its final state without browser actions', async () => {
            const [response, navigation] = await Promise.all([
              posted(page, url.pathname),
              page.waitForNavigation(),
              submit(page, 'main form:has(input[name=action][value=fail])'),
            ]);
            expect(response.status()).toBe(303);
            await assertRouteResponse(navigation, url.pathname);
            await assertDocument(page, locale, target, actor);
            await assertCheckout(page, locale, 'failed');
          });
          return;
        }
        const final = new URL(probe.url());
        if (!required && documents.has(final.pathname + final.search)) return;
        documents.add(final.pathname + final.search);
        const navigation = await page.goto(url.href);
        expect.soft(navigation.status(), target).toBe(probe.status());
        await assertRouteResponse(navigation, url.pathname, contract);
        const localizedPath = /^\/(pl|en)(?:\/|$)/u.exec(contract.pathname)?.[1];
        const editor = pageEditorPath.exec(contract.pathname);
        const editorialLocale = editor && legalPageSlugs.has(editor[1]) ? editor[2]
          : /^\/admin\/wiki\/articles\/[^/]+\/preview\/(pl|en)$/u.exec(contract.pathname)?.[1];
        const documentLocale = localizedPath ?? editorialLocale ?? locale;
        await assertDocument(page, documentLocale, target, actor);
        if (navigation.ok() && /^\/(?:(?:pl|en)\/)?(?:mfa\/)?login$/u.test(contract.pathname)) {
          await assertSignInControls(page, documentLocale);
        }
        if (navigation.ok() && searchRoute.test(contract.pathname)) {
          const search = page.locator('main form[action$="/search"] button[type=submit]');
          await expect(search).toHaveText(searchCopy[documentLocale]);
        }
        if (announcements) await assertAnnouncements(page, locale, target);
        if (accountOverview) {
          await expect(page.locator('main').getByRole('link', { name: ownedCharacterName, exact: true }))
            .toHaveAttribute('href', publicProfile);
          // Ownership and the public profile have separate Game projections.
          targets.set(publicProfile, 200);
        }
        if (url.pathname === publicProfile) {
          await expect(page.locator('main')).toContainText('Parity fixture');
          await expect(page.locator('main')).toContainText('412');
        }
        if (navigation.ok()) {
          await addLinkedPages(page, targets, knownRoutes, locale, actor);
          await nativeValidation(page, documentLocale, checked, uncovered);
          await serverValidation(page, locale, actor, target, targets, staffAccount);
        }
      });
    }
    if (group === 'account') {
      expect(ownedProfileChecked, 'owned profile checked before missing profiles').toBe(true);
      expect(missingProfilesChecked.sort(), 'both missing profiles checked').toEqual(missingProfiles.sort());
    }
    expect(documents.size, `${scope}: HTML documents visited`).toBeGreaterThan(0);
    await info.attach('i18n-coverage', {
      body: JSON.stringify({ routes: probed, documents: [...documents].map((url) => new URL(url, origin).pathname),
        nativeValidation: [...checked], formsWithoutNativeValidation: [...uncovered] }),
      contentType: 'application/json',
    });
  });
}

test('invalid sign-in submits a localized server error', { tag: '@i18n' }, async ({ page }, info) => {
  const locale = info.project.metadata.locale;
  await login(page, locale, { email: 'i18n-missing@example.invalid', password: 'Invalid local input!' });
  await expect(page).toHaveURL(new RegExp(`/${locale}/login$`, 'u'));
  await expect(page.locator('main [role=alert]')).toHaveText(signInCopy[locale].error);
  await assertDocument(page, locale, 'sign-in refusal');
  await assertSignInControls(page, locale);
});


test('raw Fluent tokens distinguish leaks from approved prose', () => {
  const passkeys = '/en/account/passkeys';
  const revoke = catalogText('templates/account/passkeys/en.ftl', 'passkeys-revoke');
  expect(rawKeysIn(catalogText('templates/admin/charts/en.ftl', 'web-sessions-note'), '/admin/charts')).toEqual([]);
  expect(rawKeysIn('Help: passkeys-help', passkeys)).toEqual(['passkeys-help']);
  expect(rawKeysIn(revoke, passkeys)).toEqual([]);
  expect(rawKeysIn(revoke + ' sign-in', passkeys)).toEqual(['sign-in', 'sign-in']);
  expect(rawKeysIn('Help: sign-in', '/en/atlas')).toEqual(['sign-in']);
  expect(rawKeysIn('terms-of-service / pl', '/admin/pages/terms-of-service/pl')).toEqual([]);
  expect(rawKeysIn('terms-of-service', '/admin/pages/terms-of-service/pl')).toEqual(['terms-of-service']);
  expect(rawKeysIn('admin: players.account.edit.display-name', '/admin/console/access')).toEqual(['display-name']);
  expect(rawKeysIn(nativeSignInHelp, '/en/account/profile')).toEqual([]);
  expect(rawKeysIn(nativeSignInHelp, '/en/atlas')).toEqual(['sign-in']);
  for (const path of ['/en/legal/cookies', '/en/legal/terms']) {
    expect(rawKeysIn(signInProse.get(path), path)).toEqual([]);
    expect(rawKeysIn(signInProse.get(path), '/en/atlas')).toEqual(['sign-in']);
    expect(rawKeysIn('sign-in', path)).toEqual(['sign-in']);
  }
  expect(rawKeysIn('passkeys-help', '/pl/login')).toEqual(['passkeys-help']);
  expect(rawKeysIn('search', '/pl/search')).toEqual(['search']);
  expect(rawKeysIn('search', '/en/search')).toEqual(['search']);
  expect(rawKeysIn('search', '/en/atlas')).toEqual([]);
  expect(rawKeysIn('Use search', '/en/search')).toEqual([]);
  for (const prefix of ['', '/pl', '/en']) {
    expect(rawKeysIn('Fields: register-email, mfa-password', prefix + '/login')).toEqual(['register-email', 'mfa-password']);
    const profile = prefix + '/account/characters/Parity%20Fixture/profile';
    expect(rawKeysIn('Settings: hide-all and online-time', profile)).toEqual(['hide-all', 'online-time']);
  }
});
