# Admin control v1

Normative semantics: [ADM-01](../../../architecture/ADM-01_ADMIN_CONTROL_PLANE_CONTRACT.md).

`oteryn-admin-contracts` owns the closed request/result structures and the
operation schemas below. The agent sends its configured operation advertisements
in `/hello`. Before enabling a profile, verify its advertised operation name
and version against the target Platform receiver's hello catalogue. The Game
catalog includes the Phase-2 schemas and signed vectors for form generation,
including operations awaiting a live executor.
Schemas are generated with schemars. JCS uses RFC 8785 via serde_jcs, and
Ed25519 uses the workspace's ed25519-dalek. JSON integers
are restricted to ±(2^53−1); counts/amounts above that range are decimal strings.
The request's `params` remains opaque until verifier step 5, where the operation
selects its closed schema. The envelope result union contains only closed
operation results. Schema files have deterministic names and formatting.
Hello uses the base64url SHA-256 digest of JCS of the schema filename/content
map as `catalog_digest`; advertised operations carry their version separately.

Regenerate intentionally, then inspect the diff:

```sh
UPDATE_ADMIN_GOLDENS=1 cargo test -p oteryn-admin-contracts -p oteryn-admin-agent
cargo test -p oteryn-admin-contracts -p oteryn-admin-agent
```

The catalog schema goldens cover the envelopes, operation and named-query pairs,
and the local node socket. The negotiated revision 2 result envelope has a separate
schema under `revisions/2/`. Phase-1 envelope vectors live directly under `vectors/`.
The 52 signed Phase-2 vectors in `vectors/phase-2/` retain the signed-envelope fixture
layout and add `result` and `expected_result_valid`. Their `expected_error`
describes parameter validation with the operation available. The agent returns
`ADM_UNKNOWN_OPERATION` for operations absent from hello.

Each Phase-2 operation also has a `vectors/phase-2/<operation>.result.json`
body; `analytics.query` has one `<operation>.<query_id>.result.json` per named
query. These 26 deterministic test-only samples are exact extractions of the
full `result` objects in the corresponding `-valid.json` vectors. Contract
tests validate each sample against its exported result schema and typed result,
and require equality with the signed-vector sample.
Phase-2 vector results and their exact extractions are schema/wire fixtures,
not semantic examples of ADM-01 §12.1 completeness. The separate
`analytics.query.gold_sources_sinks.uncovered.result.json` acceptance sample
shows §12.1's `PARTIAL` result with no rows for the uncovered `ADMIN` source.

`LOCK.md` lists SHA-256 hashes for every file in this directory tree except
itself, sorted by relative path. Regenerate it with the command recorded there
as the last edit after intentional contract updates. The contract test rejects
byte drift, duplicate or unsorted rows, and missing/extra files. Existing
consumer pins advance only through their own reviewed update.

Vectors contain deterministic test-only signer material, signed request bytes,
policy, clock and store/precondition evidence. `expected_error: null` means
accepted. The agent unit test regenerates and checks the Phase-1 corpus, including ADM-01
§10 items 1–4. The contracts crate checks the Phase-2 signatures, schema
goldens, and positive and negative payloads. Removed rotation keys are rejected; both current
and next trusted keys are accepted within their validity windows.

ADM-01 leaves read fields and pagination unspecified. This implementation fixes
those fields in the exported schemas: list calls require a limit of 1–100 and
an optional opaque cursor, search requires a filter, and inventory is flattened
with location and parent ids. ADM-G3 implements the Phase-1 reads below.
`admin.agent.list` and `analytics.catalog` are outside that slice.

