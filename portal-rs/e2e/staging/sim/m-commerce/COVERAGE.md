# Disabled commerce on staging

Run from `portal-rs/e2e`.

```sh
npm ci
npx playwright install chromium
npx playwright test -c staging/sim/m-commerce/playwright.config.mjs --list
npx playwright test -c staging/sim/m-commerce/playwright.config.mjs
```

Set `OTERYN_STAGING_URL` to the HTTPS origin of a deployed staging portal with
commerce disabled and staging registration, login and Mailpit available. Use
the suite only on a deployment dedicated to staging. Registration creates
disposable accounts and verifies them via the staging mailbox. Deployments
using Cloudflare Access can supply `STAGING_CF_ACCESS_CLIENT_ID` and
`STAGING_CF_ACCESS_CLIENT_SECRET` through the environment.

For staff coverage, provision dedicated staging accounts with the Platform Admin,
Moderator and Support roles and enroll TOTP before running. Set the environment
variables ending in `_EMAIL`, `_PASSWORD` and `_TOTP` for each of the prefixes
`OTERYN_STAGING_PLATFORM_ADMIN`, `OTERYN_STAGING_MODERATOR` and
`OTERYN_STAGING_SUPPORT`. The TOTP values are Base32 enrollment keys.
Set credentials through the runtime environment and keep them out of reports.
Missing account setup fails the relevant case.

| Surface | Assertions |
| --- | --- |
| Store | Shop, top-ups, history, transfers, test checkout and codes return 404 under the disabled profile. Products and entitlement endpoints are absent on the public listener. |
| Wallet | Internal transfers, settlements, cancellations, and account and operation reads are absent on the public listener. |
| Payments | Disabled native catalogue, balance, order, request, checkout and webhook routes return 503. Unmounted panel and test webhook routes return 404. |
| Bazaar | Mounted character and item routes return localized 503 refusals without commerce forms. Anonymous reads of mounted account Bazaar pages redirect to sign-in. Unmounted moderation or mutation paths and invalid character listing IDs keep their route-specific refusals. |
| Staff commerce | The public listener exposes no staff commerce endpoints under the disabled profile, including to signed-in staff. |
| Navigation | News exposes the localized Bazaar link at 1440px and 390px. Follow it, reload, go back, change locale and revisit in a second tab. Check the Bazaar messages and the absence of active storefront, premium and payment links. |

The route matrix runs in Polish and English for an anonymous visitor, two
newly verified players in separate sessions, and each of the three staff roles.
POST checks use inert submissions. Cases attach HTTP statuses by actor, locale
and route pattern. Private route checks cover public listener exposure only.
