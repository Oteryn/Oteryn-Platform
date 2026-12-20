import fs from 'node:fs';

const inventory = JSON.parse(fs.readFileSync(
  new URL('../inventory.json', import.meta.url),
));
const expectations = JSON.parse(fs.readFileSync(new URL('../route-expectations.json', import.meta.url)));
const missingId = '019a541b-a000-7000-8000-000000000001';

export const maxSamples = 3;
const kinds = {
  wiki: ['items', 'creatures', 'spells'],
  community: ['experience', 'magic', 'distance'],
  stats: ['yesterday', 'week', 'month'],
};
const alternateLanguageRoutes = new Set(['/today', '/console/dashboard', '/admin/console/players',
  '/admin/commerce', '/admin/news']);

function candidates(pattern, locale, world) {
  const replacements = {
    lang: [locale], world: world ? [world] : [],
    kind: pattern.includes('/wiki/') ? kinds.wiki :
      pattern.includes('/stats/') ? kinds.stats : kinds.community,
    tab: ['experience', 'history', 'deaths'],
    slug: pattern.includes('/pages/') ? ['rules', 'help', 'support'] : ['missing-quality'],
    name: ['MissingQuality'], character: ['MissingQuality'], family: ['missing-quality'],
    key: ['missing-quality'], channel: ['stable'], filename: ['timestamp.json'],
    floor: ['0'], zoom: ['0'], x: ['0'], y: ['0'],
  };
  let paths = [pattern];
  for (const [token, key] of pattern.matchAll(/\{([^}]+)\}/g)) {
    paths = paths.flatMap(value =>
      (replacements[key] ?? [missingId]).map(replacement => value.replace(token, encodeURIComponent(replacement))),
    ).slice(0, maxSamples);
  }
  if (alternateLanguageRoutes.has(pattern)) {
    paths.push(pattern + (locale === 'en' ? '?lang=pl' : '?lang=en'));
  }
  return paths;
}

// The shared scanner leaves Rust's positional formatter intact. Read the
// registered family list and its literal segments from the owning router.
function routePatterns(pattern) {
  if (!pattern.endsWith('/account/characters/{name}/{}')) return [pattern];
  const source = fs.readFileSync(new URL('../../crates/community/src/families/web.rs', import.meta.url), 'utf8');
  const families = source.match(/for family in \[([^\]]+)\]/)?.[1];
  if (!families) throw new Error('Could not read the owned character route families');
  const segments = new Map([...source.matchAll(/Family::(\w+) => "([a-z-]+)",/g)]
    .map(([, family, segment]) => [family, segment]));
  return [...families.matchAll(/Family::(\w+)/g)].map(([, family]) => {
    const segment = segments.get(family);
    if (!segment) throw new Error(`Missing route segment for character family ${family}`);
    return pattern.replace('{}', segment);
  });
}

export function browserPath(pathname) {
  return !/^\/(?:pl\/|en\/)?(?:api|internal|metrics|static|assets|language)(?:\/|$)/.test(pathname)
    && !/(?:^|\/)(?:logout|sign-out)(?:\/|$)/.test(pathname);
}

export function routes(locale, world) {
  const getRoutes = [...inventory.routes.filter(route => route.methods.includes('GET')),
    ...expectations.filter(route => route.method === 'GET')];
  const patterns = new Set(getRoutes.flatMap(({ route }) => routePatterns(route)));
  for (const { path } of inventory.sections) {
    patterns.add(path.startsWith('/') ? path : '/{lang}/' + path);
  }
  const landing = ['/{lang}/', '/{lang}/login', '/{lang}/register', '/account', '/admin'];
  return [...new Set([...landing, ...patterns])].filter(browserPath).map(pattern => ({
    pattern, paths: candidates(pattern, locale, world),
    documentedStatuses: expectations.filter(row => row.route === pattern && row.method === 'GET').map(row => row.status),
  }));
}

export function matches(pattern, pathname) {
  const regex = pattern.split(/(\{[^}]+\})/).map(part => {
    if (part.startsWith('{*')) return '.+';
    if (part.startsWith('{')) return '[^/]+';
    return part.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  }).join('');
  return new RegExp(`^${regex}$`).test(pathname);
}

function routePrecedence(pattern) {
  return pattern.split('/').map(segment =>
    segment.startsWith('{*') ? '0' : segment.startsWith('{') ? '1' : '2',
  ).join('');
}

export function matchingRoute(inventory, pathname) {
  let result;
  let precedence = '';
  for (const entry of inventory) {
    if (!matches(entry.pattern, pathname)) continue;
    const rank = routePrecedence(entry.pattern);
    if (rank <= precedence) continue;
    result = entry;
    precedence = rank;
  }
  return result;
}

export function languageFilter(url, status) {
  if (status >= 400) return;
  const { pathname, searchParams } = url;
  const news = /^\/(?:news(?:\/[^/]+)?|admin\/news(?:\/create|\/[^/]+\/edit)?)$/;
  const console = /^\/(?:console\/(?:dashboard|worlds|nodes|database)|admin\/console\/(?:players|audit|access|approvals))$/;
  if (!alternateLanguageRoutes.has(pathname) && !news.test(pathname) && !console.test(pathname) &&
      pathname !== '/admin/media') return;
  const filter = searchParams.get('lang');
  if (filter === 'pl' || filter === 'en') return filter;
}

export function documentLanguage(url, pattern, locale, status) {
  const { pathname } = url;
  const prefix = pathname.match(/^\/(pl|en)(?:\/|$)/)?.[1];
  if (prefix) return prefix;
  const segment = pattern.split('/').indexOf('{lang}');
  const explicit = pathname.split('/')[segment];
  if ((explicit === 'pl' || explicit === 'en') && matches(pattern, pathname)) return explicit;
  return languageFilter(url, status) ?? locale;
}