| Operation | Game source and unavailable fields |
|---|---|
| `admin.ledger.query` | Existing Game ledger, restricted to the result fields. Time ranges are half-open and at most 31 days. |
| `admin.policy.get` | Pinned local policy. |
| `analytics.query`: `gold_supply` | Current live coin instances plus Account/World bank, guild bank, disband claims and market escrow/held credit through `admin_read` views. Historical-only ranges are rejected; one current bucket is returned with `PARTIAL` completeness. |
| `analytics.query`: `item_supply_by_type` | Current live instances plus virtual stash quantities, counted once; canonical pinned production keys encode numeric types. Unknown typed keys are excluded, with `PARTIAL` completeness. Historical-only ranges are rejected. |
| `analytics.query`: `market_price_series`, `market_volume` | Retained executed settlement kinds 2/5 joined to history and offers, deduplicated by settlement transaction ID across both Character sides. Price uses the discrete lower median (an exact integer), minimum and maximum. Volume sums execution quantity and quantity × unit price once. |
| `analytics.query`: `npc_trade_flow` | Retained NPC receipts, grouped by NPC, item type and direction using actual item units and millisecond timestamps, including extended quantities. |
| `analytics.query`: `top_wealth` | Current equipment/backpack/depot/inbox custody trees plus Account/World bank assigned once to the lowest visible Character UUID. Guild and unowned ground value are excluded. Actor IDs are HMAC-SHA-256 pseudonyms keyed by a per-UTC-day secret derived from the agent signing key and bound to the World; the metric revision declares this valuation scope. Equal-gold ranks use `md5(order_key || Character UUID)`, where `order_key` is an HMAC-SHA-256 value under a separate purpose label, scoped to the World and UTC day. Character UUID breaks only collisions in that value. |
| `db.migrations.list` | SQLx migration history compared with the Game migrations embedded in the agent build. |
| `db.status` | PostgreSQL catalog and statistics, including the largest 50 tables. Bloat is unavailable. Lag is replica replay age when available. Oldest transaction age covers activity visible to the read role. |
| `node.list`, `node.get` | Current node registrations, scope assignments, and matching readiness generations. Uptime measures time since registration. Host, build, and resource telemetry are unavailable (empty strings and zero CPU). |
| `ops.alerts.ack` | Scoped agent-local alert acknowledgement, signed retained result, idempotency binding and ledger append commit in one Game PostgreSQL transaction. Dry runs are rejected without effects. |
| `ops.alerts.list` | Agent-local `admin_diagnostic_alerts` through a security-barrier view; World and configured Node scope, bounded keyset pagination. Alert creation is outside this slice. |
| `ops.logs.tail` | Configured regular diagnostic file, last 1 MiB, at most 2,000 redacted closed Lines. Token allowlist and unconditional bearer/Authorization/seed rejection precede buffering. Signed Node, World, time, channel and level filters apply. No journald adapter. |
| `ops.metrics.series` | Configured loopback `/metrics` using existing reqwest; exact unlabelled allowlisted names, 10-second collection after first query, 360 samples per series, missing data null. A signed configured Node and policy-scoped source World are required. Windows are at most one hour, steps multiples of 10 seconds. Restart loses history. |
| `ops.overview.get` | Agent ownership config, scope assignments, durable node and session presence, and read DB connectivity. Agent fleet and backup telemetry are unavailable (empty agents, null backup age). A missing read connection sets `db_available=false` and adds an alert. |
| `player.character.get` | Offline Character root, progression, build, last saved position, account premium and bank projections, guild, house, sanctions, and retained online interval starts. Skill progress percentages are unavailable (zero). Missing saved position returns `ADM_TARGET_UNAVAILABLE`. The offline guard returns `ADM_PRECONDITION_FAILED` for a nonterminal session or outstanding holder. |
| `player.inventory.get` | Offline durable equipment, backpack, depot, and inbox custody trees. Stash balances follow instance rows in the same pagination stream. Each balance contains a type ID and decimal-string count. Item definitions without a numeric type ID use zero. The same offline guard applies. |
| `player.search` | Character roots and progression with matching durable session presence and optional live-session selectors for kick. IP hash lookup is unavailable. |
| `sanction.list` | Game staff mutes and account bans, ADM enforcement decisions, and the Game projection of Platform sanction decisions. Character bindings must be visible in scope. An account-wide sanction requires a visible Character of that account in scope, matching any signed Character selector. |
| `world.list`, `world.get` | Configured owned World IDs, current Channel assignments, and durable admission state and revision. Registry name and content, map, ruleset, and policy revisions are unavailable. |
| Analytics context and coverage | World launch time and ruleset/content revisions are **operator-configured** per World: existing activation rows expose per-Channel digests/issuance time, not this authoritative World tuple. Missing/future-launch context rejects queries. All six queries report `PARTIAL`: snapshots do not prove historical buckets and retained receipts do not prove global history or historical content interpretation. Current watermark is transaction time; historical watermark is the latest matching retained source timestamp below `to`, or null. Whole-second ranges are half-open, at most 400 days; results are capped at 10,000 rows (oversize results rejected). `gold_sources_sinks` remains unknown/unadvertised for PR-C2. |

