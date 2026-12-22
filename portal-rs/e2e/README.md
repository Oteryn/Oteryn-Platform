# Portal browser qualification

Node 22+, Python 3 (pinned negative fixture generation), OpenSSL, the repository Rust toolchain, PostgreSQL 18.6, and an installed Chromium are required. No browser download is performed. The suite has four projects: Polish and English, each at 1440 × 900 and 390 × 900. Retries are disabled. Traces and screenshots remain local and can contain throwaway authentication material; do not publish them.

## CI tiers

| Tier | Trigger | Browser coverage |
| --- | --- | --- |
| PR smoke | PR to `main` without `heavy-tests` that changes no `portal-rs/` file (or is a draft), on open, reopen, synchronize, or ready for review | `en-390`, one shard, existing `@layout` cases |
| Heavy PR and main push | Ready PR that changes `portal-rs/` or carries `heavy-tests`, or any push to `main` | `en-1440` full corpus across six shards, plus one `en-390` layout shard and one `pl-1440` i18n shard |
| Nightly full | Existing `Portal RS E2E` schedule at 02:23 UTC on `main` | Full corpus in `en-1440`, `en-390`, `pl-1440`, and `pl-390`, six shards each, plus every suite in `ci-suites.mjs` |

Manual dispatch runs the nightly set and accepts project and shard overrides
for the full corpus. A failing browser shard fails its workflow and uploads any
Playwright evidence in `e2e-<project>-<job-index>` for seven days. A failing
suite leg uploads its evidence in `suites-<leg>`.

[`ci-suites.mjs`](ci-suites.mjs) lists the suites that need their own stack or
configuration, how each one starts, and the legs that group them into jobs. Run
a suite as CI does with a throwaway PostgreSQL administrator URL in
`PORTAL_E2E_ADMIN_DATABASE_URL` and an absolute `PORTAL_E2E_BINARY`:

```sh
node ci-suites-run.mjs account-flows
node ci-suites-run.mjs --leg <leg>
```

The runner lists the tests first and fails when a listed test is missing,
skipped or not green. It keeps the private logs of a failed suite and prints
their path. `node --test ci-suites.test.mjs`, which the build job runs, fails
when no CI job starts a `*.spec.mjs` file. Add a new spec file to a profile, or
to `notInCi` with the reason.

The `login burst` suite measures many game logins that start at the same moment;
see [Portal login burst](../../docs/testing/PORTAL_LOGIN_BURST.md).

The launchers install the default legal pages after migrations in `local` and
`testing`. With `OTERYN_ENV=preprod`, the cross-repository harness instead
seeds approved signup fixtures in its fresh local database and checks both
locales before starting. The fixture versions use `OTERYN_TERMS_VERSION` and
`OTERYN_PRIVACY_VERSION`, each defaulting to `e2e-approved-v1`. Pass `--outbox`
to the harness to enable the local HTTPS origin and SMTP sink for signup.
When using an already running isolated testing portal, run
`OTERYN_ENV=testing oteryn-portal install-legal-pages`
against its database before running `specs/legal-pages.spec.mjs` or exercising
browser signup.

From the repository root, with Node 22.19+ and `certutil` from `libnss3-tools` on
`PATH` and a throwaway local
PostgreSQL 18.6 already running (nothing outside the repository is sourced):

```sh
cd portal-rs/e2e
PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm ci --ignore-scripts --cache /tmp/portal-browser-npm
# Supply a LOCAL disposable PostgreSQL administrator connection through the environment.
# Do not put credentials in this file or commit them.
node local.mjs
```

`local.mjs` requires `PORTAL_E2E_ADMIN_DATABASE_URL`. It creates uniquely named disposable databases for the portal, Rust tests and query catalog. It generates throwaway keys and a local CA/server certificate, builds with `cargo build --locked -p oteryn-portal`, migrates, and starts the portal, worker, Game API gateway, native TLS listener, TLS SMTP sink and HTTPS proxies on loopback. It enables module flags found in Rust source and reports its scratch directory. By default, SMTP needs ports 465 and 587. If the local user cannot bind those ports, set `OTERYN_SMTP_PORT=1587` (or another free port) to run the STARTTLS sink without implicit TLS on port 465. The query catalog listener uses ports 18084 and 18450. Native game authority/evidence is never fabricated. Ctrl-C stops the task processes and drops their databases. The scratch directory is retained for local investigation and should be removed after inspecting the report.

The player identity spec uses a direct TLS listener on loopback port 18447 to
issue a ticket with a remembered-device credential. A second portal process
shares the disposable database and serves the flag-off browser case at
`https://localhost:18448`. Both listeners use the generated local certificate.

In a second shell, export the same local `PORTAL_E2E_ADMIN_DATABASE_URL` for the
Bazaar fallback test, which creates its own disposable database. Use the scratch
path printed by the launcher:

```sh
cd portal-rs/e2e
CHROMIUM_PATH=/usr/bin/chromium node run.mjs /absolute/scratch/env.json test
```

The runner imports the disposable CA into Chromium's Linux NSS database and
passes it to the Playwright Node process. The NSS trust entry is removed when
the runner exits.

The launcher also starts the outbox harness on loopback ports 18180, 18544, 18191 and
18190. The outbox spec uses that harness's separate database, Game mTLS identities,
and OS-assigned HTTPS and STARTTLS ports. The default suite discovers the spec
automatically, and the main suite keeps its own Store catalogue and character feeds.

That is the exact browser command; it runs every project. `--project=pl-390` can be appended for diagnosis. The existing Chromium path can be overridden using `CHROMIUM_PATH`; never run a browser installation command when Chromium is present.

