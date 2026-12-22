# Non-authentication abuse budgets

Issue [#2002](https://github.com/Oteryn/Oteryn-Platform/issues/2002). The spec runs in Polish and English at 1440 × 900 and 390 × 900.

From `portal-rs`, build the portal and install the pinned browser test dependencies. Supply `PORTAL_E2E_ADMIN_DATABASE_URL` for a disposable local PostgreSQL 18.6 instance using the procedure in [the harness README](../README.md). Node must support `process.execve` (22.15 or later). The runner uses the installed Chromium and needs the standard harness ports plus loopback HTTPS on 18443 and STARTTLS on 587.

```sh
CARGO_BUILD_JOBS=2 cargo build --locked -p oteryn-portal
cd e2e
PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm ci --ignore-scripts
node abuse/run.mjs
```

The runner locates the debug binary using Cargo metadata, including when `CARGO_TARGET_DIR` or Cargo configuration selects a custom target directory. Set `PORTAL_E2E_BINARY` to use an existing executable directly. The runner validates the executable before launching the harness.

The runner uses `harness.mjs` to migrate and start the portal and selects the abuse spec with the shared Playwright project configuration. The seed CLI creates verified browser actors with generated credentials. Reset checks age only the saturated actor's rows in PostgreSQL and require the next real request to pass the limit. The party fixture seeds persisted ownership and public profile inputs, following `crates/community/src/party/party_tests.rs:672`. The production ownership and profile readers still run. Fixed-window checks use real proxy-to-portal connections from two loopback addresses and verify that the same account receives separate source buckets. SMTP terminates at the local sink. The referral assertions inspect the committed queue. Traces and any retained private harness logs belong on the local machine.

| Surface | Configured policy and browser contract |
| --- | --- |
| Create support ticket | Six per fixed minute per account and source. The seventh returns localized 429 with the remaining window in `Retry-After`. The open-ticket cap is ten. The form preserves a rejected draft, and closing a ticket frees a slot. `crates/web/src/ratelimit.rs:87`, `crates/support/src/tickets/web.rs:588`. |
| Reply to support ticket | Twelve per fixed minute per account and source. The thirteenth returns the same localized refusal and retry metadata. `crates/web/src/ratelimit.rs:88`, `crates/support/src/tickets/web.rs:706`. |
| Change support ticket status | Twelve per fixed minute per account and source. The thirteenth returns localized 429 with `Retry-After`. `crates/web/src/ratelimit.rs:89`, `crates/support/src/tickets/web.rs:706`. |
| Submit player report | Three attempts per account in a 60-second window anchored to its first attempt. Later attempts do not extend the window. The fourth attempt within the window returns the report-specific localized 429 and `Retry-After: 60`. The default pending cap is five and processing a report frees a slot. `crates/support/src/reports.rs:172`, `crates/support/src/reports/web.rs:273`. |
| Create party post | Five live posts and ten creations per rolling hour per account. The sixth live post or eleventh creation returns the localized 429 page with no `Retry-After`. Removing posts opens space under the active cap. `crates/community/src/party/party_store.rs:82`, `crates/community/src/party.rs:383`. |
| Report a party post | Per account, the pending cap is twenty and the rolling hourly cap is twenty new reports. Each cap accepts the twentieth report and refuses the twenty-first with the localized 429 page and no `Retry-After`. `crates/community/src/party/party_store.rs:145`, `crates/community/src/party.rs:383`. |
| Place Bazaar bid | Twenty bid requests per fixed minute per account and source. The test posts a valid payload against a missing listing, expects the handler's 404 twenty times, and requires the next response to be a localized 429 with retry metadata. `crates/web/src/ratelimit.rs:85`, `crates/bazaar/src/game/runtime/browser.rs:557`, `crates/bazaar/src/game/runtime/mod.rs:417`. |
| Send referral invitation | Twenty-five email attempts per rolling 24 hours, including resends. Returning invitations also have a cap of twenty attempts per rolling 30 days. Resending to the same recipient is allowed after 14 days. The route redirects to the same localized notice for allowed and suppressed requests and sends no `Retry-After`. `crates/community/src/referrals/campaign.rs:225`, `crates/community/src/referrals/web.rs:232`. |

The separate default restriction after three unjustified player reports in 30 days is enforced by `crates/support/src/reports.rs:202`.

PR [#2034](https://github.com/Oteryn/Oteryn-Platform/pull/2034) covers personal export and profile comment writes in [the shared rate-limit spec](../specs/rate-limits-export-profile.spec.mjs). Export allows three downloads per account and twelve per source per fixed 15 minutes. Profile updates allow ten requests per account and thirty per source per fixed minute. The profile store also limits an account to thirty successful saves in the preceding minute. See `crates/web/src/ratelimit.rs:72`, `crates/web/src/ratelimit.rs:81`, and `crates/characters/src/profile/mod.rs:351`.

## Findings

- **Forum post/reply, standalone comment, and standalone contact form routes are absent.** The closest mounted paths are support tickets, private reports, and referral email. See the composition in `bin/oteryn-portal/src/main.rs:241`, `bin/oteryn-portal/src/main.rs:207`, and `bin/oteryn-portal/src/main.rs:154`.
