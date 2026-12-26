# portal-rs

The Oteryn portal in Rust. The design and the task list are in `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md`.

This is the only platform. The earlier Laravel app, the Go gateway and the legacy import tool were removed on owner decision 2026-11-11: there is no cutover and no data migration, and the portal starts with an empty database. The last commit containing that tree is `2d45732c` (`legacy/`). Two reference checks keep what they needed from it: `crates/web/tests/ratelimit.rs` inlines the earlier portal's rate limits, and `crates/gateway/tests/fixtures/go_vectors.jsonl` keeps the captured Go vectors (`crates/gateway/tests/capture_go_vectors.py` regenerates them from that commit).

## Commands

```
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
OTERYN_DATABASE_URL=postgres://... cargo run -p oteryn-portal -- migrate
OTERYN_DATABASE_URL=postgres://... cargo run -p oteryn-portal -- serve
OTERYN_DATABASE_URL=postgres://... cargo run -p oteryn-portal -- bootstrap-intent issue --actor <staff-uuidv7> --input request.json  # operator issuer, audited, see the producer contract
```

`OTERYN_DATABASE_MAX_CONNECTIONS` (optional, a whole number from 2 to 256, default
16) limits the main connection pool of one `serve`, `worker`, `migrate` or legal page
process. Any other value stops the start. The limit is per process: PostgreSQL's
`max_connections` must cover the sum over all processes on the same server, each
`worker`'s 2 extra connections for job leases, the operator commands, and backup or
psql sessions. During a deployment the old and the new processes run together, so
count both. The other commands also refuse a bad value, but each keeps
its own pool of up to 16. The `gateway` role has no database pool.

`serve` can open connections beyond that limit, so count them in `max_connections`:
up to 4 in the two lazy fence pools (2 each) of the public deaths and online pages
(`crates/community/src/deaths/web.rs`, `crates/community/src/online.rs`), and
long-lived sessions for the email-change presence (when email change is on) and the
native Store catalogue pin (once a native Store request needs it).

A pooled connection used within the last 5 seconds is not tested again before reuse.
After a database restart the first requests can therefore answer 503 once per
connection; a sign-in refused this way does not use up the attempts for its email and
address together, but still counts toward the higher per-email and per-address limits.
A password sign-in stores its session, its record and its used destination in one
transaction, which is repeated once on a live connection. After a passkey sign-in only the
read of its stored destination is repeated; if just the answer was lost, the browser goes
to the next stored destination or the start page. MFA codes, recovery keys and email
changes test one connection after the attempt is counted, for the first read of the proof.
Later reads of the same request use an ordinary pooled connection and can still answer
503. A repeat waits at most 3 seconds for the database. The worker tests every connection.

Three kinds of commit do not wait for the disk: checks that only lock rows, the last-seen
stamp of a session, and the returned attempt of a correct password. After a crash of the
database server a session can therefore end its idle time slightly earlier, and a correct
password can stay counted until its window ends. Set this only per transaction, as
`begin_lock_only` in `crates/db/src/transaction.rs` does, never for a connection or role.

`OTERYN_TEST_SERVER_NOTICE` (optional, `true` or `false`, absent means off; any other
value stops the start). With `true`, every response of the public and native listeners
carries `X-Robots-Tag: noindex`, and every HTML document starts with a strip that says
it is a test server, in Polish or English. `true` with `OTERYN_ENV=production` stops the
start. The internal mTLS listener and the `gateway` role are not changed.

`OTERYN_NATIVE_TLS_MAX_CONNECTIONS` (optional, a whole number from 1 to 4096, default
64) limits the open connections of the direct TLS listener for remembered devices. An
empty value means the default; any other value stops `serve`. A connection over the limit
is closed before the TLS handshake and counted in `/metrics` as
`portal_native_tls_connections_refused_total`. Before turning on
`OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED`, raise the limit to 512: in a test with 500
logins at once, 382 succeeded with 64 and all 500 with 512. Every connection uses a file
descriptor, so keep the process limit well above this number.

