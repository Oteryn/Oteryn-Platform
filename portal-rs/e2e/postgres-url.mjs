// The harness replaces the database path after CREATE DATABASE. Keep the URL
// unambiguous for both node-postgres and SQLx, which interpret query options
// differently and can let them take precedence over the URL authority/path.
export function localPostgresUrl(raw) {
  try {
    const url = new URL(raw);
    if (!['postgres:', 'postgresql:'].includes(url.protocol) ||
        !['localhost', '127.0.0.1', '[::1]'].includes(url.hostname) ||
        url.search || url.hash || !/^\/[^/\0]+$/.test(decodeURIComponent(url.pathname))) {
      throw new Error();
    }
    pinLoopback(url);
    url.port ||= '5432';
    url.search = '';
    url.hash = '';
    return url;
  } catch {
    throw new Error('Expected a local PostgreSQL URL with an explicit database path and no query parameters or fragment');
  }
}

export function pinLoopback(url) {
  // Use the same endpoint in Node and SQLx on dual-stack hosts.
  if (url.hostname === 'localhost') url.hostname = '127.0.0.1';
}

export function withoutPostgresDefaults(env) {
  const clean = { ...env };
  // SQLx loads these defaults before parsing the URL. In particular,
  // PGHOSTADDR takes precedence over the URL's hostname when connecting.
  for (const key of ['PGHOST', 'PGHOSTADDR', 'PGPORT', 'PGDATABASE', 'PGOPTIONS', 'PGSERVICE', 'PGSERVICEFILE']) {
    delete clean[key];
  }
  return clean;
}
