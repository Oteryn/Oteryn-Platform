// The shared guard preserves safe staff read destinations. Unsafe methods
// and other paths return through the staff landing page.
export function staffLogin(method, target) {
  const read = method === 'GET' || method === 'HEAD';
  const path = target.split('?', 1)[0];
  const staffPath = path === '/admin' || path.startsWith('/admin/')
    || /^\/(en|pl)\/admin\/roles\/confirm$/.test(path);
  const next = read && staffPath ? target : '/admin';
  return '/login?' + new URLSearchParams({ next });
}
