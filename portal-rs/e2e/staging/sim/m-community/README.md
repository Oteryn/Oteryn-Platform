# Community staging simulation

From `portal-rs/e2e`, install the locked dependencies and list the suite.

```sh
npm ci --ignore-scripts
npx playwright test --config staging/sim/m-community/playwright.config.mjs --list
```

For a live run, set `STAGING_PORTAL_URL` to the HTTPS origin of the deployed
staging portal and remove `--list`. Set `STAGING_DOWNLOADS_URL` to the HTTPS
staging downloads origin if it is served separately. Use `CHROMIUM_PATH` for an
installed Chromium executable, or install Playwright Chromium with
`npx playwright install chromium`. If the staging origins use Cloudflare
Access, supply `STAGING_CF_ACCESS_CLIENT_ID` and `STAGING_CF_ACCESS_CLIENT_SECRET`
through the environment.

Use a staging deployment with login, registration, test email delivery through
`/__mailpit`, badges and the league, daily puzzles and collection surfaces.
Enable World reads for puzzles and collection. The suite expects cold league,
puzzle and private collection data, no active season, disabled public community
projections, party, referrals and downloads, and a public listener with producer
routes unavailable. Signup creates a synthetic account for each locale and viewport
and verifies it through its own email.
