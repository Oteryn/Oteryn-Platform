# Security and operations staging simulation

Run from `portal-rs/e2e` with the Playwright dependencies installed.

```sh
npm ci
npx playwright install chromium
npx playwright test -c staging/sim/security-ops/playwright.config.mjs --list
npx playwright test -c staging/sim/security-ops/playwright.config.mjs
```

The list command needs no staging configuration. To execute the suite, set
`STAGING_URL` and `STAGING_STAFF_URL` to the deployed public and staff HTTPS
origins for a staging environment approved for test traffic. If both origins
are behind the same Cloudflare Access gate, configure
`STAGING_CF_ACCESS_CLIENT_ID` and `STAGING_CF_ACCESS_CLIENT_SECRET`. The
suite attaches these headers only to same-origin requests and handles each
redirect separately.

Use dedicated test accounts. Supply a verified player with no existing
sessions and with password sign-in and no MFA through `STAGING_PLAYER_EMAIL`
and `STAGING_PLAYER_PASSWORD`. The session check revokes the fixture's web
sessions. Provision Security Admin and Operations accounts with confirmed
TOTP. Supply `STAGING_SECURITY_EMAIL`, `STAGING_SECURITY_PASSWORD`,
`STAGING_SECURITY_TOTP_SECRET` and the equivalent `STAGING_OPERATIONS_*`
variables. Run one invocation per fixture set. Set
`STAGING_TEST_EMAIL_DOMAIN` to a staging-controlled test mail domain for the
registration validation and recovery refusal checks.

## Source staging observations

The source run reported 23 passes and 9 skips across Polish and English at
desktop and mobile widths. Health and readiness, signed-out session redirects,
and download origin method and unpublished-metadata refusals passed in all
four projects. Stable download metadata was unavailable, so successful
delivery of the published timestamp remained unverified. The staff origin
returned 404 for the staff panels in that run. Registration availability
and shared rate limits blocked authenticated player revocation. The source
run confirmed no product defects.

The port uses the configured staff origin and pre-provisioned accounts for the
authenticated scenarios. Environment prerequisites and repeated rate limits
surface as failures. Download availability and optional staff route availability
are reported as staging annotations. The train verification listed 32 cases.
The observations above apply to the source run.
