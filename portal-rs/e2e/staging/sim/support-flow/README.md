# Staging support simulation

Run from `portal-rs/e2e` after `npm ci` and `npx playwright install chromium`.

```sh
npx playwright test --config staging/sim/support-flow/playwright.config.mjs --list
npx playwright test --config staging/sim/support-flow/playwright.config.mjs
```

Listing works without staging configuration. For a live run, supply these
environment variables.

- `STAGING_URL` and `STAGING_ADMIN_URL` are the deployed HTTPS origins for
  the player and staff portals. Use an isolated deployment with registration,
  support, moderation, and notification delivery enabled.
- `STAGING_TEST_EMAIL_DOMAIN` is the domain routed to staging Mailpit.
  The player origin must expose the Mailpit API at `/__mailpit` and
  send verification links on that origin.
- `STAGING_SUPPORT_EMAIL`, `STAGING_SUPPORT_PASSWORD`, and
  `STAGING_SUPPORT_TOTP_SECRET` identify a dedicated support account with
  confirmed TOTP. The moderator uses the corresponding `STAGING_MODERATOR_*`
  variables. Use distinct accounts with their respective staff roles.
- Supply `STAGING_CF_ACCESS_CLIENT_ID` and `STAGING_CF_ACCESS_CLIENT_SECRET`
  together if both staging origins require Cloudflare Access.

The suite runs English and Polish at desktop and mobile widths. Each run
registers fresh synthetic players and leaves their tickets and reports in
staging. The staff journey issues and revokes temporary sanctions against its
own synthetic player.
