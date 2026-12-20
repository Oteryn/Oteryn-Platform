# Public staging admin simulation

Run from `portal-rs/e2e` after `npm ci` and `npx playwright install chromium`.
Set `OTERYN_STAGING_URL` to the HTTPS origin of the deployed public staging
portal. This suite expects the staff host to be separate and the public party
board to be disabled. When registration is open, it submits an unverified
synthetic account per browser project.

For a deployment protected by Cloudflare Access, supply
`STAGING_CF_ACCESS_CLIENT_ID` and `STAGING_CF_ACCESS_CLIENT_SECRET` through
the environment. `CHROMIUM_PATH` can select an installed Chromium binary.

```sh
npx playwright test --config staging/sim/m-admin/playwright.config.mjs
```

Append `--list` to check discovery without a staging origin or browser.