The Portal RS E2E workflow sets `E2E_REDUCED_MATRIX=1` on eligible pull requests
and main pushes. This runs the full corpus on `en-1440` in six shards, plus one
shard each for `@layout` on `en-390` and `@i18n` on `pl-1440`. Leave the
variable unset for full coverage across all four projects, as in local,
scheduled, and manual runs with `projects=all`.

Start the query-parameter matrix from the same default `node local.mjs` stack.
The matrix selects its catalog listener and quota database from `env.json` for
Wiki, Atlas and portal catalog searches. The listener serves the checked-in
WorldStore fixture imported by `seed query-catalog '{}'` from the launcher's
checkout. A prebuilt `PORTAL_E2E_BINARY` can live outside that checkout.
`wiki-world.spec.mjs`
continues to use the default portal listener and pinned native fixture.

```sh
node run.mjs /absolute/scratch/env.json test specs/query-params.spec.mjs specs/wiki-world.spec.mjs --workers=1
```

To run just the export and profile quota checks in all four projects, append
`specs/rate-limits-export-profile.spec.mjs` to that command. The spec uses the
seed CLI for disposable accounts and the local mTLS producer for character
ownership. The loopback HTTPS proxy forwards the synthetic client addresses used
to exhaust the IP quotas across distinct accounts.

Use a native Node 22+ installation, so loopback services and Chromium run together.

For an already running isolated portal, set `PORTAL_E2E_ORIGIN` and
`PORTAL_E2E_DATABASE_URL`. To include the query matrix in `npm test`, also set
`PORTAL_E2E_QUERY_ORIGIN` and `PORTAL_E2E_QUERY_DATABASE_URL` to the separate
local listener and disposable database seeded with the query catalog. When the
journal email route case is selected, set `OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY`
to the portal's weekly journal email mode, `smtp` or `off` (use `off` when the
portal leaves it unset). Run
`node --test standalone.test.mjs` to check the standalone command.
`run.mjs` supplies the mode from `env.json`. The
Bazaar legacy spec also needs the matching
`OTERYN_DATABASE_URL`, the built `PORTAL_E2E_BINARY`, and the local administrator
URL for the fallback harness. OAuth cases require the local proxy callback receiver. Fixtures refuse non-local connections and database names without the `portal_e2e_` prefix. Registration seeds the same synthetic password-breach corpus used by the identity crate's tests; browser proof of work, CSRF, quotas and verification mail remain active. Registration waits for the real quota window instead of changing limits or deleting quota rows. The local proxy receives OAuth client redirects at `/__oauth/callback` and serves the captured mail at `/__mail`. These are harness endpoints.

For the split-origin staff regression in `fix-small.spec.mjs`, launch `local.mjs`
with `PORTAL_E2E_SPLIT_STAFF_ORIGIN=1`. This adds a loopback HTTPS listener on
port 443 and configures `OTERYN_ADMIN_HOST=127.0.0.1:443`. Chromium uses
`https://127.0.0.1` for staff while the public origin remains
`https://localhost:18443`. Run `fix-small.spec.mjs` with this harness
configuration. Other staff specs use the default single origin.

The local launcher supplies a disposable Bazaar Game producer and the real private transport. Character/item Bazaar and account listing reads require HTTP 200, no-store, the shared shell and CSRF refusal for every rendered mutation. Missing listing references require HTTP 404; malformed UUIDs require HTTP 400. Both retain no-store and the shared shell without account disclosure. The dedicated Bazaar spec proves funded bids, delivery, seller credit and Game-refusal behavior against synthetic fixtures; it does not qualify a production Game integration.

The GM read spec uses the local launcher's disposable ADM-01 agent certificate
and signing keys. It registers the agent, verifies Platform-signed requests
claimed over the TLS 1.3 internal channel, and posts signed results. The Rust
suite validates the result payloads against the pinned ADM-01 schemas. The
Bazaar spec seeds an eligible account's pending Platform report and submits
the moderator's decision through the staff form. The public intake refusal is
covered separately through the existing authority boundary.

Game-login-history, journal-report and dashboard startup adapters still document missing accepted game authority. Those cases assert exactly HTTP 503, no-store and no account-data disclosure; they do not prove a successful game-backed flow.

The focused `specs/season-pass.spec.mjs` uses the `local.mjs` browser launcher
and runs in all four projects. It uses the seed CLI for a verified player
and the sandbox checkout to fund the real Wallet. Run
`node run.mjs /absolute/scratch/env.json test specs/season-pass.spec.mjs`
with `PORTAL_E2E_BINARY` set if the launcher used a prebuilt binary.
The browser launcher enables the three default-off pass flags. The spec claims
one Premium-day reward and checks that a season with a cosmetic reward is not
sold. An empty season catalog still gives a private 503.

The suite includes public navigation/accessibility checks, identity lifecycle, account surface reads/CSRF, ticket creation/reply/foreign-owner refusal, character requests, recovery-key management, player reports, party refusal and staff bootstrap/MFA/navigation. The report distinguishes the completed composition flows from broader product workflows outside this task. Tests retain strict success assertions for required portal flows. A game-dependent refusal must be explicitly documented and asserted before it can count as qualified.

After the browser suite, stop the launcher’s `serve` and `worker` child processes
with SIGINT, keeping `local.mjs` itself alive until Rust acceptance completes. The
composed-binary Rust test binds the same default private admission port; running
both servers together causes a port conflict. Stopping the launcher instead would
drop its disposable test database.

Workspace acceptance uses the generated `PORTAL_TEST_DATABASE_URL`. Export it from the private scratch JSON without printing it, then run:

