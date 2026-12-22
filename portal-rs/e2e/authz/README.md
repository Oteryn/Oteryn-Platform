# Authorization matrix

Regenerate the route inventory and actor probe data with `python3 authz/generate.py`
from `portal-rs/e2e`. Use `--check` to verify both committed outputs and the
coverage gate.
The inventory includes composition in `bin/oteryn-portal`, implicit Axum HEAD
dispatch, and distinct configured and unavailable native checkout guards. The actor definitions use permission defaults from the Rust RBAC catalog.

`python3 authz/check_coverage.py` reports every unprobed actor, method and route
by listener, including routes added since the last generation. The actor
matrix includes every built-in role, the anonymous and ordinary player
sessions, and a signed-in player requesting someone else's resource. Existing
local limitations still satisfy the registration ledger where applicable.
The actor matrix requires executable probes and fails while cells remain open.

The generated read cases use the exact HTTP status in
`route-expectations.json` with the RBAC guard and existing raw boundary
assertions where applicable. The **Needs decision** section identifies cells
that still require an exact response contract or a runnable fixture. Use
`--summary` for counts. Run the generated probes with
`node run.mjs /absolute/path/to/browser/env.json test --config authz/actor-cases.config.mjs`.

## Database assertions

Refusal assertions preserve all existing rows in `public.audit_log` and
require the expected list of newly appended refusals. The non-audit check
fingerprints every regular application table in a repeatable-read transaction.
It has two narrowly scoped bookkeeping exclusions.

