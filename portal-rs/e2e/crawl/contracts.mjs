const unavailable = ['Usługa chwilowo niedostępna', 'Temporarily unavailable'];
const coldCatalogue = ['Dane świata są obecnie niedostępne.', 'World data is currently unavailable.'];
const coldStats = ['Statystyki są niedostępne. Spróbuj ponownie później.', 'Statistics are unavailable. Please try again later.'];
const unsupportedStats = ['Skonfigurowane źródła nie obsługują tego rankingu.', 'This ranking is unsupported by the configured sources.'];
const bazaar = [
  'Brak zatwierdzonego źródła uprawnień do depozytu i podpisu postaci. Wystawienie, licytacja i przeniesienie są niedostępne.',
  'Accepted character custody and signing authority are unavailable. No listing, bid or transfer can be accepted.',
];
const status = '[role="status"]';
const heading = ['h1'];
const notice = ['h1', 'p'];
const statusNotice = ['h1', `p${status}`];
const filteredStatus = ['h1', 'form[method="get"]', `p${status}`];
const shellRefusal = ['section.op-shell__hero:has(> p.op-eyebrow + h1 + p + div > a)'];

const publicViews = new Map([
  ['atlas', ['p', coldCatalogue, 'No accepted Game atlas export', notice]],
  ['atlas/delivery', ['p', ['Niedostępne', 'Unavailable'], 'No published delivery capabilities', notice]],
  ...['wiki', ...['search', 'items', 'creatures', 'npcs', 'spells', 'quests',
    'achievements', 'loot', 'areas'].map(kind => `wiki/${kind}`)]
    .map(route => [route, ['h1', coldCatalogue, 'No active Game catalogue', heading]]),
  ['wiki/places', [status, ['Brak zatwierdzonych danych.', 'No qualified data available.'], 'No approved places data', [...filteredStatus, 'p'], true]],
  ['houses', [status, ['Informacje o domach są niedostępne. Spróbuj ponownie później.', 'House information is unavailable. Please try again later.'], 'No house projection', filteredStatus, true]],
  ['guilds', [status, ['Informacje o gildiach są niedostępne.', 'Guild information is unavailable.'], 'No guild projection', filteredStatus, true]],
  ['online', [status, ['Tymczasowo niedostępne.', 'Temporarily unavailable.'], 'No online projection', statusNotice]],
  ['deaths', [status, ['Dane o zgonach są obecnie niedostępne.', 'Death records are currently unavailable.'], 'No death projection', ['h1', 'a', 'p', 'form[method="get"]', `p${status}`], true]],
  ['rankings/experience', [status, ['Tymczasowo niedostępne. Spróbuj ponownie później.', 'Temporarily unavailable. Please try again later.'], 'No ranking projection', filteredStatus, true]],
  ['stats/guilds', [status, ['Niedostępne', 'Unavailable'], 'No guild statistics projection', ['h1', 'p', 'form[method="get"]', `p${status}`, 'p'], true]],
  ...['yesterday', 'week', 'month', 'record', 'name-changes', 'transfers']
    .map(kind => [`stats/rankings/${kind}`, [status, coldStats, 'No growth ranking projection', [...statusNotice, 'nav']]]),
  ...['oldest', 'anniversaries', 'sold']
    .map(kind => [`stats/rankings/${kind}`, [status, unsupportedStats, 'No source for this ranking', [...statusNotice, 'nav']]]),
  ['league', [status, ['Autorytatywne wyniki są obecnie niedostępne.', 'Authoritative results are currently unavailable.'], 'No League results publisher', statusNotice]],
  ['bazaar', ['p', bazaar, 'No accepted character custody/signing authority', [...notice, 'nav', 'p']]],
  ...['bazaar/items', 'bazaar/items/new'].map(route => [route, [status, [
    'Handel przedmiotami jest tymczasowo niedostępny. Depozyty i zarezerwowane środki pozostają zabezpieczone.',
    'Item trading is temporarily unavailable. Deposits and reserved funds remain protected.',
  ], 'No accepted item custody and receipt authority', [...statusNotice, 'p']]]),
]);

const accountViews = new Map([
  ...['account/bazaar', 'account/bazaar/sell']
    .map(route => [route, ['p', bazaar, 'No accepted character custody/signing authority', [...notice, 'nav', 'p']]]),
  ['account/game-logins', ['h1', unavailable, 'No accepted Game login ownership and baseline authority', shellRefusal]],
  ['account/dashboard', [status, ['Dane dziennika są niedostępne.', 'Journal data is unavailable.'], 'No closed-session and timer producers', [`section.op-card:has(> h1 + p${status}:last-child)`]]],
  ['account/journal/reports', [status, ['Tygodniowe dane z gry są niedostępne.', 'Weekly gameplay data is unavailable.'], 'No accepted private Journal source', [...statusNotice, 'p', 'p', 'a']]],
  ['pass', [status, [
    'Przepustka sezonowa jest obecnie niedostępna.',
    'The season pass is currently unavailable.',
  ], 'No accepted season source or cosmetic authority', statusNotice]],
]);

export function localeOf(url, fallback) {
  return url.pathname.match(/^\/(pl|en)(?:\/|$)/)?.[1] ?? fallback;
}