```sh
cd portal-rs
RUST_TEST_THREADS=1 cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
RUST_TEST_THREADS=1 cargo test --locked
```

The thread bound limits concurrent PostgreSQL schemas; it does not skip tests. Read [REPORT.md](REPORT.md) for observed outcomes and [ENVIRONMENT.md](ENVIRONMENT.md) for source-derived variable names.

The local sink serves implicit TLS on 18465 for all portal mail senders,
sharing the captured mailbox.
Certificate verification and authenticated SMTP stay enabled. E-mail-change delivery
runs on the existing one-minute worker schedule; its browser case waits for that
schedule. Public navigation allows enough time to analyze every HTML refusal with
the same shell, focus, overflow and accessibility assertions as successful pages.
Cold projections require exactly 503 and no-store. Expected browser network notices
for those exact 503 destinations are recorded separately from unexpected console or
script errors. Missing routes and arbitrary failures remain failures.

Registration allows 90 seconds for the real browser proof of work. Native form
actions allow 30 seconds for password hashing and navigation. These waits retain
the exact destination assertions, production proof difficulty and zero retries.


## Empty-Game browser crawl

With the prerequisites above and `PORTAL_E2E_ADMIN_DATABASE_URL` set to a
disposable loopback PostgreSQL administrator URL, run from the repository root:

```sh
node portal-rs/e2e/crawl/run.mjs
```

Append `--project=pl-1440 --project=en-390` for the desktop and mobile checks
used during development. The launcher uses its own Playwright configuration
and a fresh harness database with its own login. The portal and test runner
use this login. Teardown stops the services, drops the database and its role,
and removes the fixture credentials and private keys. Local route reports
are under the printed `.harness/crawl-*` path.

The crawl starts from the home page, registered destinations, explicitly
declared Game-dependent routes, and staff routes for all three actors.
A local proxy limits Chromium and its API clients to the fixture origin from
sign-in through the crawl, including across redirects. Each project checks
staff access as an anonymous visitor, a player, and a built-in Platform
administrator signed in with MFA. It renders its locale in Chromium and checks
HTTP responses for links to the alternate locale.

The fixture seeds Platform accounts and a world registry entry through the
seed CLI. No Game snapshots are published. Each declared unavailable page must
return exactly 503 with `no-store`, the expected localized message and empty
layout, and no private fixture data or mutation form. The private-data check
uses distinct values from the actor's account and another seeded account.
For game-login history, both read flags are enabled, but the fixture lacks
accepted Game login ownership and baseline authority. This reason applies to
the full-suite fixture too.

## Game-data browser qualification

With the same disposable PostgreSQL administrator environment used by the local
stack, build `oteryn-portal` before starting the dedicated config. Run from
`portal-rs/e2e`.

```sh
(cd .. && cargo build --locked -p oteryn-portal)
export PORTAL_E2E_BINARY=target/debug/oteryn-portal
npx playwright test --config game-data.playwright.config.mjs
```

The setup requires an executable `PORTAL_E2E_BINARY` and accepts an absolute
path or one relative to `portal-rs`. It starts `harness.mjs --game-data`, waits
for readiness, and stops the harness after the run. A runner disconnect also
stops the harness and drops its database. Set `PORTAL_E2E_GAME_DATA_REPORT` to
reuse a harness that is already running.
The existing GitHub Actions browser command uses the same setup and includes
Game-data in its normal project and shard counts. Ordinary local runs of the
default config use the local stack and leave Game-data to the dedicated config.
The default config also discovers the legacy Bazaar, authentication, and mutation matrix specs.

With `PORTAL_E2E_BINARY` pointing to the built binary, run
`node --test harness.test.mjs` to verify disposable database cleanup and
retained diagnostics when a migration stalls or fails, startup is interrupted,
or PostgreSQL refuses database cleanup. The tests also verify that the harness
and Game-data publishers reject PostgreSQL URL destination overrides.

### Qualified Game read pages

Run `npx playwright test --config game-reads.playwright.config.mjs` with the same
prebuilt portal and local PostgreSQL administrator URL. This suite uses the
four locale and viewport projects and opts its disposable Game-data harness
into qualified G-4 serving. It submits the real read forms and imports the
existing query catalogue through `seed query-catalog`. The candidate-gate
suite uses its original configuration.

## Cross-repository harness (Game server + client + portal-rs + PostgreSQL)

One command starts portal-rs for an external E2E harness. It needs Node 22+,
OpenSSL, the repository Rust toolchain and a throwaway **local** PostgreSQL 18.6
administrator URL; everything else is generated per run:

```sh
set +x
export PORTAL_E2E_ADMIN_DATABASE_URL=...   # local PostgreSQL only; never commit or print it
portal-rs/e2e/start.sh --seed-plan portal-rs/e2e/seed-plan.example.json
```

`start.sh` checks the tools, installs the pinned `pg` client from
`package-lock.json` when missing (no browser, no install scripts) and runs
`harness.mjs`, which:

1. reads the test-only settings in [`test.env`](test.env) (flags, authorities,
   ports; no secrets; a variable already set in the calling shell overrides a
   name listed there);
2. creates a fresh `portal_e2e_*` database, builds `oteryn-portal`, copies the
   binary into the output directory and runs `migrate`;
3. generates a throwaway CA, an internal-listener server certificate
   (`localhost`, `127.0.0.1`) and one client certificate per internal Game
   identity, each with a single DNS SAN `<identity>.game.e2e.oteryn.test`, and
   binds each SAN to its own `*_IDENTITY` / `*_IDENTITIES` / `*_SAN` variable
   (no overlap, so the shared identity check keeps every route available);
