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
