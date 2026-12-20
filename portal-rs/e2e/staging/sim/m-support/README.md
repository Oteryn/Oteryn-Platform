# Staging support simulation

Run from `portal-rs/e2e` after installing the locked npm dependencies and Playwright Chromium.
Set `STAGING_BASE_URL` to the deployed public staging HTTPS origin. Staging needs player registration,
the player ticket and report routes, and Mailpit at `/__mailpit`. If the staging gateway requires
Cloudflare Access, provide `STAGING_CF_ACCESS_CLIENT_ID` and `STAGING_CF_ACCESS_CLIENT_SECRET`
through the environment.

```sh
npx playwright test --config staging/sim/m-support/playwright.config.mjs --list
npx playwright test --config staging/sim/m-support/playwright.config.mjs
```

Listing only discovers tests. Running creates synthetic accounts, tickets and reports on staging.
