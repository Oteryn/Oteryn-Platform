# Agent HTTP transport

ADM-01 `oteryn.admin-control.v1`, pinned Game contract commit
`9f29a9a713b27f00e40d2c274f8c59e8f8e05a74` (`origin/staging`). Platform only accepts incoming
agent requests; it never connects to Game. No operation is emulated.
The pin includes the Game ADM-G3 read contract. Portal agent transport and
console query submission require their existing opt-in flags, which default
to false. Phase-2 transport uses the pinned operation schemas. See
[fixture provenance](fixtures/admin-control-v1/SOURCE.md).

`PORTAL_ADMIN_CONTROL_ENABLED` defaults to false (all six routes return 404).
When enabled, `PORTAL_ADMIN_CONTROL_AGENTS_JSON` must be a nonempty array of
closed objects: `cn`, `identity`, `allowed_worlds`, `allowed_nodes`, optional `result_key`.
Both scope arrays are required.
Each contains exact identifiers the peer can claim in hello or continue using
from a stored registration. An empty array grants no scope of that type.
For example, `"allowed_worlds":["world-a"],"allowed_nodes":[]` grants only
`world-a`. CN has the form
`oteryn-admin-agent/<agent_id>`. Identity is exactly one of
`{"san":"exact verified SAN"}` or `{"spki":"base64url SHA-256"}`. A result
key has `public_key` (base64url Ed25519), `not_before`, `not_after` (Unix seconds).
Only public key material belongs in this configuration. Duplicate CNs or
transport identities fail startup. Configure a current result key before
delivering requests. The transport requires a pool with at least two connections.

The trusted TLS adapter must insert both the existing guard's `VerifiedClient`
and a `VerifiedAgent` from the verified certificate. Neither is derived from
headers. The ordinary plaintext server cannot supply these extensions and
therefore denies enabled requests with 403.

The internal mTLS listener (`bin/oteryn-portal/src/internal_tls.rs`) inserts
`VerifiedAgent` through `AgentIdentities::verify` only while
`PORTAL_ADMIN_CONTROL_ENABLED` is on, the leaf has exactly one subject CN of the
form `oteryn-admin-agent/<agent_id>`, and that agent's configured identity
equals the leaf's verified single DNS SAN. The SAN is the authority; the CN only
selects the entry. That listener identifies peers by SAN only, so an agent
configured with an `spki` identity is refused there. Production ingress is not
enabled by this code.

Nginx/ingress integration must allowlist the dedicated agent SAN/SPKI identity
and verify its certificate CN, in addition to the existing internal identities.
Preserve TLS provenance in the trusted adapter; forwarding certificate identity
in public HTTP headers is insufficient. Allow at most 25 seconds per channel
poll (plus transport overhead), and at most 90 MiB encoded stream bodies.
Enable this path only behind the internal mTLS listener described above.

All endpoints are POST under `/internal/v1/admin-control/` with application/json.
Unknown structural members and duplicate JSON members are rejected. JSON depth
is at most 32; normal bodies at most 1 MiB; stream bodies at most 90 MiB.
Integers outside the safe JSON range must be decimal strings.

The `hello`, `channel`, `results` and `heartbeat` bodies follow the Game agent
framing ratified by the owner on 2026-11-19
(`docs/contracts/ADMIN_CONTROL_AGENT_WIRE_RATIFICATION.md`).

- `hello`: `agent_id`, `build_revision`, `catalog_digest` (32 bytes, unpadded
  base64url), `operations` (`operation`, `version`), `worlds`, `nodes`, positive
  `owner_epoch`, RFC3339 `clock`. Phase-2 entries require the operation allowlist and matching pinned wire version. Game advertises the 13 registered read executors at
  this pin. Each accepted operation's kind comes from the
  trusted catalog (`catalog::advertised_kind`). Other unknown operations or
  versions are refused with 400 `ADM_UNKNOWN_OPERATION`.