`OTERYN_NATIVE_TLS_HOST` (optional, one lower-case host name) gives that listener its own
public name. It is required before the listener is reachable from outside the host. The
listener then answers only this name (421 otherwise), serves only the machine paths of
native clients (`/oauth/token`, `/api/v1/*`, `/v1/client/directory`,
`/v1/client/channel-probes`, `/updates/*`, `/healthz`) and redirects every other `GET`
to the same path on `OTERYN_PUBLIC_ORIGIN`, so a client can use one platform address and
still sign in on the website. Internal, metrics and release paths answer 404. The name
must differ from the website and staff hosts, and the website origin must be `https`. Coin orders
read there link the hosted checkout under this name.

After migrating, use an existing active account with a verified email,
confirmed TOTP MFA, and no pending closure. Run first-administrator bootstrap
from the operator console with the portal's database configuration.

```sh
OTERYN_ADMIN_PANEL=true cargo run -p oteryn-portal -- first-admin --email '<account email>'
```

Bootstrap grants `platform_admin` and records a system audit event in the same
transaction. An existing staff role assignment or a recorded bootstrap closes
the command. After a successful grant, sign in again with MFA.

To establish the initial pair of role managers, enable
`OTERYN_ADMIN_PRIVILEGED_GRANTS` on the portal. The first administrator signs in
with MFA, requests the built-in `security_admin` role for a different account
in `/admin/roles`, and gives the request ID to a separate operator. The operator
verifies the intended recipient's account ID independently before approving
the request from the console with the portal's database configuration.

```sh
OTERYN_ADMIN_PANEL=true OTERYN_ADMIN_PRIVILEGED_GRANTS=true \
  cargo run -p oteryn-portal -- first-admin --approve-grant '<request ID>' --target '<account ID>'
```

The request must still be pending and unexpired. Both accounts must be active
and verified, with confirmed TOTP and no pending closure. This approval is
available once, while the bootstrap administrator is the sole role manager.
The second manager signs in again with MFA. Subsequent privileged grants use
the independent approval workflow in the role panel.

When `OTERYN_ADMIN_PANEL=true`, the dedicated `OTERYN_ADMIN_HOST` (for example
`staff.example.test`) redirects browser home requests to `/admin` with HTTP 303.
Public content on that host returns 404. The console, existing localized admin
routes and static assets remain available. The identity feature flags still
control sign-in, sign-out, MFA and recovery. Password reset email links use
the configured public origin.

