# Private journal core

The governing wire contracts are G-9 revision 3, G-10 revision 3 and G-11
revision 4 in `docs/contracts/OTERYN_V2_GAME_JOURNAL_*_CONTRACT_PROPOSAL.md`.
Their privacy and retention rules take precedence over the plan's older
retention table. The private listener uses the guard and canonical JSON
conventions in `internal-api`.

`Store` commits G-10/G-11 canonical-payload storage, independent immutable
identity checks and contiguous stored/applied cursors in one PostgreSQL
transaction before ACK.
Delivery above the next revision is refused; bounded sequential delivery is used
instead of speculative staging. A watermark separately publishes a proven prefix,
including an explicitly proven empty baseline. An ACK never asserts freshness,
completeness, ownership, a game mutation or economic settlement.

G-10 logout BEGIN/PAGE/END remains hidden until all counts, page digests, global
ordering, roots, parent graph and custody coordinates validate. A new complete cut
replaces the previous one atomically. Source history is not combined across
families. Bank chaining and balances are checked without treating journal gold as
spendable currency. Catalog interpretation, stack rules, equipment slot mapping,
house eligibility and authoritative source coverage require `Lease::validate`.

Every feature flag defaults to false and the family allowlist defaults to empty.
`http::router` is a composition seam for the trusted private listener; it must
never be mounted on a public listener. It uses verified connection extensions,
the shared purpose IdentityMap, bounded transport/JSON and a shared request budget.
The TLS adapter must also enforce the contract's per-peer budget before transport
decoding. Responses, including errors, use no-store; errors have empty bodies.
No request headers can supply TLS provenance. No public read route is introduced.

T15 guards and the T24 public ingester are already in the base; neither has a
separate remote task branch. The guard is reused. Public projections cannot
establish private ownership: even the LCFA API explicitly says it never proves
ownership. The private seam is `Authority::acquire`, which must hold a current
fence until its lease is dropped.
It must prove source/account partition, accepted initial baseline or the entire
transfer-receipt cut, current recovery/epoch and privacy fences, source coverage,
and source/catalog interpretation. Pending, unknown or ambiguous facts deny.
The cutoff writer must serialize with that same fence. The default adapter and
clock always deny; ambient environment variables cannot replace these proofs.
T44 supplies account overview, not journal ownership authority.

The owner read API accepts an account resolved by authenticated session code,
never a browser-selected tenant. Anonymous, foreign-account and staff actors are
refused. Staff permissions alone do not create a read exception under these
proposals. Every read reacquires authority. G-10/G-11 old character cuts are hidden
from both seller and buyer; the buyer requires a separately proven new baseline.
No seller payload is rebound to a buyer. Bank history stays account-scoped.

## G-9 records and replay

The private listener uses the [closed G-9 codec](../../../internal-api/src/playerdata/sessions.rs)
for `HUNT_SEGMENT` and `RARE_DROP` records. The records URL is shared with G-10.
The [binary router](../../../../bin/oteryn-portal/src/game_routes.rs) dispatches by
verified mTLS purpose before decoding the body. Both G-9 flags default to
`false` and are effective only in testing and preproduction, with a distinct
`PORTAL_PLAYERDATA_JOURNAL_SESSIONS_SAN` and a valid
`PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY`.

| POST route | Enable flag | Behavior |
| --- | --- | --- |
| `/internal/v1/playerdata/journal/records` | `PORTAL_PLAYERDATA_G9_INGEST_ENABLED` | Validate and durably store canonical records with immutable identity checks. |
| `/internal/v1/playerdata/journal/commands/pending` | `PORTAL_PLAYERDATA_G9_REPLAY_COMMANDS_ENABLED` | List a bounded page of pending replay commands for the configured source. |
| `/internal/v1/playerdata/journal/commands/read` | `PORTAL_PLAYERDATA_G9_REPLAY_COMMANDS_ENABLED` | Return the exact bytes of the stored replay intent. |
| `/internal/v1/playerdata/journal/commands/receipt` | `PORTAL_PLAYERDATA_G9_REPLAY_COMMANDS_ENABLED` | Store the immutable receipt bound to the intent digest; accept exact retries. |

G-9 can acknowledge a valid record staged above a gap. Its stored cursor
tracks the contiguous durable prefix. Its applied cursor also requires resolved
sessions, including every segment through the final segment and the sealed
rare-drop counts. The replay exchange serves prebuilt canonical intents
supplied to `sessions::enqueue`. A queued replay receipt confirms Game's
decision to requeue retained records. Platform application still depends on
ingest and reconciliation of the returned records.

## Lifecycle worker

The [worker](../../../../bin/oteryn-portal/src/worker.rs) schedules
`cleanup.journal-payloads` every 10 seconds independently of the G-9 transport
flags. [Retention](../retention.rs) uses the database clock and bounded batches
to expire payloads and process erasure jobs for account closure, character
deletion and character transfer. Transfer erasure targets the seller's
character cut. Account erasure blocks the account's G-9 streams.

The worker advances durable replay floors as eligible digests age out. G-9
retains replay evidence for 120 days after purge and closes a generation if
advancing its floor would cross retained records or an unapplied prefix.
Infrastructure must provide encrypted storage and backups and enforce the
contracts' backup expiry and restore-fence requirements before activation.
Superseded current-state payloads expire within seven days. Historical G-11
payloads expire after 90 days and game login payloads after 30 days. G-10
snapshots and history expire after 30 days and incomplete staging after 24
hours. Expired content never becomes a proven empty history, and exact replay
cannot recreate an expired payload.

## Generation and consumer prerequisites

G-9 ingest checks an already admitted `pd_g9_streams` generation for the
configured source and account, the current recovery fence, and the current
character ownership cut. Each catalogue key must be present in
`pd_g9_catalogue_keys` for the record's source and catalogue revision.
Requests cannot admit generations or catalogue keys. After a restore or an
expired replay range, a replacement generation requires authoritative
reconciliation and an accepted baseline before it can serve.

The mounted hunt reader has its own default-off `OTERYN_PLAYERDATA_HUNTS_READ`
flag. It requires an authenticated owner, a current admitted generation and
complete retained sessions inside the applied prefix. It rechecks ownership
and erasure before rendering. The mounted dashboard and weekly reports
still need qualified source adapters. G-11 house-rent reads also need an
accepted payload. Party payloads require separate Game privacy acceptance.
Bearer-link sharing is refused, and public aggregation requires separate
publication approval.

The [binary route tests](../../../../bin/oteryn-portal/src/game_routes_store_tests.rs)
seed the generation, ownership and catalogue evidence before driving G-9 ingest
and replay. The [worker tests](../../../../bin/oteryn-portal/src/worker_tests.rs)
exercise scheduled retention and lifecycle erasure. PostgreSQL tests use
`PORTAL_TEST_DATABASE_URL` and isolated schemas. Live qualification still
requires exact-version evidence from the Game producer and replay consumer,
including durable capture, replay and restore reconciliation.
