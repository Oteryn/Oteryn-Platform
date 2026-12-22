import { run } from './harness.mjs';

await run({
  config: 'api/playwright.config.mjs',
  args: process.argv.slice(2),
  // The admin-control routes are mounted only with the staff panel, which needs its own host.
  portalOptions: { OTERYN_ADMIN_PANEL: 'true', OTERYN_ADMIN_HOST: '127.0.0.1:18544' },
});
