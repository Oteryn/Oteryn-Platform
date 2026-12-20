# Deployed editorial simulation

From `portal-rs/e2e`, install the locked dependencies with `npm ci` and install Chromium with `npx playwright install chromium`. List the suite without a deployment with:

```sh
npx playwright test --config staging/sim/m-content/playwright.config.mjs --list
```

For a live run, set `STAGING_URL` to the deployed public staging HTTPS origin and omit `--list`. The suite creates player accounts and resets the nominated editor's password. Use a disposable editor and a staging mail sink.

- `STAGING_SIGNUP_EMAIL_DOMAIN` supplies the signup test mail domain. Set `STAGING_SIGNUP_WORLD` to the test world ID when signup also creates a character.
- `STAGING_EDITOR_EMAIL` nominates the disposable editor for the English desktop recovery test. If the account already has MFA enabled, supply its key through `STAGING_EDITOR_TOTP_SECRET`. Otherwise the test enrolls MFA.
- When the origin requires Cloudflare Access service authentication, supply `STAGING_CF_ACCESS_CLIENT_ID` and `STAGING_CF_ACCESS_CLIENT_SECRET` together.
- Recovery requires Mailpit at `/__mailpit/` and email links on the staging origin. Signup checks the pending-verification state when the Mailpit route is absent.
- The Wiki checks expect guides and disabled entity routes by default. Set `STAGING_WIKI_CATALOG=unavailable` for a staging profile with entity reads enabled and no qualified catalog. Set `STAGING_WIKI_CALCULATORS=enabled` if calculators are enabled. The places checks use the staging profile without qualified places data.
