# Deployed staging browser tests

Set `STAGING_URL` to the HTTPS origin of the deployed staging portal.
Use the staging deployment with identity and mail delivery enabled and Game
and commerce integrations disabled. Set both `STAGING_CF_ACCESS_CLIENT_ID`
and `STAGING_CF_ACCESS_CLIENT_SECRET` if the deployment requires Cloudflare
Access. Email links must use the configured staging origin.

From `portal-rs/e2e`:

```sh
npm ci --ignore-scripts
npx playwright test -c staging/playwright.config.mjs --list
npx playwright install chromium
npx playwright test -c staging/playwright.config.mjs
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