The database operations `db.status` and `db.migrations.list` and the local
`admin.policy.get` are global and require an empty signed target. All other
registered reads use the intersection of the operation's World allowlist and
the agent's configured Worlds, narrowed by any signed World selector. An
empty allowlist disables a World-scoped operation. Applicable signed selectors
and parameter filters apply together.

Read executors use short read-only PostgreSQL snapshots under the signed
deadline, including pool acquisition. Character reads check current visibility
and durable session holders before idempotency and use the same snapshot for
any new result. Executor failures are audited without retaining a result.
Retained ADM-G3 results bind the replay digest to the signed operation, actor
and target and the effective ownership policy.

Set the optional `read_db_url_env_name` to the name of a separately provisioned
login's connection URL for the same Game database. The deployed read login
needs CONNECT on the database and membership in the `oteryn_game_admin_read`
NOLOGIN role. The migration
grants that role SELECT on the curated `admin_read` views and usage of that
schema. Ledger views expose the result fields and omit canonical requests.
The existing audit connection and role stay dedicated to ADM transport
bookkeeping. An omitted read connection leaves the world roster and overview
fallback available, returns an empty node page, and returns
`ADM_TARGET_UNAVAILABLE` for other database-backed reads. Enable each
operation explicitly in the pinned policy.

### Sanction executors

For new ADM sanctions, use `sanction.ban.character`, `sanction.mute`,
`sanction.unmute`, `sanction.namelock`, `sanction.revoke` and `sanction.notation.add`.
Enable each operation you need in the pinned policy.
Restrict `sanction.revoke` issuance to the `ban_character` and `namelock` profiles. Mute,
unmute, and notation use R2. Character ban and namelock applies and lifts use R3 and require an
unexpired step-up. R3 sanction dry runs use the intent's `params.operation_id`
for the rolled-back decision and echo the preview's separate
`admin_operation_id` in the envelope. The signed envelope carries
`result: null` and the projected effects in `dry_run_preview`. Sanction
commands reject Node selectors.

