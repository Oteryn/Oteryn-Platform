# Staging player account journeys

From `portal-rs/e2e`, install the locked dependencies with `npm ci` and
list the cases without connecting to staging.

```sh
npx playwright test --config staging/sim/security-player/playwright.config.mjs --list
```

For a live run, set `STAGING_BASE_URL` to the deployed HTTPS staging origin and
`STAGING_TEST_EMAIL_DOMAIN` to the domain delivered to staging's Mailpit sink.
The suite creates fresh synthetic accounts and reads their mail through
`/__mailpit/api/v1` on that same origin. Set `STAGING_CF_ACCESS_CLIENT_ID` and
`STAGING_CF_ACCESS_CLIENT_SECRET` if the deployment uses Cloudflare Access.
Use Playwright's Chromium or set `CHROMIUM_PATH`.

Use a deployment with account-only registration, email delivery, account
credentials and recovery, passkeys, session history, MFA, the security wizard,
privacy export, and Game-backed closure intake enabled. Run one project at a time
and allow the shared staging export quota to replenish between successive runs.

```sh
npx playwright test --config staging/sim/security-player/playwright.config.mjs --project en-1440
```

The other projects are `en-390`, `pl-1440`, and `pl-390`. Traces, screenshots,
and video are disabled because these flows handle account data.
