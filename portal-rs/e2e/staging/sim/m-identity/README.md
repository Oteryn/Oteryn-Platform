# Staging identity journeys

From `portal-rs/e2e`, install the locked dependencies with `npm ci`.
List the tests without a deployment or browser installation.

```sh
npx playwright test --config staging/sim/m-identity/playwright.config.mjs --list
```

To run the suite, install Playwright Chromium with `npx playwright install chromium`
and set `STAGING_IDENTITY_URL` to the HTTPS origin of a deployed, disposable
staging portal. Use a deployment with identity and closure intake enabled,
OAuth disabled, published terms and privacy documents, and same-origin Mailpit
mounted at `/__mailpit`. Configure the portal to send test mail to this sink
and generate verification and reset links on the staging origin. If the deployment
uses Cloudflare Access, provide `STAGING_CF_ACCESS_CLIENT_ID` and
`STAGING_CF_ACCESS_CLIENT_SECRET` in the environment.

```sh
npx playwright test --config staging/sim/m-identity/playwright.config.mjs
```

The staff reset journey requires four distinct disposable seeded accounts, one
each in `STAGING_IDENTITY_STAFF_PLATFORM_ADMIN_EMAIL`,
`STAGING_IDENTITY_STAFF_SECURITY_ADMIN_EMAIL`,
`STAGING_IDENTITY_STAFF_SUPPORT_EMAIL`, and
`STAGING_IDENTITY_STAFF_GAME_VIEWER_EMAIL`. Provide the corresponding
`_TOTP` variable in place of `_EMAIL` for any already enrolled account.
The journey changes their credentials. Player accounts use generated addresses
and passwords. Use a staging deployment reserved for test data because the
suite creates accounts, changes preferences, and requests and cancels closure.

The suite runs in English and Polish at desktop and mobile widths. Traces,
screenshots and video are disabled. Keep test output private since failures
can include browser locators, form values, and email link URLs.