4. starts `serve` (public listener plus the internal mTLS listener), `worker`
   and `gateway` (with a generated service token for the native admission
   listener), waits until each answers, runs the seed plan if given, and
   prints **one JSON object** on stdout (also saved as `report.json`).

The harness locks its output directory with `flock` for the lifetime of each
run. It replaces the generated files and preserves other entries in that
directory. The default is `portal-rs/e2e/.harness/run`, which git ignores. Set
`PORTAL_E2E_OUT` to use a different directory.

```json
{"status":"ready","database":"portal_e2e_<hex>",
 "baseUrls":{"public":"http://127.0.0.1:18080","internal":"https://127.0.0.1:18543",
             "nativeAdmission":"http://127.0.0.1:18091","gateway":"http://127.0.0.1:18090"},
 "outputDirectory":"...","certificateDirectory":".../certs/clients","caFile":".../certs/ca.pem",
 "internalServerName":"localhost",
 "clients":{"native-evidence":{"san":"native-evidence.game.e2e.oteryn.test",
            "env":"GAME_AUTH_NATIVE_EVIDENCE_MTLS_CLIENT_IDENTITY","cert":"...pem","key":"...key"}, "...": {}},
 "witnessDirectory":"...","logs":{"migrate":"...","serve":"...","worker":"...","gateway":"..."},
 "seed":{"<step name>":{"...":"command output"}},"pending":[{"step":"native-evidence","error":"not_applicable","reason":"..."}],
 "pid":12345}
```

Client identities: `native-evidence`, `runtime-status`, `scope-assignment`,
`bootstrap-intents`, `lcfa`, `character-commands`, `character-services`,
`restore-notice`, `store`, `premium`, `loyalty-snapshot`, `loyalty-stream`,
`coins`, `sanctions`, `security-revocations`, `public-projections`. Runtime
status and scope assignment are bound to the scopes in
`PORTAL_E2E_NATIVE_SCOPES` (JSON array of `"<world UUIDv7>/<channel UUIDv7>"`,
default one `Entry` scope). Ports come from `PORTAL_E2E_HTTP_PORT`,
`PORTAL_E2E_INTERNAL_PORT`, `PORTAL_E2E_ADMISSION_PORT` and
`PORTAL_E2E_GATEWAY_PORT`. `PORTAL_E2E_BINARY` skips the build. A relative
path such as `target/debug/oteryn-portal` is resolved from `portal-rs/`.
The launcher exports the resulting absolute path for Playwright fixture seeding.
`--exit-after-ready` stops after the report. Ctrl-C or SIGTERM stops the
active build, migration, or services before dropping the database
(`PORTAL_E2E_KEEP_DATABASE=1` keeps it). Supply a loopback PostgreSQL URL with an
explicit database path. The launcher rejects query parameters and fragments.
The private CA key, CSRs, server key, gateway token and the full child
environment (with the database URL) stay in `<out>/secrets`, mode 0600.

For the native admission refusal check, use a player-only seed plan. Set
`PORTAL_E2E_ADMIN_DATABASE_URL` as above, then run from the repository root:

```sh
seed_plan=$(mktemp)
node --input-type=module -e '
  import { randomBytes } from "node:crypto";
  import { writeFileSync } from "node:fs";
  writeFileSync(process.argv[1], JSON.stringify({ steps: [{
    name: "player", entity: "account",
    args: { email: "native-refusal@example.invalid",
      password: "Local!" + randomBytes(24).toString("hex"), locale: "en" },
  }] }), { mode: 0o600 });
' "$seed_plan"
portal-rs/e2e/start.sh --seed-plan "$seed_plan"
```

Leave the harness running. In another terminal, pass the path to the report
under its `outputDirectory` to the check:

```sh
node portal-rs/e2e/native-admission-refusals.mjs /path/to/report.json
```

The check uses the disposable database and the harness-generated credentials.
After stopping the harness, remove the temporary seed plan.

### Seed commands

`oteryn-portal seed <entity> '<json object>'` runs only with
`OTERYN_ENV=testing` and `OTERYN_DATABASE_URL`, prints one JSON object on
stdout and exits 0 (done), 2 (`bad_input` / `conflict`), 3 (`not_applicable`) or 1 (`unavailable`). Every command is an idempotent
ensure: the same input gives the same output and no new row; other input for
an existing key is a `conflict` unless the entity supports updates. A seed plan
is `{"steps":[{"name","entity","args"}]}`;
`"${name.field}"` in later arguments is replaced by that step's output.

