// The shared guard returns a read to any safe staff destination. Unsafe methods
// return through the staff landing page.
const staffPath = /^(?:\/(?:en|pl))?\/(?:admin|console)(?:\/|$)/;

export function staffLogin(method, target) {
  const read = method === 'GET' || method === 'HEAD';
  const next = read && staffPath.test(target.split('?', 1)[0]) ? target : '/admin';
  return '/login?' + new URLSearchParams({ next });
}
