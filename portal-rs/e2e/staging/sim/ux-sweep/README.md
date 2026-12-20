# Staging UX sweep

From `portal-rs/e2e`, install the pinned dependencies with `npm ci`. List the tests without staging configuration or browser binaries.

```sh
npx playwright test --config staging/sim/ux-sweep/playwright.config.mjs --list
```

For a live run, install Chromium with `npx playwright install chromium` or set
`OTERYN_STAGING_CHROMIUM` to an existing executable. Run the same command without
`--list`. Use a deployed staging instance with disposable player accounts,
published registration consent documents, staging mail capture, and an
enrolled platform administrator.

| Environment variable | Value |
| --- | --- |
| `OTERYN_STAGING_URL` | Public staging HTTPS origin |
| `OTERYN_STAGING_ADMIN_URL` | Dedicated staff HTTPS origin when configured. Defaults to the public staging origin. |
| `OTERYN_STAGING_PLAYER_EMAIL_DOMAIN` | Staging sink domain for generated player addresses |
| `OTERYN_STAGING_MAIL_API_PATH` | Same-origin Mailpit API base path, with leading and trailing slashes |
| `OTERYN_STAGING_ADMIN_EMAIL`, `OTERYN_STAGING_ADMIN_PASSWORD`, `OTERYN_STAGING_ADMIN_TOTP_SECRET` | Dedicated staging admin credentials and enrolled Base32 TOTP seed |
| `STAGING_CF_ACCESS_CLIENT_ID`, `STAGING_CF_ACCESS_CLIENT_SECRET` | Access service credentials when the public origin requires them |
| `STAGING_ADMIN_CF_ACCESS_CLIENT_ID`, `STAGING_ADMIN_CF_ACCESS_CLIENT_SECRET` | Access service credentials for a separate staff origin when required |

The public and player projects cover Polish and English at desktop and mobile
widths. The staff project signs in once and reuses the session across the
four locale and viewport combinations. Use `--project <name>` to run one
project. Player registration and the staff's pending-to-verified check create
disposable staging player records.

The crawl checks reachable destinations, browser errors, localization, mobile
overflow, form labels, image alternatives, fragments, and keyboard focus.
Findings from each run are written under the ignored `test-results/pages/`
directory. Keep that directory local. Historical findings from the source
deployment do not establish results for the current staging deployment.
