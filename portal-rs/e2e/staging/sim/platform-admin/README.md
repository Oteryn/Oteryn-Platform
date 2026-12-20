# Platform admin staging simulation

From `portal-rs/e2e`, install the locked dependencies with `npm ci` and install
Chromium with `npx playwright install chromium`. List the cases without reaching
a deployment.

```sh
npx playwright test -c staging/sim/platform-admin/playwright.config.mjs --list
```

To execute the suite, supply these variables through the staging runner's
environment and run the same command without `--list`.

| Variable | Purpose |
| --- | --- |
| `STAGING_URL` | HTTPS origin of the deployed public staging portal. |
| `STAGING_ADMIN_URL` | HTTPS origin of the deployed staff portal if it has a separate host. Defaults to `STAGING_URL`. |
| `STAGING_FOUNDER_EMAIL` | Dedicated staging administrator account whose mail is delivered to the staging Mailpit instance. |
| `STAGING_FOUNDER_TOTP_SECRET` | Authenticator setup key for the founder. The team journey requires it for staff confirmation. |
| `STAGING_COLLEAGUE_EMAIL_DOMAIN` | Domain delivered to the staging mail sink for generated colleague accounts. |
| `STAGING_CF_ACCESS_CLIENT_ID` and `STAGING_CF_ACCESS_CLIENT_SECRET` | Optional staging service header pair for deployments behind Cloudflare Access. |

The deployment needs public signup, password recovery, Mailpit at
`/__mailpit`, browser MFA and staff confirmation. The team journey expects the
staff panel, players, support and the read console to be enabled and commerce
to be disabled. Run one copy at a time against the configured founder. The
suite rotates that account's password, registers synthetic accounts, creates
a custom role and a support ticket, and revokes the colleague grants. Use a
disposable staging dataset with a mail sink. Test output belongs in the ignored
output directory and can contain staging account details.