The pinned hello catalogue recognizes `sanction.ban.account` and
`sanction.revoke`. The pinned command lookup refuses `sanction.ban.account`,
and parameter validation refuses `sanction.revoke` with `profile: "ban_account"`.
Recover historical ADM account-ban apply and lift receipts under the
[delivery disposition rules](delivery-dispositions.md#replay-authorization-exactly-once-acceptance-and-successor-recovery).
[Pinned hello catalogue][platform-sanction-catalogue] · [Pinned hello filter][platform-hello-filter] ·
[Pinned apply refusal][platform-account-apply] · [Pinned lift refusal][platform-account-lift]

Character bans bind the Character and its current account. Account-targeted
notations require scope over every World in the live portfolio. Character ban
and mute decisions must be effective and unexpired at Game execution time.
Character bans may omit expiry. Mute and unmute bind the complete MUTE
Enforcement Command and require its policy revision to be supported by Game.
Mute duration uses the signed staff mute maximum.
Namelock requires a Character, a World and an effective time. It has no expiry.
Game fences live sessions and refuses entry while the stream is active. A
committed offline Character Services rename lifts the lock and records the
rename receipt against the decision revision. Explicit revocation with
`profile: "namelock"` advances the stream from the requested prior revision.
Notation uses the operation ID as its stream ID and returns only its notation
ID. Its text stays in the restricted canonical ledger request.

The signed result, enforcement receipt and outbox, session fence, and ledger
entry commit together. ADM results are retained for the ADM channel to deliver.
The Platform A3 worker skips ADM-originated receipts. Reusing a request ID
cannot issue a second sanction. Revoking a sanction does not restore a session
that the fence already closed.

## Operations

Q denotes a query and C denotes a command. The table lists minimum risk tiers.

| Operation | Kind | Risk | Permission | Phase |
|---|---|---|---|---|
| `admin.agent.list` | Q | R0 | `game.ops.read` | 1 |
| `admin.ledger.query` | Q | R1 | `game.audit.read` | 1 |
| `admin.policy.get` | Q | R0 | `game.ops.read` | 1 |
| `analytics.catalog` | Q | R0 | `game.analytics.read` | 1 |
| `db.migrations.list` | Q | R0 | `game.db.read` | 1 |
| `db.status` | Q | R0 | `game.db.read` | 1 |
| `node.get` | Q | R0 | `game.node.read` | 1 |
| `node.list` | Q | R0 | `game.node.read` | 1 |
| `ops.overview.get` | Q | R0 | `game.ops.read` | 1 |
| `player.character.get` | Q | R1 | `game.player.read` | 1 |
| `player.inventory.get` | Q | R1 | `game.player.read` | 1 |
| `player.search` | Q | R1 | `game.player.read` | 1 |
| `sanction.list` | Q | R1 | `game.sanction.read` | 1 |
| `world.get` | Q | R0 | `game.world.read` | 1 |
| `world.list` | Q | R0 | `game.world.read` | 1 |
| `analytics.query` | Q | R0/R1 | `game.analytics.read` | 2 |
| [`db.backup.list`](adm-g7.md) | Q | R0 | `game.db.read` | 2 |
| `node.drain` | C | R2 | `game.node.ops` | 2 |
| `ops.alerts.ack` | C | R2 | `game.ops.write` | 2 |
| `ops.alerts.list` | Q | R0 | `game.ops.read` | 2 |
| `ops.logs.tail` | Q | R1 | `game.ops.logs.read` | 2 |
| `ops.metrics.series` | Q | R0 | `game.ops.read` | 2 |
| `player.kick` | C | R2 | `game.player.moderate` | 2 |
| `player.message` | C | R2 | `game.player.moderate` | 2 |
| `player.teleport` | C | R2 | `game.player.moderate` | 2 |
| `sanction.ban.account` (legacy receipt recovery) | C | R3 | `game.sanction.ban` | 2 |
| `sanction.ban.character` | C | R3 | `game.sanction.ban` | 2 |
| `sanction.mute` | C | R2 | `game.sanction.write` | 2 |
| `sanction.namelock` | C | R3 | `game.sanction.write` | 3 |
| `sanction.notation.add` | C | R2 | `game.sanction.write` | 2 |
| `sanction.revoke` (`ban_character` and `namelock` issuance, `ban_account` legacy receipt recovery) | C | R3 | `game.sanction.ban` | 2 |
| `sanction.unmute` | C | R2 | `game.sanction.write` | 2 |
| `world.broadcast` | C | R2 | `game.world.ops` | 2 |
| `world.motd.set` | C | R2 | `game.world.ops` | 2 |
| `world.restart` | C | R3 | `game.world.ops` | 2 |
| `world.save_now` | C | R2 | `game.world.ops` | 2 |
| `world.state.set` | C | R3 | `game.world.config` | 2 |

### Economy query forms

Use `operation: "analytics.query"` and put the query ID inside the signed
`params.query_id`. Each pair uses the filename stem `analytics.query.<query_id>`.
Use a world target and a window of at most 400 days at minute, hour, or day
grain. The analytics executor will enforce the window and the 10,000-point or
row limit. The result carries the applied filters, metric revision,
completeness, a nullable freshness watermark, and world age, active character
count, and revision context. ANL-03's completeness, privacy, and valuation
rules apply to the data returned by a future executor.

| Query ID | Risk | Rows |
|---|---|---|
| `gold_supply` | R0 | Gold supply per bucket |
| `gold_sources_sinks` | R0 | Gold minted and burned per bucket and source |
| `item_supply_by_type` | R0 | Item quantity per bucket and item type |
| `market_volume` | R0 | Executed trade count, quantity, and gold volume |
| `market_price_series` | R0 | Minimum, median, and maximum executed unit price for an item type |
| `npc_trade_flow` | R0 | Item and gold flows in each direction by NPC and item type |
| `top_wealth` | R1 | Pseudonymous gold ranking, limited to 1–100 entries |

### Phase-2 form choices

- Use the envelope's character and world target for kick, teleport, and
  private message. Kick takes the expected session generation as a decimal
  string. The local executor compares the game session ID and generation
  atomically and fences the matching session. Teleport takes a tagged temple or coordinate
  destination. The executor checks walkability and house access.
- Private message, broadcast, and MOTD use a maximum of 255 Unicode
  characters. An empty MOTD clears it. Broadcast uses the envelope world
  target when supplied, otherwise it has server-wide scope.
- Save returns a receipt. Drain targets a node and reports whether admission
  closed, gameplay sealed, and how many sessions remain. Restart requires a
  countdown of 1–3,600 seconds and returns the restarted node IDs, save receipt,
  and final state. Drain and restart use envelope progress updates. World state
  takes an optional session-kick flag and expected revision.
- Route new account-ban applies and lifts to Platform enforcement.
  Use ADM for Character ban and namelock applies and lifts in the Game Enforcement store.
- ADM sanction decisions carry the enforcement operation ID, stream ID, and
  decision revision. Lifts also carry the prior decision revision. The operation
  ID binds to the envelope's `admin_operation_id`. Mute expires, while an omitted
  or null ban expiry represents a permanent ban. Mute and unmute use the
  existing Enforcement Command v1 MUTE payload. Character ban and namelock applies use
  `sanction.ban.character`, and lifts use `sanction.revoke` with `profile: "ban_character"`.
  The operations use the distinct IDs and permissions in ADM-01. Notations are staff
  notes of up to 1,024 characters. ADM decision summaries carry the profile,
  resulting state and runtime effect. The enforcement consumer owns ordering,
  scope and immediate fencing.
- Metrics select one named series at a time. Null point values represent
  missing samples. Alerts list active records with an opaque cursor and
  acknowledge one alert by ID. Log tail filters a time window by target
  world/node, channel and level. It returns at most 2,000 structured diagnostic
  lines containing the bounded token fields. The producer must enforce
  privacy-safe redaction.

## Agent wire behavior
The pure verifier accepts immutable nonce/idempotency/precondition snapshots.
The driver authenticates first, atomically claims the PostgreSQL nonce, runs
steps 5–8, and only then loads idempotency. Failed checks after step 4 consume
the nonce. R4 preview evidence must be computed by an executor, never trusted
from the request; no Phase-1 executor produces R4 effects. The negative preview
vector uses a policy raised to R4 to exercise that guard. Unpaginated read
params allow the optional `preview_digest` control field so
a policy raised to R4 can exercise the same preview comparison. Future R4
command schemas must also include it before they can be advertised.

Agent configuration adds build/ownership/world/node metadata for hello and a
separate Ed25519 signing seed path for signed results. mTLS identities are PEM;
the signing seed is an unpadded base64url 32-byte secret, provisioned separately.
Policies are parsed and pinned at process startup; public policy results exclude
signer material. The outbound HTTP client enforces HTTPS, mTLS, no redirects,
30-second deadlines, and a 1 MiB response cap. Channel batches are capped at 32;
heartbeats run every 10 seconds during polling and request/result processing.
Hello, channel and heartbeat failures terminate the process for supervision.
Result delivery failures are handled per request. Request results and their ledger entry commit together.
With environment trust enabled, retained alert acknowledgement and sanction
responses remain bound to their original request IDs. A fresh delivery of the
same logical operation receives a signed, nonretryable
`ADM_IDEMPOTENCY_CONFLICT` under its own request ID with a null ledger ID.
Changes to the operation binding also conflict.
Rejected requests are audited without retaining an idempotent result. If the
audit DB is unavailable or request identifiers are malformed, the signed
failure carries no ledger id. Such failures never claim a persisted audit row.

ADM-01 does not fix endpoint body framing. This client sends hello/heartbeat
metadata objects, polls with `agent_id`, `owner_epoch`, `wait_seconds: 25` and
`limit: 32`, consumes a JSON array of request envelopes, and posts each result
as one result envelope. ADM-P1 must match this framing. Empty successful
responses are accepted. For hello, channel and heartbeat, Game maps HTTP 409
to `AdmAgentSuperseded`. For `/results`, that mapping requires a 409 with JSON
`error.code` set to `ADM_AGENT_SUPERSEDED`. Game maps other `/results` 409
responses to `AdmTargetUnavailable` and leaves the delivery pending for journal retry.
[Game HTTP mapping][bare-result-http] · [Game journal publication][bare-result-journal]

For example, a different qualified bare result that attempts to advance an already
Rejected request returns `409 ADM_PRECONDITION_FAILED` with `retryable: false`
at the Platform pin. [Pinned result retry][platform-result-retry] ·
[Pinned transition check][platform-result-transition] ·
[Pinned error mapping][platform-result-errors]

PostgreSQL checks use an isolated local PostgreSQL 18.6 database, cleaned up
afterward, with the repository test-admin environment route. To require actual
execution instead of the route-less branch:

```sh
REQUIRE_ADMIN_PG=1 cargo test -p oteryn-admin-agent postgres_ledger_nonce_and_idempotency -- --nocapture
```

The explicit `ADMIN_PG_EXECUTED` marker is emitted only after real store,
append-only trigger, transaction rollback and role privilege checks succeed.
Migration 0956 retains ledger rows indefinitely (at least two years), includes
legal-hold metadata, and grants the agent no gameplay table privileges.

## Offline character commands

For item compensation, confiscation, character placement, and stats correction,
use `oteryn-admin-agent CONFIG.toml register-offline REQUEST.json /absolute/path/DELIVERY.json` to verify and
register the signed preview or execution delivery. Supply its output as the
request file in the operator state directory for `oteryn-game-ops --config
OPS.toml character admin --request FILE --receipt RECEIPT.json --channel CHANNEL_ID`. Run the command
with the provisioned Game effect owner database credential and the current
Character Authority seal. Stats corrections also require the activated native
gameplay manifest. A retry uses the same registered delivery and reads its
retained receipt.

## Local GameNode socket

Set `[admin]` in the GameNode configuration with `socket_path` and
`agent_uid`. Use a dedicated absolute path in a directory owned by the node
service user, with group or ACL traversal for the agent service user,
write access for the directory owner and no access for other users. The peer UID must equal `agent_uid` and
must differ from root and the game service UID. The bootstrap socket has its
own path and credentials.

Set `[node_admin]` on the agent with the same `socket_path`, the local
`node_id` and `world_id` from its configured node and world lists, and the
game service account's `node_uid`. Enable operations and their World scopes
in the pinned policy. The agent verifies the node peer UID before dispatch.
The socket exchanges one bounded JSON request and reply per connection,
each prefixed by an unsigned four-byte big-endian length. The request
envelope uses the existing ADM-01 parameters, which the socket decodes
against the closed `node-admin.command.schema.json` operation union.

- The agent advertises `player.kick` v2. The pinned Platform receiver skips
  this advertisement because its phase-2 allowlist accepts only version 1.
  Enable kick with a receiver that supports v2. Send the game session ID as
  `expected_game_session_id` and its connection generation as
  `expected_session_generation`. V1 kicks return `ADM_PRECONDITION_FAILED`.
  V2 previews carry the session ID and generation in a `session_fence`
  effect. Execute can supply the digest to require the same target from the
  preview. V1 `player.search` keeps its closed result shape. A console needs
  negotiated v2 selectors to offer a kick.
- `world.state.set` changes World login admission to open, closed or
  maintenance. The gate applies to fresh logins and reconnect commits
  across Channels. Native handoffs and terminal cleanup retain their
  existing owners. Optional kicks capture only the current durable holders
  and reject atomically when the bounded kick count would be exceeded.
  `world.get` and `world.list` expose the admission state in their closed
  v1 bodies. The `world.get` envelope carries the admission revision in
  `effective_revision`. Revision `0` means the implicit open state with no
  admission row and is accepted as `expected_revision`. A successful
  mutation returns the new revision in its envelope.
- Every successful preview returns `result: null`, a non-empty
  `dry_run_preview.digest`, and the aggregate revision observed in the same
  transaction as `effective_revision`. That revision uses the matching read
  and execute precondition encoding. An absent admission row or sanction
  stream uses `0`. Effect revisions describe the projected changes. When
  execute supplies `params.preview_digest`, the executor recomputes it from
  the same inputs and rejects a mismatch with `ADM_PREVIEW_STALE`.
- A completed socket reply carries the ledger and request IDs, typed result
  and completion time. Replay with the same operation ID, request ID and
  binding to recover the receipt. Node and agent transactions share the
  claim on those IDs. Sanction and kick previews leave the operation ID
  unclaimed. Every request, including a preview, must match any binding
  already claimed for its operation ID. An explicit
  `not_issued` response reports a refusal before effect commit.
  `read_failed` means there was no authoritative read of the outcome.
  `issued_unknown` means the result may have committed. The agent journals
  dispatch before issuance and re-reads unresolved outcomes by their
  original IDs and binding. Reconciliation runs on its own five-second
  interval and handles up to eight rows per pass. It lets each claimed row
  finish recovery and delivery. A successful bare `/results` response closes
  delivery only when its body is `{"status":"recorded"}`. Game also closes
  delivery on `409 ADM_AGENT_SUPERSEDED`. Other `/results` 409 responses leave
  the pending retry open, as do missing or invalid acknowledgements.
  On a successful `close_delivery` write, Game sets `retry_at` to `infinity`
  on the matching row. The closed row retains its delivery binding and is
  excluded from publication. Hello, channel and heartbeat determine
  agent-session ownership. Reconciliation retires open older-epoch rows
  without posting them and prunes the remaining rows at 24 hours after
  request expiry. During that grace period, Platform can accept late results
  completed within the original execution window.
  [Game journal publication][bare-result-journal] · [Game journal closure][bare-result-close] ·
  [Game journal retry and retirement][bare-result-due]

  At the Platform pin, a correctly signed bare `/results` POST that reaches
  the delivery lookup returns `409 ADM_AGENT_SUPERSEDED` with `retryable: false`
  whenever the lookup finds zero or multiple matching delivered audits with an
  owner epoch for the request UUID and authenticated agent. Zero matches
  include unknown requests and requests assigned to another agent. The lookup
  returns before the ownership check in those cases. [Pinned result handler][platform-result-lookup] ·
  [Pinned epoch lookup][platform-delivery-epoch] · [Pinned error mapping][platform-result-errors]

  When the delivery audit is missing, bare `/results` returns
  `409 ADM_AGENT_SUPERSEDED` with `retryable: false` and Game calls
  `close_delivery` on the pending retry. Under the delivery-dispositions
  amendment's negotiated HTTP rules, 409 requires positive evidence of a
  newer epoch or a changed current owner on a dispatch already bound to the
  authenticated claimant or recovery principal. Unknown or foreign references return
  `404 ADM_TARGET_NOT_FOUND` and are held for dispatch reconciliation.
  [Delivery dispositions, HTTP errors and retry](delivery-dispositions.md#http-errors-and-retry)
- The live executor advertises kick and World admission state. The closed
  local adapter also defines teleport, private message, broadcast, MOTD,
  save, drain and restart for the gameplay owners that supply their effects.
  They stay disabled while this build lacks the corresponding runtime hooks.

[bare-result-http]: https://github.com/Oteryn/Oteryn-Game/blob/2778d924ffdcf2ab39f28242f972ba676e074159/crates/admin/agent/src/channel.rs#L110-L143
[bare-result-journal]: https://github.com/Oteryn/Oteryn-Game/blob/2778d924ffdcf2ab39f28242f972ba676e074159/crates/admin/agent/src/channel.rs#L1013-L1026
[bare-result-close]: https://github.com/Oteryn/Oteryn-Game/blob/2778d924ffdcf2ab39f28242f972ba676e074159/crates/admin/agent/src/store/reconcile.rs#L165-L179
[bare-result-due]: https://github.com/Oteryn/Oteryn-Game/blob/2778d924ffdcf2ab39f28242f972ba676e074159/crates/admin/agent/src/store/reconcile.rs#L77-L108
[platform-result-retry]: https://github.com/Oteryn/Oteryn-Platform/blob/a2be8f5606203bfa9d276dee7c53e547e9c500c3/portal-rs/crates/admin/src/control/store.rs#L1138-L1166
[platform-result-transition]: https://github.com/Oteryn/Oteryn-Platform/blob/a2be8f5606203bfa9d276dee7c53e547e9c500c3/portal-rs/crates/admin/src/control/store.rs#L1186-L1188
[platform-result-errors]: https://github.com/Oteryn/Oteryn-Platform/blob/a2be8f5606203bfa9d276dee7c53e547e9c500c3/portal-rs/crates/admin/src/control/http.rs#L151-L174
[platform-result-lookup]: https://github.com/Oteryn/Oteryn-Platform/blob/a2be8f5606203bfa9d276dee7c53e547e9c500c3/portal-rs/crates/admin/src/control/http.rs#L500-L522
[platform-delivery-epoch]: https://github.com/Oteryn/Oteryn-Platform/blob/a2be8f5606203bfa9d276dee7c53e547e9c500c3/portal-rs/crates/admin/src/control/store.rs#L1594-L1604
[platform-sanction-catalogue]: https://github.com/Oteryn/Oteryn-Platform/blob/a2be8f5606203bfa9d276dee7c53e547e9c500c3/portal-rs/crates/admin/src/control/catalog.rs#L229-L233
[platform-hello-filter]: https://github.com/Oteryn/Oteryn-Platform/blob/a2be8f5606203bfa9d276dee7c53e547e9c500c3/portal-rs/crates/admin/src/control/http.rs#L340-L368
[platform-account-apply]: https://github.com/Oteryn/Oteryn-Platform/blob/a2be8f5606203bfa9d276dee7c53e547e9c500c3/portal-rs/crates/admin/src/control/commands.rs#L1462-L1464
[platform-account-lift]: https://github.com/Oteryn/Oteryn-Platform/blob/a2be8f5606203bfa9d276dee7c53e547e9c500c3/portal-rs/crates/admin/src/control/commands.rs#L1501-L1508
