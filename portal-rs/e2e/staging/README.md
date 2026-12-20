# Staging browser quality

Run this suite against a deployed staging portal with synthetic data and
registration enabled. From
`portal-rs/e2e`, install dependencies with `npm ci` and Chromium with
`npx playwright install chromium`. Use `node staging/run.mjs --list` to enumerate
the matrix without a deployment.

Set `PORTAL_STAGING_URL` to the staging public HTTPS origin and
`PORTAL_STAGING_STAFF_URL` to the staging staff HTTPS origin for staff cases.
Provision one synthetic account per actor before running. Sign each account in
on the appropriate staging origin, complete staff MFA, and export Playwright
storage state to a private location outside the checkout. Set
`PORTAL_QUALITY_STATE_PLAYER`, `PORTAL_QUALITY_STATE_PLATFORM_ADMIN`, and the
corresponding `PORTAL_QUALITY_STATE_<UPPERCASE_ROLE>` variables to those paths.
Use a suffix of `_EN` or `_PL` for state tied to a specific portal language.
The anonymous case uses no session. The suite checks and renews signed-in
sessions through the account or staff landing page every five minutes.

Run the matrix with `node staging/run.mjs` or narrow it with Playwright's
`--project`, `--grep`, and `--shard` flags. For example, an anonymous English
desktop pass can use `--project en-1440 --grep 'for anonymous$'`. Set
`PORTAL_QUALITY_ROUTE` to comma-separated route patterns from the inventory to
focus the crawl. Set `PORTAL_QUALITY_WORLD` to a published synthetic world and
`PORTAL_QUALITY_SAMPLE_PATHS` to comma-separated relative paths for already
published editorial content or other synthetic resources that require an ID.
The runner discovers further samples from same-origin links and GET forms.

Each locale and viewport audits distinct HTML documents with axe and real
keyboard traversal, including menus, disclosed forms and skip links. Cold
Chromium contexts check navigation budgets of 2,500 ms LCP, 0.1 CLS, 180 KB
JavaScript, 120 KB CSS and 1 MB per response, plus asset cache headers. Optional
`PORTAL_QUALITY_PAINT_TRACE=1` adds filtered Chromium rendering timings.
Evidence attaches to the test results with route patterns and audit summaries.
Keep staging authentication state and test artifacts outside commits.

## Deployed staging browser tests

Set `STAGING_URL` to the HTTPS origin of the deployed staging portal.
Use the staging deployment with identity and mail delivery enabled and Game
and commerce integrations disabled. Set both `STAGING_CF_ACCESS_CLIENT_ID`
and `STAGING_CF_ACCESS_CLIENT_SECRET` if the deployment requires Cloudflare
Access. Email links must use the configured staging origin.

From `portal-rs/e2e`:

```sh
npm ci --ignore-scripts
npx playwright test -c staging/blackbox.config.mjs --list
npx playwright install chromium
npx playwright test -c staging/blackbox.config.mjs
```

Listing needs only the origin and makes no requests. For a system Chromium
installation, set `STAGING_CHROMIUM_PATH` to its executable instead of
installing Playwright's Chromium.

The four projects cover Polish and English at 1440 and 390 pixels. Account
cases register a fresh synthetic `@example.test` address with a generated
password. The suite checks `/readyz` before each case. Two workers share the
registration request budget. If staging returns HTTP 429, wait for the
rate-limit window to clear and rerun the affected case with `--project`
and `--grep`. An explicit GET navigation can retry once after a network
failure or HTTP 502.

Cases tagged `@mail` require the staging Mailpit API under `/__mailpit/`.
Mail reads use GET and match the generated recipient and localized subject.
The unused reset link case waits 61 minutes for server-side expiry and
can be selected with `--grep @expiry`.

The browser proxy confines traffic to the configured origin. API requests
refuse redirects. The suite honors `HTTPS_PROXY` and, when explicitly supplied
through `CODEX_PROXY_CERT`, Chromium trusts the proxy CA by public-key pin.
The reporter prints test statuses and failure locations. Traces, screenshots,
and video are disabled.

## Bazaar readiness (gap 43)

`gap-43.spec.mjs` runs with its own configuration:
`npx playwright test -c staging/gap-43.config.mjs` from `portal-rs/e2e`.