- `channel`: `agent_id`, `owner_epoch`, optional `wait_seconds` (0–25, default 0),
  optional `limit` (1–32, default 32). Returns a JSON array of at most `limit`
  signed request envelopes for registered reads and enabled phase-2 requests. Delivery requires a current
  result key and configured scope. It is claimed once and records the owner epoch.
  Expired requests are never returned. Disconnected or ambiguous owners deny.
  `db.status`, `db.migrations.list`, and `admin.policy.get` are global reads
  with an empty signed target. Other Game reads require their catalogued scope.
- `results`: the bare closed ADM-01 result envelope. The current configured
  result key and TLS agent identity authenticate every receipt. The stored
  assignment, target scope and delivery epoch must match. A superseded owner
  or a request without a matching delivery receives 409 `ADM_AGENT_SUPERSEDED`.
  The stored operation and version select the payload schema. Exact retries are
  acknowledged after those checks without another result or audit row. New
  receipts and legal state transitions commit together before acknowledgment.
- `stream`: `agent_id`, `owner_epoch`, `request_id`, nonempty `chunks` array of
  `index` (0–63) and `data` (unpadded base64url). Decoded chunks are at most 1 MiB;
  the primary key and index bound limit the complete request to 64 chunks across
  posts. Exact retries succeed; changing an existing chunk conflicts. Posts are
  atomic. Request ownership is checked before persistence.
- `rollups`: `agent_id`, `owner_epoch`, `key` (1–256 bytes), object `payload`.
  Upserts the latest snapshot per agent/key in `analytics_cache`.
- `heartbeat`: `agent_id`, `owner_epoch`, RFC3339 `clock`, optional object
  `health`. After the epoch check it refreshes last_seen; it stores the latest
  health snapshot only when `health` is supplied. Stale owners are refused.

Health and analytics rollup objects carry source data. The transport stores
them for consumption through their respective projections.

Tests use `PORTAL_TEST_DATABASE_URL`; when unset each database test prints a
skip notice. PostgreSQL tests create isolated schemas and run migrations there.

## Negotiated delivery dispatch

`PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED` defaults to off. With the flag set
to `true`, startup uses the legacy transport when both
`PORTAL_ADMIN_CONTROL_KEY_REGISTRY_JSON` and
`PORTAL_ADMIN_CONTROL_EVIDENCE_PEERS_JSON` are unset. If either is set, startup
requires and validates both before enabling dispatch negotiation. Game control provisions
one `admin_control_admission` row for this database and the corresponding
`admin_control_route_owners` rows. A route is `global` or `world/<UUIDv7>`.
Game control also provisions `admin_control_node_worlds` for Node targets.
Served World and Node arrays constrain scope. Route-owner rows determine who
can claim each request. A drain seals the current admission generation.

With the flag enabled, configure `PORTAL_ADMIN_CONTROL_KEY_REGISTRY_JSON` as a
JSON array of closed objects with these fields.

| Field | Value |
| --- | --- |
| `environment` | `test`, `pre-production`, or `staging` |
| `key_id` | Case-sensitive key ID, unique within the environment |
| `purpose` | `result` or `control_evidence` |
| `public_key` | Unpadded base64url encoding of the Ed25519 public key |
| `not_before`, `not_after` | Unix seconds defining a half-open validity interval |
| `retired_at`, `revoked_at` | Unix seconds or null |
| `agent_id`, `epochs` | For a result key, the agent ID and its assigned epochs. For a control key, null and an empty array. |

