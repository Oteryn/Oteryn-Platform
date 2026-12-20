# Staging visual suite

Run from `portal-rs/e2e` after installing the locked npm dependencies and
Playwright Chromium. Set `STAGING_ORIGIN` to the deployed staging HTTPS origin.

```sh
npx playwright test --config staging/sim/visual/playwright.config.mjs --list
npx playwright test --config staging/sim/visual/playwright.config.mjs
```

The first command lists the tests without contacting staging. The second crawls
the Polish and English portal at 390, 768 and 1440 CSS pixels. The anonymous
audit compares the recorded routes, layout and component styles against the
checked-in reference fingerprints. Playwright writes live measurements,
inventory and screenshots to the ignored `test-results/` directory.

Use dedicated synthetic staging accounts. Set `STAGING_PLAYER_EMAIL` and
`STAGING_PLAYER_PASSWORD` for a verified player with room to create characters.
Set the corresponding `STAGING_EDITOR_*` and `STAGING_MODERATOR_*` variables
for the content editor and moderator. For any account using an authenticator,
provide its base32 seed through the corresponding `STAGING_*_TOTP_SECRET`.
The registration journey creates synthetic accounts. The editorial journey
creates a draft, publishes both translations and removes the article afterward.

For an access-protected deployment, supply `STAGING_CF_ACCESS_CLIENT_ID` and
`STAGING_CF_ACCESS_CLIENT_SECRET` together. `STAGING_PROXY` and
`CHROMIUM_PATH` are optional. Keep generated artifacts local.
