// The shared guard preserves safe staff read destinations. Unsafe methods
// and localized paths return through the staff landing page.
export function staffLogin(method, target) {
  const read = method === 'GET' || method === 'HEAD';
  const path = target.split('?', 1)[0];
  const next = read && (path === '/admin' || path.startsWith('/admin/')) ? target : '/admin';
  return '/login?' + new URLSearchParams({ next });
}