| entity | arguments | output |
|---|---|---|
| `account` | `email` (`*@example.invalid`), `password` (hashed with the portal's Argon2id), optional `accountId` (UUIDv7, generated otherwise), `locale` | `accountId`, `email`, `status` (`active`, e-mail verified), `nativeSecurityGeneration` (1) |
| `world` | `worldId` (UUIDv7), `name`, `region` (default `local`); `slug`, `host`, `port` are accepted but not stored | `worldId`, `name`, `region`, `notStored` |
| `oauth-native-client` | optional `clientId` (default `019a0000-0000-7000-8000-0000000c11e7`) | `clientId`, `enabled`, `firstParty`, `publicClient`, `nativeTicket` |
| `signing-trust` | `purpose`, `keyId`, `publicKeyHex` (Ed25519, 64 hex); `issuer`/`profile` default to the fresh-admission scope, or `urn:oteryn:platform:game-recovery` with purpose `existing_actor_recovery` | `issuer`, `profile`, `purpose`, `keyId`, `publicKey` (base64url), `issuerRevision` |
| `bootstrap-intent` | `accountId`, `operationId`, `targetWorldId`, `requestedName`, `requestedSex` (`Female`/`Male`), `requestedVocation` (`Knight`/`Paladin`/`Sorcerer`/`Druid`/`Monk`), `profileRevision`, `rulesetRevision`, `contentRevision`, `starterTemplateRevision`, optional `ttlSeconds` (1..=300, default 300) | `operationId`, `issuerDecisionId`, `sourceRevision`, `accountId`, `targetWorldId`, `issuedAtSource`, `expiresAtSource`, `intentSha256` |
| `character-service-order` | `accountId`, `characterId`, `requestId` (UUIDv7), `action` (`schedule`, `cancel` with `deletionOperationId`, or `rename` with `name` and `acceptedPrice` as a decimal string). `confirmedName` and `characterRevision` (decimal string) bind the owner-confirmed name and revision, as the browser does. Requires the disposable outbox database and published Game ownership and service state. | `operationId` for a historical order that the Game exchange can drain while browser admission is closed |
| `channel` | `worldId` (a seeded world), `channelId` (UUIDv7, not the world id) | the channel's record: `worldId`, `channelId`, route fields (`null` until a `route`), `nativeLoginEnabled` (`false`) |
| `channel-directory` | `worldId` and `channelId` as for `channel`, `name` (1–96 bytes), `pvpType` (`OPTIONAL_PVP` or `OPEN_PVP`), `region` (1–32 bytes). Name and region must be free of control characters. | `worldId`, `channelId`, `name`, `pvpType`, `region`, tagged `channelDirectory`. Replaces display metadata or withdraws the channel when all three metadata fields are explicitly `null`. |
| `route` | `worldId`, `channelId`, `host` (IP literal or DNS name), `port` (1..=65535), `tlsServerName` (DNS name), `version` (positive), optional `nativeLoginEnabled` (default `true`) | `worldId`, `channelId`, `host`, `port`, `tlsServerName`, `version`, `routeRevision` (computed, gateway contract §7.3), `nativeLoginEnabled`; a higher `version` rotates the record, the same version with other values or a lower one is a `conflict` |
| `native-evidence` | - | `not_applicable`: evidence is observed live; the first observation bootstraps the retained witness |
| `signing-custody` | `directory` (absolute; created mode 0700 when absent, its parent must exist; an existing one must be owner-only), optional `purpose` (default and required match: `GAME_AUTH_NATIVE_EVIDENCE_FRESH_KEY_PURPOSE`), optional `keyId` (`[A-Za-z0-9._-]{1,64}`, generated `fresh-<hex>` otherwise) | `issuer`, `profile`, `purpose`, `keyId`, `publicKey` (base64url), `state` (`active`), `custodyFile`, `wrappingKeyFile`, `witnessDirectory` and `env` (the four issuer variables below); also runs with `OTERYN_ENV=preprod` |
| `store-catalog` | `file` (a regular file of at most 16 MiB; a FIFO or device is refused): either a store price list, `store-price-list-v1` (compact canonical JSON without a trailing newline; the revision is SHA-256 of the file bytes), or Game's runtime catalogue, `OTERYN_STORE_RUNTIME_CATALOGUE/v1` (the revision is SHA-256 of the whole document re-serialized with every object's members sorted, Game's D2(b) digest, so it can differ from the file's checksum) | `catalogRevision`, `offers` (for a price list every offer it lists, `purchasable: false` ones included; for a runtime catalogue its enabled offers), `active` (`true`); imports, then activates the revision through the store catalogue, audited as `store.catalog.imported` / `store.catalog.activated`; the two steps commit separately, so a run that fails at activation can leave the revision imported but inactive (as `catalog import` without `catalog activate` does), and a rerun activates it. Each run makes its file's revision the active one |
| `coin-credit` | exactly one of `accountId` / `email` (any value-eligible account in the testing database; `email` at most 254 characters, trimmed), `amount` (integer 1..=1000000000), `operationId` (UUIDv7, the ledger operation key) | `accountId`, `operationId`, `amount`; one `staff_grant` wallet operation audited as `seed.wallet.credited`; the same `operationId` with other input is a `conflict` |
| `loyalty` | exactly one of `accountId` / `email` (any account in the testing database; `email` as for `coin-credit`), `premiumDays` (1..=366) | `accountId`, `premiumDays`, `entitlementId`, `effectiveFrom`, `effectiveUntil`; one Premium GRANT that ended now, so its `premiumDays` consumed days count at once; the loyalty stream publishes them on a later tail poll (each tail poll covers the next batch of 64 accounts, a continuation reads only its frozen window), so a consumer keeps polling until the account appears; an account with other Premium history is a `conflict` |

The three commerce entities write their audit rows under the fixed seed actor
`019a0000-0000-7000-8000-000000005eed`, which is not an account and holds no
role: the `account` entity refuses that id, and each commerce entity is a
`conflict` while an account holds it. Game's node-boot commerce rows (Store purchase, coin transfer quote,
loyalty) also need the Game-facing routes on: start the harness with
`--game-commerce`, which adds `PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED`,
`PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS` (`["ITEM","PREMIUM_TIME"]`),
`OTERYN_PREMIUM_ENABLED`, `PORTAL_COIN_TRANSFERS_ENABLED` and
`PORTAL_COIN_MARKET_ENABLED` (all `true` except the unit kinds) to the
`test.env` set; `--game-commerce` exits with status 2 before creating a
database unless `OTERYN_ENV` is `testing`. Seed the catalogue with the same price list Game quotes, so the
active revision matches Game's.

`signing-trust` writes the retained witness in
`GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY`, so run it with the harness
environment (`<out>/secrets/env.json`). A bootstrap intent expires
`ttlSeconds` after issue, as the read contract bounds it.

### Staff Console harness