An agent opts in on hello with
`Oteryn-Admin-Dispatch: oteryn.admin-dispatch.v1` and repeats the header on
polls. A negotiated poll echoes the header and returns items with
`assignment`, `request`, and `history`. Each assignment includes the immutable
`dispatch_ref`. Ordinary negotiated results carry an
`Oteryn-Admin-Publication` proof bound to that reference and the signed result.
A change to the active result key, owner epoch or admission generation requires
a fresh hello. The contract is pinned to
[Oteryn/Oteryn-Game c25678410377a033cf3d61633f0f19c95eee7e9e](https://github.com/Oteryn/Oteryn-Game/blob/c25678410377a033cf3d61633f0f19c95eee7e9e/docs/contracts/admin-control/v1/delivery-dispositions.md).

## Phase-2 transport

Set `PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS` to a JSON array of exact catalog
operation names, for example `["analytics.query","world.broadcast"]`. The
default is empty. This setting requires the existing transport flag and does
not change the console flag or Game-side policy. Unknown names fail startup.
Hello omits disabled phase-2 entries and entries for unsupported versions.
The array may also name a pinned phase-3 operation. Hello then records the
agent's advertisement of it, but no phase-3 operation executes: commands,
replay and recovery select phase-2 operations only, and the console
capabilities page lists every phase-3 operation as unavailable. Hello omits
phase-3 entries that are not in the array.
The pinned phase-2 vectors use wire operation version 1, including
`analytics.query`. The signed `query_id` selects its named params and result
schemas.

`PORTAL_ADMIN_ANALYTICS_OVERVIEW_ENABLED=true` also admits version 2 of an
allowlisted `analytics.query`, the activity form pinned in
`fixtures/analytics-forms/SOURCE.md`. It is off by default. Hello then omits a
version 2 entry and no version 2 request can be signed or delivered. A named
form is valid at its own version alone: `players_online`, `ccu_peak`, `dau`,
`session_length` and `queue_drops` at version 2, every other form at version 1.
`kills_by_creature` has a Game schema but no executor, so it is not pinned here.

The same setting mounts the analytics overview at `/console/analytics/overview`.
A staff member with `game.analytics.read` refreshes one World there. Each query
runs through the normal console admission of that person: session, MFA, grant,
60-second request, and at most three of the four live queries. One refresh per
World can be open. It ends after 10 minutes. The person can continue it, but
only that person. The worker job `analytics.history` reads the verified answers
of open refreshes and applies retention. It has no way to issue a query,
because Game policy knows no requester other than a staff member. Without a
staff refresh no new data arrives.

A verified answer replaces the stored buckets of its own range. An `UNKNOWN`
answer without rows changes nothing. Hourly `players_online`, item supply and
top wealth stay for 30 days, other daily forms for 400 days, and closed
refreshes for 30 days. Retention runs only while the setting is on.

Trusted callers configure a store with the same allowlist and use
`Store::enqueue_phase2` with the existing signer. The store signs a 60-second
request and records its admission in the existing audit log. The caller owns
staff authorization and supplies the required policy evidence. The existing
high-risk evidence check applies before delivery. An agent must advertise
the exact operation, version and kind, hold current ownership of the signed
target, and have the configured scope. Signed receipts must match the
delivery epoch. An exact retry returns the existing receipt without a second
result row or transition. This lane provides transport and storage for later
console work.

## Staff-actions v1 catalog (S12-P2A)

`catalog::StaffOperation` registers five command definitions at version 1 against
Game commit `457713b25f153c2b09e3dffe420d22fd5379c8f7`. Pinned files and SHA-256
hashes live in `fixtures/staff-actions-v1/SOURCE.md`. Golden signatures and preview
digests are structural placeholders, never executable evidence.

`catalog::Catalog::default()` has an empty staff allowlist: every staff operation
returns `Disabled`, independently of `PORTAL_ADMIN_CONTROL_ENABLED`. A future
trusted caller must explicitly supply `Catalog::with_staff_allowlist`; no env
wiring, agent advertisement, dispatch, result union, revision allocation or store
change is included. Existing authority adapters still fail closed. Transport
activation and agent hello do not enable these definitions. Rollout requires the
contract's joint acceptance, result-union integration, environment trust separation
and snapshot/replay prerequisites.

Closed `StaffParams` plus `validate_staff_request` enforce conditional expiry,
positive safe-integer revisions (maximum 9007199254740991), at most 32 opaque
nonempty evidence refs, character targets for namelock, and preview presence only
for executing R4. Expiry must be RFC3339 UTC and follow issuance. Permission uses
existing scopes: warning/notation `game.sanction.write` R1; namelock
`game.sanction.ban` R2; temporary ban/unban `game.sanction.ban` R3; permanent ban
`game.sanction.ban` R4. Policy derives from operation and validated params; client
risk/permission claims must agree and never select policy. Structural validation
neither verifies signatures, preview matches, approval identity/freshness or account
ownership, nor grants execution authority.

Task authority: owner request S12-P2A, branch `codex/portal-rs-s12-p2a`, base main;
branch retained for owner review, no PR. Changes stay within portal-rs per owner
scope. No mapped live S12 Issue was found; Jira synchronization is unknown.
Runtime E2E is not applicable: disabled definitions and pure validation have no
actor-to-effect path.

Console query composition
-------------------------

With `OTERYN_ADMIN_CONSOLE` and `PORTAL_ADMIN_CONTROL_ENABLED`, the configured
console uses the request/result store. `PORTAL_ADMIN_CONTROL_SIGNER_KEY_FILE`
names the existing signer's 32-byte seed file. Its public identity and validity
window come from `PORTAL_ADMIN_CONTROL_SIGNER_KEY_ID`,
`PORTAL_ADMIN_CONTROL_SIGNER_NOT_BEFORE` and
`PORTAL_ADMIN_CONTROL_SIGNER_NOT_AFTER` (Unix seconds). Each agent needs its
configured result verification key. Missing custody or verification authority
refuses queries. No private material is included in browser responses.

Game migration 3076 creates the curated `admin_read` views and the
`oteryn_game_admin_read` NOLOGIN role. The deployed Game read login must have
`CONNECT` on the Game database and membership in `oteryn_game_admin_read`.
Enable individual reads in the pinned Game policy and keep the portal staff
console flag off unless this access is intended.

Admission rechecks staff permissions and the browser's durable MFA grant, live
agent scope and query capability, and the four-query per-actor limit. The signed
request has a 60-second expiry. Admission and its audit commit together, including
the admitting agent and its epoch. A new owner can complete a queued request.
The console finds its admission by actor and request ID, then checks the
operation, parameters, scope, result owner and signature before presentation.
New result transitions also record the completing owner’s epoch. Only
bounded, named presentation fields reach templates. Ambiguous targets refuse;
list operations need an unambiguous served node or world when none was selected.

## Agent connectivity

The Access console and private portal metrics use the persisted Platform
contact time. Hello and heartbeat refresh it, as do authenticated channel polls
and rollups. `PORTAL_ADMIN_CONTROL_AGENT_LOST_AFTER_SECONDS` accepts positive
whole seconds and defaults to 30 when unset or invalid. This threshold is for
operator visibility. The transport's ownership lease and admission checks
continue to use their existing rules.

For the Alerts report, an empty signed target is available when exactly one
connected agent advertises `ops.alerts.list` and has current result authority
and ownership of its entire registered scope. Platform records the agent and
owner epoch on admission and delivers the unscoped query only to that session.
The report resolves continuation cursors from the operator's verified previous
receipt and preserves the signed target and page limit.


### Phase-2 withdrawal

Remove the operation from `PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS` and reload
the Platform configuration to stop new admission and channel delivery for that
operation. Keep the listener, agent identity and result verification key
available while previously delivered requests may still report results. Keep
command intents, schedules, request and result rows, and the audit trail for
reconciliation. The SQLx migrator tracks applied versions. The ADM2 table
migrations are forward-only and are applied once by that migrator.

To roll back ADM2 console exposure, disable `OTERYN_ADMIN_CONSOLE`. Disable
Phase-2 channel delivery by clearing `PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS`
before rolling back code that handles those requests. Keep the applied SQLx
migration records and the admission, receipt, schedule, and integrity history.
If a later approved data-removal migration is needed, delete cases that reference
integrity evaluations or clear their `alert_id` before removing the evaluations.
Remove evaluations before rule versions, and remove schedules before their
referenced command intents and requests.

### Agent and analytics catalogs

With `PORTAL_ADMIN_CONTROL_ENABLED=true` and
`PORTAL_ADMIN_CONTROL_CATALOG_READS=true`, the console can submit
`admin.agent.list` and `analytics.catalog` to an agent that advertises the
respective v1 query. The queries have an empty signed target and the Platform
binds each submission to the selected agent and owner epoch. The agent
catalog uses `game.ops.read` and reports Game data. The Access page's registry
continues to report Platform's observation of agent connections. The
analytics catalog uses `game.analytics.read`.
