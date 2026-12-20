# Deployed staging CMS browser suite

Run from `portal-rs/e2e` after `npm ci` and `npx playwright install chromium`.

```sh
npx playwright test --config staging/sim/content-editor/playwright.config.mjs --list
npx playwright test --config staging/sim/content-editor/playwright.config.mjs
```

Listing needs no environment configuration. For a live run, supply these
settings through the environment.

| Variable | Value |
| --- | --- |
| `OTERYN_SIM_STAGING_URL` | HTTPS origin of the deployed public staging portal |
| `OTERYN_SIM_STAFF_URL` | HTTPS origin of the deployed staff panel when it uses a separate host |
| `OTERYN_SIM_EDITOR_EMAIL`, `OTERYN_SIM_EDITOR_TOTP_SECRET` | Dedicated staging content editor with enrolled TOTP |
| `OTERYN_SIM_SUPPORT_EMAIL`, `OTERYN_SIM_SUPPORT_TOTP_SECRET` | Dedicated staging support account with enrolled TOTP |
| `OTERYN_SIM_PLAYER_EMAIL_DOMAIN` | Staging mail domain that accepts generated registration addresses |
| `STAGING_CF_ACCESS_CLIENT_ID`, `STAGING_CF_ACCESS_CLIENT_SECRET` | Optional service credentials when Cloudflare Access protects staging |
| `CHROMIUM_PATH` | Optional path to an installed Chromium |

The deployment needs account-only signup, password recovery, and Mailpit at
`/__mailpit/api/v1` on the public origin. Use dedicated staging accounts
because suite setup resets both staff passwords through the recovery UI.
The suite creates player accounts, removes its news and page entries, and
archives its Wiki guides. Run one suite invocation at a time per pair of
staff accounts. Keep browser debug logging and recording off during live runs.