Staff sign in with a password and MFA on the dedicated host. The sign-in flow
returns to `/admin` by default and preserves same-host `/admin` and `/console`
destinations through MFA, including their English and Polish URL prefixes. The
public host continues to serve the player portal.
Daily puzzle operators use the [publication CLI and JSON format](crates/minigames/src/puzzles/README.md#publish-a-utc-day).

## Display-name cutover on an existing database

Use the portal's `migrate` command for the upgrade. Drain the legacy profile
and staff name writers before starting and resume name edits with the upgraded
binary after migration succeeds. The migrator locks the accounts table to
capture the legacy values and freezes both name fields until the cutover
commits. Account closure can still erase names during this period.

If migration reports `display-name reconciliation required`, review the
pending rows using the migration database role:

```sql
SELECT account_id, account_name, profile_name
FROM account_display_name_reconciliation
WHERE choice IS NULL;
```

Set `choice` to `account` or `profile` for each reviewed account using verified
edit order or a confirmed name. An empty value can be an explicit clear. The
legacy audit timestamps record transaction start and cannot resolve competing
edits. Rerun `migrate` after resolving the pending rows. It discards the
temporary reconciliation table when the cutover commits. For databases that
already ran `20261202102900`, recovery of overwritten values depends on a
pre-upgrade backup or other independent evidence.

## Native login protocol 3 and recovery (contract §19, testing only)

Gateway login contract §19 (N4P-4) runs only behind these default-off flags. Protocol 3 needs `OTERYN_ENV` `testing` or `preprod`; recovery handles also need `OTERYN_ENV=testing` (owner decision U21). Production stays refused.

| Flag | Where | Default | Effect |
|---|---|---|---|
| `GATEWAY_NATIVE_PROTOCOL3_ENABLED` | gateway | `false` | `protocol_version: 3` on `POST /v1/login`, and `POST /v1/recover` and `POST /v1/recover/revoke` relayed to the issuer (§19.4, §19.7; recovery also needs the issuer's `PORTAL_NATIVE_RECOVERY_ENABLED`). Needs `GATEWAY_NATIVE_LOGIN_ENABLED`, without which the recovery routes are `404`. Off: protocol 3 is `NATIVE_LOGIN_UNSUPPORTED_VERSION`. |
| `PORTAL_NATIVE_PROTOCOL3_ENABLED` | issuer | `false` | Protocol 3 on `native-admissions`: per-channel candidates (`game_channels.channel_key`), selection, the channel refusal and Decision M1. Every committed fresh attempt advances the account's play generation, whether this is on or off. |
| `PORTAL_NATIVE_RECOVERY_ENABLED` | issuer | `false` | Issues a recovery handle in protocol 3 login responses; otherwise `"recovery": null`. Also serves §19.4 `native-recoveries` (testing only). With binding on, every request and retry needs a `device_proof` from the handle's live device family. §19.7 `native-recoveries/revoke` answers whenever protocol 3 is on. |
| `PORTAL_NATIVE_RECOVERY_HANDLE_LIFETIME_SECONDS` | issuer | `43200` | Handle lifetime H, 3600..=43200. Any other value refuses protocol 3 issuance. |
| `PORTAL_NATIVE_RECOVERY_KEY_CUSTODY_FILE` | issuer | unset | §19.5 encrypted recovery key custody, distinct from the admission custody; trusted in the `existing_actor_recovery` scope. Unset or unreadable leaves recovery unavailable. |
| `PORTAL_NATIVE_RECOVERY_KEY_WRAPPING_KEY_FILE` | issuer | unset | 32-byte owner-only wrapping key of the recovery custody, distinct from the admission one. |
| `PORTAL_NATIVE_RECOVERY_REQUIRE_DEVICE_BINDING` | issuer | `true` | §19.15 binding. `false` is accepted only in `testing`; with binding on, a ticket without a live keyed device family gets `"recovery": null`. With binding on and `OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED` not `true`, protocol 3 logins still succeed with `"recovery": null` and no handle, and `native-recoveries` refuses as for an unknown handle. |
| `GAME_AUTH_NATIVE_RECOVERY_LOCATOR_IDENTITIES` | issuer | unset | §19.6.3 `POST /internal/v1/game-auth/native-recovery-locators` on the internal mTLS surface: a JSON object `{"<SAN>":["<world_id>/<channel_id>",...]}`, its SANs distinct from the runtime-status and evidence identities. Served only with `PORTAL_NATIVE_PROTOCOL3_ENABLED` and `PORTAL_NATIVE_RECOVERY_ENABLED` in `testing` or `preprod`. |
| `PORTAL_NATIVE_RECOVERY_LOCATOR_IDENTITIES` | issuer | unset | §19.6.3 rule 1: a JSON object `{"<locator SAN>":"<node_identity>",...}` mapping each locator certificate to the `node_identity` its scope assignments name, strictly one to one. Parsed only when the locator route is enabled. A duplicate SAN or `node_identity`, or anything but that flat object, refuses the internal route configuration. A locator SAN without an entry gets `401`; a report is accepted only when the mapped `node_identity` equals the assignment's. |

## Rules for every task

- One task changes one module crate (`crates/<module>`), plus its own migration file, templates under `templates/<module>/` and one line where its router is merged in `crates/web`.
- Migrations are additive: `migrations/<UTC timestamp>_<module>_<what>.sql`. Never edit a merged migration.
- No `unsafe`, `unwrap`, `expect` or `panic` outside tests. Errors are typed with `thiserror`.
- Every mutation is authorized server-side. Browser mutations need CSRF. Money uses a transaction with a row lock and an idempotency key.
- Game-facing `/internal/v1` routes keep the existing contracts byte for byte; tests read fixtures from `docs/contracts/fixtures/`.
- Features that touch the game or money are off by default behind a flag.
- Never commit secrets. Configuration comes from `OTERYN_*` environment variables.

Support issuance of MUTE and JAIL requires `OTERYN_ADMIN_PANEL`,
`PORTAL_GAME_ENFORCEMENT_ENABLED` and a current LCFA character projection. Configure
the allowed profiles as a JSON list in `PORTAL_GAME_ENFORCEMENT_PROFILES` and set
`PORTAL_GAME_ENFORCEMENT_POLICY_REVISION` to the positive revision of the current
Platform moderation policy. Staff confirm their password on the staff host before
submitting. Issuance commits the decision, audit, Game command and player notice together.

## Game journal flags (T72)

All default to off; `bin/oteryn-portal` mounts the ingest only on a qualified internal mTLS listener and keeps refusing it in production.

| flag | effect when `true` |
|---|---|
| `PORTAL_PLAYERDATA_G10_INGEST_ENABLED`, `PORTAL_PLAYERDATA_PROGRESS_INGEST_ENABLED` | G-10 / G-11 ingest admits records through the PostgreSQL ownership fence (`playerdata::authority::DbAuthority`) and the database clock (30 s / 5 s uncertainty bound); a baseline watermark promotes G-11 `game_login` records to the login history. Families also need `PORTAL_PLAYERDATA_JOURNAL_FAMILIES`. |
| `PLAYERDATA_G10_ITEMS_ENABLED`, `PLAYERDATA_G10_HISTORY_ENABLED` | With `PORTAL_PLAYERDATA_G10_SOURCE_AUTHORITY` set, item reads prove the current owner and cut, and still answer 503 until a G-10 baseline is verified and the catalogue mapping is accepted. |
| `OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED` with `OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED` | With `PORTAL_PLAYERDATA_PROGRESS_SOURCE_AUTHORITY` set, login history reads the promoted cut. |

Ownership comes from the character projection and a receipt chain: the committed `CreateCharacter` receipt is the initial cut (an accepted `pd_ownership_baselines` row only where no create receipt exists), and each committed transfer must name the previous owner as its seller. A pending transfer, missing creation evidence or a broken chain answers 503; a wrong owner or a stale cut answers 409. At the transfer cut the character's earlier login sessions are hidden from both accounts (G-11): the seller sees none of them, and the buyer sees only sessions after its cut. A sold character, or one whose ownership cannot be proven, is hidden from the login history; the rest of the page stays readable.

Operators can run `oteryn-portal catalog import <file> --actor <account-uuid>` to import a catalog and print its revision. Run `oteryn-portal catalog activate <catalog_revision> --actor <account-uuid>` to request activation and print its request ID. A different active operator runs `oteryn-portal catalog approve <request-id> --actor <account-uuid>` to activate the exact requested revision and print the revision. Both operators need `store.catalog.activate`, and import requires `store.catalog.import`. A request expires when the active generation changes. Requesting the current revision prints that revision without creating a request.

A native Store v2 listener whose configured capability selects the active revision holds a
PostgreSQL session lock on it. The staff approval panel and the CLI report a conflict
if a listener still holds that lock. To rotate, drain the native listeners for the
current revision, activate the new import, and serve the new revision with its
matching Platform and Game capability. Exact committed decisions remain replayable
under their original capability header after rotation.

Operators can run `oteryn-portal game-route publish --actor <account-uuid> '<json>'` to publish a world, one channel in it and that channel's native route record (gateway contract §7.3) in any environment, for example as a one-off `docker compose run` on the host. The JSON keys are `worldId`, `name`, `region`, `channelId`, `host`, `port`, `tlsServerName`, `version` and `nativeLoginEnabled`. The command is idempotent: an identical rerun changes nothing. Set optional `channelKey` to the exact Registry key before enabling protocol 3 in testing or preprod. Republish an identical legacy route with its existing version and the Registry key to qualify it. Omission preserves a stored key. Replacing a published key directly is a conflict. A higher `version` rotates the route; the same version with other values is a conflict. Each change is audited as `game.route.published`. The active account needs `game.world.admin`.

Publish the Registry key before enabling protocol 3. Add `"channelKey":"antica"` to the publication JSON. Keys are unique per world and match `[a-z0-9][a-z0-9-]{0,63}`. To publish a channel in the ticket-enabled client directory, add `"directory":{"name":"Antica","pvpType":"OPEN_PVP","region":"EU"}`. The alternative PvP type is `OPTIONAL_PVP`. The directory name and region accept 1–96 and 1–32 UTF-8 bytes respectively, without control characters.

Republish an identical route at its current version to add a key or update directory metadata. Omit either property to retain its stored value, or set it to `null` to withdraw it. Metadata changes are audited with the route publication. Registry world names must fit the same 96-byte control-free rule. Before enablement, identify legacy labels with `SELECT id, name FROM world_status WHERE NOT client_directory_world_name_valid(name)` and republish them with corrected names. The directory uses `World <uuid>` for an affected world until its label is corrected.

Both `game-route publish` and `seed route` accept the optional Registry-issued
`channelKey` for protocol 3. Supply it when publishing a channel or when
republishing an unchanged legacy route whose key is unset. Omitting the key
preserves the stored value. The key is unique within the World and cannot be
replaced through route publication.

`oteryn-portal seed signing-custody` provisions grant signing custody in
`OTERYN_ENV=testing` or `OTERYN_ENV=preprod`. All other seed entities require
`OTERYN_ENV=testing`.

`seed <entity> -` reads one JSON object from stdin. The
`account` entity accepts `@staging.invalid` addresses, an optional `verified`
boolean (default true), and an optional built-in `role` on a verified staging
account. The `account-mfa` entity accepts an optional `totpSecret` (20 bytes
encoded as unpadded Base32) and omits enrollment material from its response
when the caller supplies the secret. Existing E2E seed commands also accept
the JSON object on the command line.

`seed channel-directory` sets the client directory display metadata for a
channel in a seeded world. Pass `worldId` and a distinct `channelId` (both
UUIDv7), plus `name` (1–96 bytes), `pvpType` (`OPTIONAL_PVP` or `OPEN_PVP`) and
`region` (1–32 bytes). The name and region must be free of control characters.
Set all three metadata fields explicitly to `null` to withdraw the channel
from the directory. The command returns the five fields with the tag
`"entity": "channelDirectory"`. Identical reruns preserve the directory revision.

Operators can run `oteryn-portal commerce-refunds-reconcile [--dry-run] --actor <account-uuid>` for refunds whose `commerce.refund` outbox job is dead: it returns that same job to pending (same key, so the provider sees the same intent-id refund key) for each unsettled refund whose claim is not live and whose intent the payment ledger does not already show refunded, prints one line per refund and audits each revival as `commerce.refund.reconciled`. `--dry-run` only lists them. The active account needs `admin.access` and `payments.reconcile`.

The same command also lists or revives eligible dead `payments.coin_refund`
jobs for sandbox purchases with an unsettled exact-lot booking. Run the
command with the same sandbox and refund flags as the worker. The original
payload and key stay in place.

For an expired Stripe coin refund, verify with Stripe support that the original
request produced no payout. Look up the dead `payments.coin_refund` outbox row
using the coin purchase order UUID as its `idempotency_key`. Run the command
with the row's `id` and the non-secret support case reference.

```sh
oteryn-portal commerce-refunds-reconcile confirm-unpaid --actor <account-uuid> --job <job-uuid> --evidence <stripe-support-case-reference>
```

This requires `OTERYN_PAYMENTS_ENABLED=true`, `OTERYN_REFUNDS_ENABLED=true`,
qualified Stripe settlement configuration and an active staff account with
`admin.access` and `payments.reconcile`. Staff cannot close their own refunds.
The booking must have a recorded provider attempt at least 24 hours old and no
live delivery lease. The command reads the bound Stripe charge's refund history
and refuses ambiguous, pending or contradictory evidence. It closes the job and
releases any reserved coins in the same transaction as the operator audit.
Repeat the same command to confirm a committed result. If Stripe shows a
terminal attributable refund, the ordinary worker recovery settles it.

G-9 revision 3 uses `PORTAL_PLAYERDATA_G9_INGEST_ENABLED` and
`PORTAL_PLAYERDATA_G9_REPLAY_COMMANDS_ENABLED` (both default false), with
`PORTAL_PLAYERDATA_JOURNAL_SESSIONS_SAN` and
`PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY`. The internal listener restricts both
flags to testing/preproduction and checks their identity against every other
purpose. G-9 and G-10 share the records URL but select separate guarded codecs
by verified peer purpose, before reading the body. G-9 needs an authoritatively
admitted `pd_g9_streams` generation, current receipt-derived ownership and
accepted `pd_g9_catalogue_keys`; requests cannot establish those inputs.
Replay commands use a durable Platform outbox, exact stored intent bytes and
immutable digest-bound receipts. Ingest enables no hunt/drop reads, party
capture, sharing, exports or aggregation. Contradictory projections retain the
first snapshot and a content-free `public_projection_conflicts` fence; neither
retries, epoch raises nor watermarks reconcile that fence.

All production email senders share `OTERYN_SMTP_TLS_MODE` (`starttls`, the default,
or `implicit`) and optional `OTERYN_SMTP_PORT` (default 587 or 465 respectively).
Both modes require certificate validation and SMTP credentials. There is no
plaintext production mode. `TRUSTED_PROXIES` is a comma-separated list of exact IP
addresses, validated once per process; absent/empty trusts no forwarding headers.
Every browser limiter and abuse adapter uses this policy. Invalid entries refuse
startup. Proxies must append/overwrite `X-Forwarded-For` correctly.

The portal defaults to `OTERYN_TRUSTED_PROXY_MODE=forwarded`.
Set it to `cloudflare-tunnel` for a directly connected cloudflared origin and
set `OTERYN_TRUSTED_TUNNEL_PEER` to the connector's exact IP address or source
socket address. Use an address reserved exclusively for the connector, such as
an isolated container IP or loopback on a host where all local processes are
trusted. In this mode a request uses `CF-Connecting-IP` only if its TCP peer
matches and exactly one header contains a single IP address. All other
requests use the socket peer's IP. The portal ignores `X-Forwarded-For` in
tunnel mode.

### Password hashing capacity

All Argon2 work in a portal process (sign-in, registration, password and
recovery changes, staff confirmations) shares one bound. At most
`OTERYN_PASSWORD_HASH_CONCURRENCY` computations run at once. Unset, the bound is
the number of CPUs available to the process, and at least 2. Accepted values are
whole numbers from 1 to 256; `serve` refuses to start on any other value. A value
above the CPU count adds memory use and no throughput. A value below it keeps
CPUs free for other work on the same machine. The bound does not change the
Argon2 parameters.

Further requests wait in arrival order. The portal does not refuse them and sets
no limit on the wait: the rate limits already bound how many requests get this
far, a waiting request holds no database connection, transaction or lock, and it
leaves the queue when its client disconnects. A computation that has started
keeps its place until it ends, even if the client has gone.

Peak hashing memory is the bound times 19 MiB. Plan sign-in capacity from a
measured time, not from an assumed one:

- computations per second per CPU = 1 / seconds for one verification
- computations per second = bound (up to the CPU count) × the figure above
- sign-ins per second = computations per second / computations per sign-in
- wait of the last request in a burst = burst size / sign-ins per second

A password sign-in costs one computation. With MFA configured, an account without
an authenticator costs two. Upgrading an old hash adds one. To measure one verification, keep the queue busy
(`portal_password_hash_waiting` above 0) on the target machine for a period and
divide the bound by the rate of `portal_password_hashes_total` in that period. This
page states no figure; the sign-in burst test on CI supplies one for its runner.

`/metrics` exports `portal_password_hash_limit`, `portal_password_hash_in_use`,
`portal_password_hash_waiting`, `portal_password_hashes_total` and
`portal_password_hash_wait_seconds_total`. The average wait is the rate of the
last one divided by the rate of `portal_password_hashes_total`. The small
separate bounds on recovery-key work still apply inside this one, so recovery
requests cannot fill the queue used by sign-in. Recovery work waits in the same
queue, so it slows down while many players sign in.

## Data retention with a backup

`OTERYN_RETENTION_ARCHIVE_ENABLED=true` lets the worker remove old e-mail
addresses, address-change mail and sanction evidence. It stores an encrypted
copy first and needs `OTERYN_RETENTION_ARCHIVE_KEY`. It is off by default. The
[closure and retention guide](crates/identity/src/termination/README.md#retention-archive)
lists the periods and the `retention-archive` restore command.

## Staff invitations

Role managers can open Staff invitations from the Roles page or the Access
console. The inviter must currently hold each selected role. The public link
uses `OTERYN_PUBLIC_ORIGIN`. Sending uses the existing registration SMTP settings
and `OTERYN_RESET_DELIVERY_KEY` to encrypt the queued token. The recipient uses
the matching verified email account and reopens the link after signing in and
completing MFA. Each issuer sees and revokes their own pending invitations. Privileged invitations
wait for a second role manager who currently holds the selected roles. To request
approval, share the approval link from the pending invitations page.

## Staff character enforcement

Set `PORTAL_STAFF_ENFORCEMENT_POLICY_REVISION` to the positive integer revision
of the active moderation policy to enable character sanction creation. The
Game issuance form also requires the qualified internal exchange and at least
one profile in `PORTAL_GAME_ENFORCEMENT_PROFILES`. Staff entry of a reason code
binds the decision to that policy revision. The separate
`PORTAL_STAFF_CHARACTER_ENFORCEMENT_ENABLED` flag enables the character
decision form and edits. A decision for a profile without an enabled exchange
is Platform-local.

## Staff placement of a character

`character.transfer.placement` moves one character to another World or Channel
as a staff repair. It is off until `PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS`
names it and it always needs a second staff approver. Consent of the player
(`owner_consent`) is not built and not offered. A move that Game has not
confirmed blocks further staff placements of that character, but not the
player's own transfer; one that expired unsent does not. The known limits are in
[docs/FLAG_BOUNDARY.md](docs/FLAG_BOUNDARY.md), *Staff placement and deletion status*.

## Owner rename after a name lock

`OTERYN_CHARACTER_NAMELOCK_RENAME_ENABLED` defaults to false. Enable only after
replaying verified staff results and reconciling a Game baseline for all other
locks. Only applied, signed successes with a Game ledger ID qualify.
Decisions accumulate while issuance is off. Multiple active
streams hold renaming until Game resolves them. The flag requires the staff
panel, account overview, recent authentication, LCFA, signed admin control with `staff.namelock` allowed, character services,
rename, wallet, qualified projection and private receipt exchange on both sides.
A pending free rename drains through the receipt exchange after switch-off.