// Staff pages use the browser language, except a preview of one edition, a legal page editor and a world status page.
const editionPages = [
  /^\/admin\/(pl|en)(?:\/|$)/,
  /^\/admin\/(?:pages|news|announcements)\/[^/]+\/preview\/(pl|en)\//,
  /^\/admin\/pages\/(?:terms-of-service|privacy-policy|cookie-policy)\/(pl|en)$/,
  /^\/admin\/world-status\/(pl|en)\//,
];

export function documentLocale(url, browserLocale) {
  const edition = editionPages.map(pattern => url.pathname.match(pattern)?.[1]).find(Boolean);
  return edition ?? localeOf(url, url.searchParams.get('lang') ?? (url.pathname === '/' ? 'pl' : browserLocale));
}

export function routeOf(url) {
  return url.pathname.replace(/^\/(?:pl|en)(?=\/|$)/, '').replace(/^\//, '');
}

export const staffRoute = route => /^(?:admin|console)(?:\/|$)/.test(route);
const staffAnalytics = route => /^admin\/analytics(?:\/|$)/.test(route);

export function staffDenied(route, actor) {
  return staffRoute(route) && (actor === 'player' || (actor === 'anonymous' && staffAnalytics(route)));
}

// These routes refuse an actor in place, outside the staff prefixes and without a sign-in redirect.
export function refusedInPlace(route, actor) {
  return (actor === 'anonymous' && route === 'support/appeals')
    || (actor === 'player' && route === 'account/journal/status');
}

// Without a Game these pages do not exist: character creation needs a private command exchange, approvals
// need an enrolled control agent and account closure needs an accepted closure authority.
export function mountedByGame(route, actor) {
  return ['account/characters/new', 'admin/console/approvals'].includes(route)
    || (actor !== 'anonymous' && route === 'account/privacy/delete');
}

// Links to documents that are not browser pages.
const documents = [
  [/^news\/rss\.xml$/, 'application/rss+xml'],
  [/^status\/incidents\.atom$/, 'application/atom+xml'],
  [/^events\/upcoming\.ics$/, 'text/calendar'],
  [/^account\/journal\/reports\/weekly-note\/export$/, 'application/json'],
  [/^admin\/(?:charts\/[a-z-]+|operations\/rate-limits)\.csv$/, 'text/csv'],
  [/^admin\/charts\/charts\.css$/, 'text/css'],
  [/^admin\/system\/data$/, 'application/json'],
];
export const documentType = route => documents.find(([pattern]) => pattern.test(route))?.[1];

// These pages link to the previous period without an end. The nearest periods cover both links.
export function distantPeriod(url, now = new Date()) {
  const route = routeOf(url);
  if (route === 'events/calendar/month') {
    const [year, month] = (url.searchParams.get('month') ?? '').split('-').map(Number);
    return Boolean(month) && Math.abs((year - now.getUTCFullYear()) * 12 + month - 1 - now.getUTCMonth()) > 1;
  }
  // The default report is for the last complete week, which began 7 to 14 days ago.
  return /^account\/journal\/reports(?:\/weekly-note)?$/.test(route) && url.searchParams.has('week')
    && now.getTime() - Number(url.searchParams.get('week')) * 1000 > 21 * 86_400_000;
}

function isPrivate(route) {
  return /^(?:account(?:\/|$)|panel\/|support\/(?:tickets|reports)(?:\/|$)|atlas\/places$|pass$)/.test(route)
    && route !== 'account/passkeys';
}

export function redirectDestination(url, actor, locale) {
  const route = routeOf(url);
  const lang = localeOf(url, locale);
  const selectedLocale = route.match(/^language\/(pl|en)$/)?.[1];
  if (url.pathname === '/') return `/${locale}/`;
  if (selectedLocale) return `/${selectedLocale}/`;
  if (mountedByGame(route, actor)) return;
  if (actor === 'anonymous') {
    if (staffRoute(route) && !staffAnalytics(route)) {
      return `/login?${new URLSearchParams({ next: url.pathname + url.search })}`;
    }
    if (route === 'password/change') return '/login';
    if (route === 'mfa') return `/${lang}/login`;
    // Report links survive sign-in.
    if (/^account\/journal\/reports(?:\/|$)/.test(route)) {
      return `/${lang}/login?report=${encodeURIComponent(url.pathname + url.search).replaceAll('-', '%2D')}`;
    }
    if (isPrivate(route) || /^(?:shop|puzzles|collection|collection-pvp)(?:\/|$)/.test(route)) return `/${lang}/login`;
  } else {
    if (route === 'account/security') return `/${lang}/password/change`;
    if (route === 'account/privacy/export') return `/${lang}/account/sudo?return_to=export`;
    if (route === 'register') return '/account';
    if (route === 'login') return `/${lang}/`;
  }
}

export function projectionPaths(actor) {
  return [...publicViews.keys(), ...(actor === 'anonymous' ? [] : accountViews.keys())];
}

// Filter and paging links that keep the unavailable view.
const filterQueries = { 'account/journal/reports': 'week', online: 'world', guilds: 'page,q' };

export function unavailableView(url, actor, locale) {
  const route = routeOf(url);
  if (url.search && filterQueries[route] !== [...url.searchParams.keys()].sort().join()) return;
  const entry = publicViews.get(route) ?? (actor !== 'anonymous' && accountViews.get(route));
  if (!entry) return;
  const [selector, messages, reason, layout, filters = false] = entry;
  return { selector, text: messages[localeOf(url, locale) === 'en' ? 1 : 0], reason, layout, filters };
}
