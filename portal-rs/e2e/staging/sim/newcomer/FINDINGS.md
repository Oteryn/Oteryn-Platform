# Newcomer staging simulation

Run from `portal-rs/e2e` with the deployed staging HTTPS origin in
`STAGING_BASE_URL` and the staging mail capture domain in
`STAGING_TEST_EMAIL_DOMAIN`. The suite creates unique test accounts, so use a
staging deployment with registration and login enabled and a dedicated Mailpit
inbox available under `/__mailpit/`. Verification mail must use the supplied
staging origin. The catalogue cases expect the Game-disabled staging profile.

Set both `STAGING_CF_ACCESS_CLIENT_ID` and `STAGING_CF_ACCESS_CLIENT_SECRET`
if the deployment uses Cloudflare Access. Playwright uses its installed
Chromium by default. Set `CHROMIUM_PATH` to use an existing installation.

```sh
npm ci --ignore-scripts
npx playwright test --list -c staging/sim/newcomer/playwright.config.mjs
npx playwright test -c staging/sim/newcomer/playwright.config.mjs
```

Listing requires no staging configuration. Execution checks `/readyz` and
treats an unavailable inbox or exhausted registration quota as a failed run.
The suite runs in Polish and English at desktop and mobile widths.

## Historical staging findings from the source run

The source run completed with 12 passes, two mobile failures and 14 blocked
cases. This port was checked with Playwright listing. The earlier results
describe the deployment used by the source run.

| Scenario | pl-1440 | pl-390 | en-1440 | en-390 |
|---|---|---|---|---|
| Homepage, navigation, footer and language | Pass | Fail | Pass | Fail |
| Public catalogue, Game availability and wiki errors | Pass | Pass | Pass | Pass |
| Anonymous private-page redirects and login refusal | Pass | Pass | Pass | Pass |
| Registration form validation | Pass | Pass | HTTP 503 | Pass |
| Valid registration and duplicate email | HTTP 429 | HTTP 429 | HTTP 503 | HTTP 429 |
| Malformed link and emailed verification flow | HTTP 429 | HTTP 429 | HTTP 429 | HTTP 429 |
| Verified account, preferences and concurrent sessions | Mailpit unavailable | Mailpit unavailable | Mailpit unavailable | Mailpit unavailable |

- At mobile width, tapping Community while Game World was expanded closed the
  menu. Tapping Getting started in the expanded header also lost the selected
  destination. The keyboard and footer paths worked.
- English registration returned HTTP 503 on form load or submission during
  focused runs. Other registration cases exhausted the shared staging quota.
- The Mailpit endpoint returned HTTP 404. The malformed-link check reached its
  expected result before the registration dependency in all four projects.
- Game-backed pages showed the disabled 404 surface and the Bazaar showed its
  localized HTTP 503 authority-unavailable page. The shop link opened the
  localized static preview.