Run `harness.mjs --staff-console` for a disposable Staff Console fixture. It
requires both `OTERYN_ENV` and `APP_ENV` to be `testing` and uses an exclusive
`flock` on its output directory through teardown. Attach Playwright with
`PORTAL_E2E_ADMIN_AGENT_DIRECTORY` or let the worker start its own harness.
The latter keeps the ports reserved through migration and retries a startup
bind conflict only after cleanup. Closing the worker's lifetime pipe stops the
harness. It verifies process-group shutdown with `ps` and preserves diagnostics
if cleanup fails.

The staff fixture uses canonical `portal_e2e_` database names. Its connections
pin `localhost` to `127.0.0.1` for TCP and retain `localhost` for TLS verification.
Use `[::1]` for an IPv6-only server. Browser seed commands and each staff
seed-plan step have a 30-second deadline. The full staff seed-plan results are in
`<out>/secrets/seed-results.json` (mode 0600). The ready report shows only a
private-result marker for MFA, signing custody, and steps that reference them.
Run the fast guards with `node --test harness.test.mjs`.
Run `node --test cli/staff-harness.test.mjs` against the local administrator
URL to exercise a real port collision and a blocked seed command.

### Signing custody for admission grants

T19c grant issuance (`PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED=true`, testing or
preprod only) signs with a key from encrypted custody that the issuer only
opens, never creates. `seed signing-custody` creates it through the
`oteryn_gameauth::keys` APIs (gateway contract §9):

- `<directory>/admission-wrapping.key`: 32 random bytes, mode 0600;
- `<directory>/admission-custody.bin`: the AES-256-GCM custody snapshot
  (`keys::EncryptedFileStorage`) holding one **Active** Ed25519 key;
- that public key published in the fresh-admission trust scope
  (`urn:oteryn:platform:game-admission`, `oteryn-pre-admission-v1`, the
  purpose) with its retained witness in `GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY`,
  or `<directory>/witness` when that variable is unset. Game reads this trust
  over `ReadFreshSigningTrustV1` on the internal listener; it needs no file.

The key is activated only after the §9 overlap at the largest clock
uncertainty (5 s), so the command waits about 11 seconds on a fresh run. A
rerun reuses the Active key and prints the same object; it never rotates, a
different `keyId` is a `conflict`, and so is custody whose wrapping key is
missing. Output carries paths, the key id and the public key only; the private
seed and the wrapping key never leave the files.

```sh
set +x
# With OTERYN_DATABASE_URL, OTERYN_ENV and the witness/purpose variables of the
# portal that will issue grants (for the harness: <out>/secrets/env.json).
oteryn-portal seed signing-custody '{"directory":"/abs/private/custody"}'
export PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED=true
export PORTAL_NATIVE_ADMISSION_KEY_CUSTODY_FILE=/abs/private/custody/admission-custody.bin
export PORTAL_NATIVE_ADMISSION_KEY_WRAPPING_KEY_FILE=/abs/private/custody/admission-wrapping.key
# GAME_AUTH_NATIVE_EVIDENCE_FRESH_KEY_PURPOSE and ..._HIGH_WATER_DIRECTORY as printed in "env".
oteryn-portal serve
```

`serve` loads custody once at startup and then holds its lock: create custody
**before** `serve` starts (a rerun while it runs answers `unavailable`).
`harness.mjs` runs a seed plan only after the services are up, and forwards
only `test.env` names, so a seed-plan step alone does not enable issuance. A
caller such as Game's GPE2E-2 exec launcher runs the command and exports the
grant flag and the two custody paths before it execs `serve`; the purpose
(`fresh_admission`) and witness directory already come from the harness
environment. The fresh scope trusts at most two keys: Game's own
`signing-trust` key plus this one fit; a third is a `conflict`.

## Native world source and expected refusals

`local.mjs` generates the CATALOG_EXPORT_V1 negative export in scratch using the
exact reference producer from Game
`d34807f5bd234ee8318e57ba454ba39be0df113d`, with its byte sidecar and explicit
provenance fence. The fixture's internal source revision is `a2a5da955dd8f580c9e768c8ac6a741db388cb22`;
that is distinct from the producer evidence pin. See
[`SOURCE.md`](../crates/world/tests/fixtures/catalog-669d5af5/SOURCE.md).
No generated artifact or sidecar is committed. Use `PORTAL_E2E_CATALOG_FILE`
for another local export, supply `OTERYN_WORLD_CATALOG_SHA256` independently,
and set the five
`OTERYN_WORLD_CATALOG_*` provenance values explicitly to qualify a different
candidate. The runtime never fetches, reads raw Game layout, seeds world rows,
activates a candidate or grants visibility. `PORTAL_E2E_GAME_DIR` is superseded by
the offline export contract and is not consumed. Today uses a fixed UUIDv7 in the
harness; no `world_daily` producer is fabricated.

Run the focused browser qualification in all four locale/viewport projects.
A standalone public sweep also needs the existing synthetic registration fixture
normally prepared by earlier identity/account specs. Use its existing helper on
the disposable database; this does not create a world catalogue or Today snapshot:

```sh
node --input-type=module -e 'import fs from "node:fs"; import {seedPasswordRange} from "./helpers.mjs"; Object.assign(process.env,JSON.parse(fs.readFileSync(process.argv[1],"utf8"))); await seedPasswordRange('signup');' /absolute/scratch/env.json
node run.mjs /absolute/scratch/env.json test specs/world-read.spec.mjs specs/public.spec.mjs
```

Expected native results are deliberate fail-closed, not successful data reads:

