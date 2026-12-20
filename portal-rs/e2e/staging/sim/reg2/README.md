# Staging registration journey

From `portal-rs/e2e`, use Node.js 22 or later and install the pinned dependencies with `npm ci`. Install Playwright Chromium with `npx playwright install chromium` or set `CHROMIUM_PATH` to an existing Chromium binary.

List the 16 cases without a deployment or credentials.

```sh
npx playwright test --config staging/sim/reg2/playwright.config.mjs --list
```

To run the suite, set these variables in the runner environment.

- `STAGING_BASE_URL` is the HTTPS origin of an authorized staging deployment. It serves `/readyz` and Mailpit at `/__mailpit` on that origin.
- `STAGING_REG2_EMAIL_DOMAIN` routes disposable test addresses to the staging mail sink. The suite creates fresh accounts through normal signup.
- `STAGING_REG2_BREACHED_PASSWORD_1` and `STAGING_REG2_BREACHED_PASSWORD_2` are two distinct synthetic samples known to the deployment's breached-password checker.
- `STAGING_CF_ACCESS_CLIENT_ID` and `STAGING_CF_ACCESS_CLIENT_SECRET` are required together when the deployment uses Cloudflare Access service authentication.

Use a staging profile that allows public signup and password recovery through the test mail sink, with the account overview, sessions and notification preferences enabled. The navigation checks expect the staging profile with payments turned off and Game-backed journals and bazaar reads unavailable. Use a deployment whose account and mail retention permits disposable test data.

```sh
npx playwright test --config staging/sim/reg2/playwright.config.mjs
```

The four cases run in Polish and English at desktop and mobile widths. They cover signup validation and breached-password refusal, a signup-to-reset journey with two independent browser sessions, and localized password recovery throttling.
