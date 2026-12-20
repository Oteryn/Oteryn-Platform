# Staging account recovery browser tests

Run from `portal-rs/e2e` after installing its npm dependencies and Playwright Chromium. Set `STAGING_BASE_URL` to the HTTPS origin of a deployed staging portal with browser registration, sign-in, account recovery, MFA, and the staging Mailpit API enabled. If staging uses Cloudflare Access, supply `STAGING_CF_ACCESS_CLIENT_ID` and `STAGING_CF_ACCESS_CLIENT_SECRET` through the environment. If staging mail uses a different origin in its links, set `STAGING_MAIL_LINK_ORIGIN` to that origin. The browser opens those paths on `STAGING_BASE_URL`.

```sh
npx playwright test --config staging/sim/lockedout/playwright.config.mjs
```

Append `--list` to discover tests without a deployment. Use `--project en-1440` to run one locale and viewport. The expiry case waits a full hour per project. Tests create synthetic accounts through registration and query Mailpit for those addresses.