- On `public.web_sessions`, exclude `last_seen_at`, `updated_at`, and
  `idle_expires_at` only for the session presented on the tested request.
  Other fields and sessions stay in the fingerprint.
  [Session middleware](../../crates/web/src/session.rs#L480)
- On `public.referral_activity`, check the tested session's account row against
  the session update. An activity
  change requires an advance in that session's last-seen timestamp.
  `last_activity` must equal the greater of the previous activity and the
  refreshed session timestamp. `updated_at` must follow the refresh. Existing
  row identity and other columns remain strict. All other accounts' rows stay
  in the fingerprint.
  [Session activity trigger](../../migrations/20261118130101_fb_referral_activity_flag.sql#L58)
- Charged refusals for Bazaar sell/bid, store-code redemption, and OAuth assert the exact
  limiter name and applicable bucket. Exactly one counter increases by one. Every
  other counter and business table stays in the comparison.
  [Shared rate-limit policies](../../crates/web/src/ratelimit.rs#L78)
- OAuth protocol refusals preserve all existing `public.oauth_security_events`
  rows and verify the exact appended `oauth_refused` and `oauth_http_refused`
  events with their expected account binding. OAuth code and token tables stay
  in the business-state comparison.
- Enabled gateway refusals and idempotent revocations verify the one shared
  admission service bucket in `public.native_admission_budgets`. The counter
  advances once or starts at one on window rollover. The harness sets the
  budget itself. A deployment may set `PORTAL_NATIVE_ADMISSION_REQUESTS_PER_MINUTE`
  up to 2000: install the new binary first, then raise the setting; lower the
  setting before going back to an older binary, because an older one refuses
  every login above 600.
  [Admission budget](../../crates/gameauth/src/admission/store.rs#L435)

Run the browser and private harnesses on separate disposable local databases
with distinct listener ports. Once the browser launcher reports readiness,
stop its `serve` and `worker` children with SIGINT and keep the launcher
running. The launcher owns the disposable database and browser HTTPS proxy.
Restart the same portal binary with the same browser environment and an unused
private listener port. The example port below is separate from the browser
producer destinations and the private harness's listeners.

```sh
PORTAL_E2E_BINARY=/absolute/path/to/oteryn-portal \
node authz/serve-isolated.mjs /absolute/path/to/browser/env.json 18447
```

The browser proxy still reaches the real portal, and the independent private
harness serves the TLS and service-token checks. This keeps periodic producer
and outbox writes out of the observation window while retaining the affected
tables in the assertion. The launcher also enables the provider webhook with
an ephemeral signing key and starts the direct native TLS listener on 18444
by default. Pass a third argument to use a different native port and set
`PORTAL_E2E_BROWSER_NATIVE_ORIGIN` in the test environment.

Suspend the private harness's `worker` child with SIGSTOP after the harness
reports ready. The gateway checks compare its database across requests.
Resume the child with SIGCONT before stopping the private harness.

Two fixtures stand in for the stopped processes. `email-change-worker.mjs` holds
the worker's presence lock while a test requests an email change, and `hunts.mjs`
publishes a character feed while a test reads hunt sessions, then restores it.

A database snapshot locks every table and index in one transaction. Use a
PostgreSQL cluster that no other suite uses at the same time. With the default
`max_locks_per_transaction`, parallel suites can exhaust the lock table, and the
snapshot then fails with `out of shared memory`.

## Run

From `portal-rs/e2e`, use the browser harness's private environment file and
the private harness's report path. Supply the built portal executable for the
seed CLI. Use the existing harness launchers described in [the E2E README](../README.md).

```sh
PORTAL_E2E_BINARY=/absolute/path/to/oteryn-portal \
PORTAL_E2E_HARNESS_REPORT=/absolute/path/to/private-harness/report.json \
node run.mjs /absolute/path/to/browser/env.json test --config authz/all.config.mjs
```

The command exercises all four projects. The narrower configs run public and
private listener checks (`playwright.config.mjs`), protected reads and editorial
workflows (`protected.config.mjs`), account sessions, support and content
(`sessions.config.mjs`), wiki editorial workflows (`wiki.config.mjs`), browser
credentials (`credentials.config.mjs`), store codes (`store-codes.config.mjs`), and termination
(`termination.config.mjs`). Use
separate disposable databases for concurrent project runs because refusal
comparisons include every application table in the database.

To exercise alternative registrations for the disabled coin checkout and
marketplace integrations, start another disposable browser profile with
`PORTAL_E2E_AUTHZ_UNAVAILABLE=1` when invoking `serve-isolated.mjs`. Run
`authz/checkout-unavailable.config.mjs` against that profile in all four
projects.

## Enabled gateway credentials

Use the dedicated private harness and suspend its worker as described above.
Build the local recovery custody fixture with `node authz/build-gateway-custody.mjs`
and set `PORTAL_E2E_AUTHZ_RECOVERY_CUSTODY_BINARY` to the printed executable path.
This fixture uses the Portal keyring and publishes its public key in the recovery
trust scope for the disposable database. Run `authz/gateway-credentials.config.mjs`
with the same environment variables as the main matrix. The test starts an
additional real Portal and gateway with protocol 3 enabled. Reserve four unused
loopback ports starting at `PORTAL_E2E_AUTHZ_GATEWAY_PORT_BASE` (default `18950`).
Run this config alone on its private database.

## Bazaar authorization with signed custody

Run `authz/bazaar.config.mjs` on a **separate** disposable `local.mjs` profile
with its real Game producers and worker active. The test seeds a signed
destination and custody through the producer, then waits for the real listing
to become active. The League producer pauses through its local control during
the spec. During a refused request the spec suspends the launcher and its
matching worker, waits for open producer transactions to finish, uses the direct
native HTTPS listener, and resumes both processes in teardown.

Start the browser launcher with a known scratch path and a direct native TLS
listener on an unused port. Point `OTERYN_NATIVE_TLS_CERT_FILE` and
`OTERYN_NATIVE_TLS_KEY_FILE` at the `cert.pem` and `key.pem` that the launcher
creates in that directory. For the test invocation, set
`PORTAL_E2E_AUTHZ_BAZAAR_LAUNCHER_PID` to that launcher PID as the same OS user and
`PORTAL_E2E_BROWSER_NATIVE_ORIGIN` to its loopback HTTPS origin. The browser
origin and direct listener use the same hostname and different ports.

## Executable coverage

The inventory keys each method and path by listener. The public listener
serves anonymous, account, and staff routes. The guard on each registration
describes its required authority. Public browser cases use 19 actors.
Explicit HEAD requests check the same authorization
outcome as GET and assert an empty body. The fallback profile separately
exercises all nine standard methods on the unavailable checkout registration,
including GET and POST.
Page aliases without a route of their own, and email-change links during a pause,
reach the site fallback in `crates/web/src/lib.rs`. It never checks the method, so
the inventory lists these paths with all nine methods.
Bazaar item cases are keyed by the startup profile. The unavailable profile and
the Game-backed browser profile have their own cases. The generic qualified item
router is an embedding API with no Portal startup mount, recorded separately in
the local limitations.

The [browser boundary cases](browser-boundaries.json) check exact statuses
and redirect locations for guest and account requests. Write cases also use
a signed-in session without CSRF. The local harness adds a matched-route
response header so a fallback response cannot be mistaken for a mounted
route. The metrics cases use a disposable local bearer token.

The transport handshake is checked once on each private listener per project.
The HTTP probes present CA-valid peers and check exact route outcomes.
[Private HTTP expectations](private-http.json) identifies routes that reject
the wrong peer and routes whose authority configuration is unavailable in the
standard private profile. The browser-backed private listener exercises the
Bazaar, account closure, admin-control and League identities. The native
admission listener checks its service token in the actor runs.

[Local limitations](local-limitations.json) records source-backed exceptions.
Implicit HEAD inherits a local limitation only when its GET handler is
unavailable under the same registration.