| Pages | Expected | Exact blocker/evidence |
| --- | --- | --- |
| `/{pl,en}/wiki`, `/wiki/search`, entity lists | 503 + no-store + shared shell | All eight export capabilities are `unsupported/unknown`, with no entities: [input fixture](../crates/world/tests/fixtures/catalog-669d5af5/unsupported-native-input.json#L9). Merged Game `main` explicitly refuses promotion of native capability payloads: [contract notes:54–78](https://github.com/Oteryn/Oteryn-Game/blob/669d5af5261a60d347167b7c880a4498aebe72ed/docs/reference/CATALOG-CONTRACT-NOTES.md#L54). There are no approved catalogue names/stats/relations to render. |
| `/{lang}/atlas` | 503 + no-store + shared shell | Needs a **Game-side atlas export**. At Game `d34807f5`, [`content/world/assets/catalog.json:1`](https://github.com/Oteryn/Oteryn-Game/blob/d34807f5bd234ee8318e57ba454ba39be0df113d/content/world/assets/catalog.json#L1) contains `assets:[]`; CATALOG_EXPORT_V1 has no map capability. No terrain/B3 substitute is rendered. |
| `/{lang}/atlas/delivery` | 503 + no-store + shared shell | Item/creature/loot/quest capabilities remain unsupported; no public active catalogue or accepted payloads. |
| `/{lang}/today/data`, `/today/widget` | 503 + no-store (JSON / HTML fragment) | G-12 is [PROPOSED, changes needed](../../docs/contracts/OTERYN_V2_WORLD_DAILY_FAMILY_CONTRACT_PROPOSAL.md#L1), with no accepted Game producer. No ingest evidence or supported catalogue names are invented. |
| `/{lang}/stats/world` without query | 200 + no-store + shared shell when registered worlds exist | Real registry picker; empty/unavailable registry still returns 503. |
| `/{lang}/stats/world?world=…&start=…&end=…` | 503 + no-store | Existing privacy/visibility policy is unavailable; the picker grants no metrics access. |

G-2 is resolved at Game `main` `669d5af5261a60d347167b7c880a4498aebe72ed`
(merged #3025): hidden identities never enter the export; an explicit `visibility` member
must be the string `public`. Independent admin approval remains required. The
For an intentional transport failure probe, set
`PORTAL_E2E_CATALOG_EXPECT_UNAVAILABLE=1` alongside the URL; a healthy URL serving
the pinned negative artifact still creates one inactive candidate. The
harness enables the real publication switch, but the lane's unsupported negative
fixture still cannot publish any category. `/wiki/areas` awaits the scheduled
additive `area` export category. Deaths, online, stats/guilds and wiki/places are
outside this task and retain their existing behavior.

Atlas flag aliases are centralized: `OTERYN_ATLAS_DELIVERY_ENABLED=true` aliases
`PORTAL_ATLAS_DELIVERY_ENABLED=1`; `OTERYN_WORLD_ENABLED=true` aliases
`PORTAL_WORLD_ENABLED=1`. If both aliases are supplied, **both must enable** the
gate; false, invalid or conflicting values refuse. Viewer enablement still needs
`OTERYN_ATLAS_ENABLED=true` and `OTERYN_ATLAS_DIRECTORY`.

The focused paid top-up flow is `test specs/wallet-topup.spec.mjs`. The local
launcher configures a synthetic 1,234-coin / 250 PLN-minor-unit package and an
ephemeral test-provider HMAC key. Only `OTERYN_ENV=testing` plus
`OTERYN_SHOP_TEST_PAYMENTS_ENABLED=true` plus that explicit key registers
`/__test/payments/webhook`. It verifies the signature before parsing, and the
payments switch must permit processing. Production has no such route. The spec
creates the checkout through the CSRF-protected browser form, sends the signed
test webhook, waits for the real worker and reads the credited browser balance;
webhook and outbox replays must leave exactly one classified credit.

## Daily puzzle publication

Use the disposable browser launcher for its TLS SMTP sink. The spec starts a
separate app and fresh PostgreSQL database through `harness.mjs` for each
project, then runs the real `admin-cli`. The harness drops each project's
database at teardown.

```sh
# From portal-rs/e2e with PORTAL_E2E_ADMIN_DATABASE_URL already set to local PostgreSQL.
node local.mjs
```

Run the spec from a second shell in `portal-rs/e2e` with the generated environment
and the same local `PORTAL_E2E_ADMIN_DATABASE_URL`.

```sh
node run.mjs /absolute/scratch/env.json test specs/puzzles.spec.mjs
```

## Full shared-template matrix

The original flow specs remain. `inventory.py` scans module route declarations,
expands locale/prefix aliases and records module-owned navigation in startup order.
`inventory.json` retains sources, flags and methods. `route-expectations.json`
records the explicit method, actor, status and refusal reason for each executed
probe. The matrix also reads the current player-journal, Atlas, Bazaar
moderation, Wiki and world registrations from source. Those routes require an
explicit probe for every registered method in the local profile.
`navigation.spec.mjs` checks every registered destination, exact group links and labels, the current
section and keyboard and touch activation. The summary verifies the actor,
method, status and profile from the executed probes in every project.
Route expectations with a `spec` and `case` require that owning journey to
pass once per project and attach matching `journey-route-responses` from the
ledger recorder. For redirects, an expected destination distinguishes responses
with the same status. The attachment contains route patterns and role names
without request URLs, headers or form values.
The local profile probes reminder routes for 404 because it supplies no Web Push
transport. `content.spec.mjs` additionally publishes bilingual news,
events and Wiki articles and exercises media upload/read/delete. `oauth.spec.mjs`
proves the browser consent/PKCE/refresh path. Staff storage states stay in the
private per-run auth directory and are created by the existing admin flow.

Every full HTML destination receives the same framed shell, single h1, working
skip link, focus, overflow, local-link, form-CSRF and serious/critical axe checks.
Fragments, images, CSS and native API envelopes retain their protocol assertions;
they are not treated as standalone HTML pages. Expected HTTP failures in negative
flows are recorded separately. Script errors, unexpected console errors and
server errors other than explicitly qualified 503 refusals fail the suite.

After adding or changing a router, from `portal-rs/`:

```sh
python3 e2e/inventory.py
```

Review its provisional inventory and update the explicit route expectations.
Commit the source, inventory and expectations, and start Playwright from a
clean checkout so its JSON report records the tested revision and inventory.
Run the complete existing `node run.mjs ... test` command in all four projects.
Do not select one project for acceptance. After that run, from `portal-rs/e2e/`:

```sh
node summarize.mjs
```

Run the summarizer on the captured revision with the same inventory and a
clean `portal-rs` source tree. It verifies the capture metadata before writing
`qualification.json` and `COVERAGE.md`. If the metadata is missing or invalid,
rerun Playwright. The summary fails if any route or registry section lacks a
passing case in any project, any case was skipped or interrupted, any test
failed, or any retry occurred. `REPORT.md` records Rust acceptance and the
concrete source fixes. The source check and digest exclude `REPORT.md`,
`qualification.json` and `COVERAGE.md` so that a subsequent evidence-only commit
can refer to the tested source candidate.

### Console alerts and staff RBAC

With the local PostgreSQL administrator URL set as above, start the existing
harness from the repository root. The loopback HTTPS proxy lets Chromium use
the configured WebAuthn origin and preserves the configured staff host. This
mode also starts the existing authenticated local SMTP sink on ports 465 and
587 for the identity worker.

```sh
PORTAL_E2E_BROWSER_HTTPS_PORT=18443 \
OTERYN_PUBLIC_ORIGIN=https://localhost:18443 OTERYN_ADMIN_HOST=localhost:18443 \
OTERYN_ACCOUNT_LOGIN=true OTERYN_ACCOUNT_MFA=true OTERYN_ACCOUNT_PASSKEYS=true \
OTERYN_ADMIN_PANEL=true OTERYN_ADMIN_CONSOLE=true OTERYN_REPORTS_ENABLED=true \
OTERYN_ADMIN_ANALYTICS_PRESENT=true OTERYN_ADMIN_ANALYTICS_AUTHORITY=e2e-local \
OTERYN_ADMIN_ANALYTICS_PRIVACY=e2e-local portal-rs/e2e/start.sh
```

In a second shell, run the spec across all four projects.

```sh
cd portal-rs/e2e
CHROMIUM_PATH=/usr/bin/chromium node run.mjs .harness/run/secrets/env.json \
  test specs/console-alerts-rbac.spec.mjs
```

The spec creates disposable accounts through the seed CLI and signs in through
the browser, using recovery codes for staff MFA. The GM checks cover Platform
authorization and offline Game states. The alarm fixture is a Platform audit
row, and the harness supplies no Game producer for these checks.

For the cross-host dashboard return spec, use the same harness options with
`OTERYN_ADMIN_HOST=127.0.0.1:18443` and keep the public origin on
`https://localhost:18443`. From `portal-rs/e2e` run:

```sh
node run.mjs .harness/run/secrets/env.json test --config staff-host/playwright.config.mjs
```

To cover an explicit default staff HTTPS port, run the same spec with the
harness configured for `PORTAL_E2E_BROWSER_HTTPS_PORT=443`,
`OTERYN_PUBLIC_ORIGIN=https://localhost`, and `OTERYN_ADMIN_HOST=127.0.0.1:443`.
The loopback proxy needs permission to bind TCP port 443 in this mode.

## Collection journal evidence

Run both collection profiles with a locally built portal binary and the same
disposable PostgreSQL administrator URL as the cross-repository harness.

```sh
export PORTAL_E2E_BINARY=/absolute/path/to/oteryn-portal
node collection/run.mjs
node collection/run.mjs --read-disabled
```

Each invocation creates its own disposable database and uses the seed CLI for
the browser accounts. Only the collection runner enables journal ingest. Both
profiles publish the character portfolio, inventory snapshot and bestiary
watermark over the private mTLS listener, and check refusal for a bestiary record
that requires the candidate catalogue mapping. The first profile checks four
localized browser projects for unknown and then known owner-only timestamps.
The second leaves the read flag unset and checks all four projects with evidence
already published.

## GM player console through the Admin Agent

Start the existing harness on loopback with the disposable PostgreSQL
administrator URL already set. The agent mode generates its own certificates
and signing keys and starts an HTTPS proxy for the staff host.

```sh
portal-rs/e2e/start.sh --staff-console
```

From `portal-rs/e2e`, run the four locale/viewport projects against that run.

```sh
PORTAL_E2E_ADMIN_AGENT_DIRECTORY=.harness/run npm test -- gm-player-console.spec.mjs
```

The spec uses the seed CLI for accounts and MFA, uses the browser RBAC workflow
to grant roles, and polls the real `/internal/v1/admin-control/channel` with a
verified client certificate. It verifies the Platform request signature and
sends signed results on `/internal/v1/admin-control/results`. The spec covers
player search, character detail, inventory, and sanctions. It publishes LCFA
snapshots over mTLS to verify account-scoped sanctions for a suspended owner,
conflicting ownership during a transfer, and a signed result naming the wrong
account. It also checks successful retry and its admission audit, plus refusal
after the GM loses sanction-read permission. Staff writes remain disabled.
Stop the harness with Ctrl-C to drop its disposable database.
