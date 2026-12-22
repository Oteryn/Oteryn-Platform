# GPO-14b — character placement transfer

## World-transfer settlement evidence

**ACCEPTED for testing, pre-production and staging.** This section qualifies
Game's reconciliation of the existing native `TransferCharacterWorld`
character-services v2 wire for the `character.transfer.placement` panel
workflow. Production requires a separate owner decision. This section
authorizes reconciliation of an existing decision. Placement execution
requires the R4 profiles below.

Game's character-command consumer uses the existing environment-bound native
source identity to read the exact v2 intent under its original operation ID.
Game verifies the pending key's command, operation ID and source revision,
the canonical request bytes, and the retained receipt's source route. The v2
request and result bodies remain closed. The result schema is
`PublishCharacterCommandReceiptV2`, version **2**, with the World-transfer
members from the [Character Authority contract](../../OTERYN_GAME_CHARACTER_AUTHORITY_COMMANDS_V2.md#standard-world-transfer).
Fixtures in [fixtures/gpo-14-b](fixtures/gpo-14-b/) pin the read request,
bound intent, committed receipt and each release-eligible refusal as
canonical wire bytes. The containing Game Git commit pins the implementation
and fixtures.

The Character Authority takes the current recovery and node-incarnation
fences and the original issuer's operation lock. A committed result requires
the immutable World-move record and matching account, character, source and
destination Worlds, and resulting character revision. A terminal refusal
requires the immutable same-generation rejection and the absence of a move
under that operation. The existing unique receipt and operation lock fence
late execution under the original ID. Projection changes after the decision
leave the original receipt intact. Replay publishes its original bytes.

| Game observation | Reservation action in Platform | Retry |
| --- | --- | --- |
| Matching current-generation `COMMITTED` / `CHAR_CMD_OK` | Settle the charge or consume the reserved entitlement once. | Retry receipt ingestion or reconciliation by the original ID. |
| Matching current-generation `REJECTED` with a terminal code below | Release the reservation once. | Retry receipt ingestion or reconciliation by the original ID. |
| Missing, quarantined or older-generation receipt (`IssuedUnknown`) | Keep the reservation held. | Reconcile by original ID after recovery or on backoff. |
| Failed authority check or dependency read (`ReadFailed`) | Keep the reservation held. | Reconcile on backoff. |
| Invalid input or disabled publication (`NotIssued` by this read path) | Keep any listable intent's reservation held. | Correct the read binding or restore configuration and reconcile by original ID. |
| Conflicting binding or `CHAR_CMD_OPERATION_CONFLICT` | Keep the reservation held. | Investigate the conflicting evidence. |

Only the first two rows publish a receipt. The consumer logs internal read
outcomes without attaching them to the v2 wire. Platform verifies the
authenticated receipt against the original intent and its current recovery
generation under the reservation lock. It commits the receipt decision and
the Wallet or entitlement transition in one transaction using
operation-scoped ledger keys. The Game receipt contains no private payment
identifiers or prices. Timeout, receipt conflict, source-intent expiry and
later projections alone leave the hold in place.

Terminal refusal codes eligible for release are:

- `CHAR_CMD_ACCOUNT_NOT_ELIGIBLE`
- `CHAR_CMD_CHARACTER_IN_SESSION`
- `CHAR_CMD_CHARACTER_NOT_FOUND`
- `CHAR_CMD_CHARACTER_NOT_TRANSFERABLE`
- `CHAR_CMD_HOUSING_NOT_PREPARED`
- `CHAR_CMD_INTENT_EXPIRED`
- `CHAR_CMD_LIFECYCLE_CONFLICT`
- `CHAR_CMD_OWNER_MISMATCH`
- `CHAR_CMD_STALE_PRECONDITION`
- `CHAR_CMD_WORLD_NOT_ACCEPTED`

These are terminal for the original operation. An expired, malformed or
unsupported intent with no corresponding durable qualified rejection is
insufficient to release a published reservation. Settlement retries only
read and reconcile the original operation ID.

`platform.world_transfer_receipts_enabled` defaults to false and requires
`platform.services_v2_enabled`. When enabled, the v2 consumer reconciles
retained World decisions and cannot create one. The node's generic v2
service decision entry refuses fresh World movement as well. A v2 request
contains no R4 authorization or private commercial terms. Its receipt
qualifies only for the exact bound native intent and cannot authorize a
new panel move.

### Draft abandonment and recovery

Platform can abandon a draft only while holding the transfer-intent lock
and durably proving the executable intent was never listable. Abandonment
fences future publication and atomically releases the held reservation.
Publication records the ever-listable marker and the outbox handoff in the
same transaction under that lock.

After restore, Platform keeps the original debit or consumption and reopens
the original intent through the existing pending and exact-read routes. Game
processes the same canonical v2 intent under its current reconciled recovery
fence and node incarnation. A prior-generation receipt on its own keeps the
reservation pending. A surviving, unquarantined receipt gets a separate
successor attestation after Game rechecks the exact intent binding and the
presence or absence of its immutable World-move record.

The native `PublishWorldTransferRecoveryEvidenceV1` operation uses
`POST /internal/v1/game-auth/world-transfer-recovery/evidence` over the
same private Character command mTLS identity. It is an additional versioned
publication for recovery and leaves every member and byte of the original
v2 receipt intact. Its closed request is bounded by 2,048 bytes and contains
these members in order:

| Member | Type and meaning |
| --- | --- |
| `contract_version` | Integer `1`. |
| `operation` | String `PublishWorldTransferRecoveryEvidenceV1`. |
| `source_authority` | Character command source identity, matching the original receipt. |
| `operation_id` | Original UUIDv7 operation identity. |
| `current_recovery_generation` | Nonzero decimal uint64 string from Game's current fence, greater than the original receipt generation. |
| `recovery_event_id` | Current recovery event UUIDv7. |
| `intent_sha256` | Lowercase hexadecimal SHA-256 of the exact canonical original intent. |
| `original_receipt` | String containing the original canonical v2 receipt bytes. Its outcome identifies the retained move or durable no-effect decision. |

Platform verifies the transport identity and current recovery event and
generation, matches the exact original intent and prior receipt, and commits
the resulting decision under the original settlement lock. The HTTP 200
acknowledgement has exactly `contract_version` (integer `1`) and
`evidence_sha256` (lowercase hexadecimal SHA-256 of the exact request bytes).
Game retries missing or mismatched acknowledgements using the same evidence
while that recovery generation remains current. A receipt acknowledged by a
different generation cannot acknowledge this publication.

If both the original decision and movement are absent, Game can record a new
native v2 `CHAR_CMD_INTENT_EXPIRED` refusal under the original operation lock
once the original window has ended by both the Game clock and the current
recovery cut. This creates the durable late-execution fence in the same
transaction as the refusal. A live window, conflicting binding, uncertain
commit, or unverified recovery cut keeps the original operation pending.

A verified surviving move preserves the original settlement. When current
authoritative terminal evidence proves no effect survived and fences late
execution, Platform records one remedy keyed to the original operation and
proven generation. The original settlement lock prevents duplicate compensation
or funding both a compensation and a free replacement across generations.

`platform.world_transfer_recovery_enabled` defaults to false and requires
`platform.world_transfer_receipts_enabled`. Enable it in test, pre-production,
or staging only with a peer that accepts the successor publication and validates
the current restore event. Fixture pairs `world-recovery-committed*.json` and
`world-recovery-rejected*.json` pin the survivor publication and acknowledgement.
`world-recovery-lost-expired.json` pins the alternate current-generation v2
refusal when the original receipt and move are both absent.

## R4 placement execution

**ACCEPTED for test, pre-production and staging.** Operation
`character.transfer.placement`, version **1**, uses the
`oteryn.admin-control.v1` command envelope and permission
`game.player.transfer.placement`. Production requires a separate owner
decision. Both variants use the same Character Authority and R4 controls.
The result schema is `character.transfer.placement.result.schema.json`,
version **1**. The existing native World request and receipt stay closed.

### Request and approval

The operation parameters are closed and the target must contain matching
`account_ref`, `character_id` and source `world_id`. An optional
`node_id` selects the current source node. The parameters contain:

| Field | Meaning |
| --- | --- |
| `account_id`, `character_id` | Canonical UUIDv7 of the current owning account and character. |
| `expected_character_revision`, `expected_lifecycle_revision` | Positive decimal uint64 strings. The active lifecycle is fenced by the root revision in v1. Compare both with that revision. |
| `capacity_reservation_ref` | Canonical UUIDv7 of the Game placement permit. |
| `transfer_policy_revision` | Positive decimal uint64 string of the active Game transfer policy. |
| `transfer_operation_id` | Canonical UUIDv7 of the executable command. The dry run has its own operation and request IDs. |
| `authorization` | One closed authorization profile below. |
| `placement` | One closed placement variant below. |
| `preview_digest` | Absent or null for the dry run. The execution requires the Game preview digest. |

`authorization.profile` has two variants. `owner_consent` carries the
UUIDv7 `consent_ref` plus `owner_authenticated_at_ms`, `consented_at_ms`
and `consent_expires_at_ms` as integer Unix milliseconds. Authentication
must precede consent by less than five minutes. The consent window can
last up to 30 minutes and must cover the execution window.
`staff_repair` carries UUIDv7 `repair_decision_ref` and requires Game
control to enable case-bound repair. Both profiles require a nonempty
reason code, text and `ticket_ref`. Platform authenticates the current
owner, verifies consent or the repair decision against the exact intent,
and supplies those claims in the signed ADM request. The two staff
principals must be distinct from each other and the owner.

`placement.command` is `TransferCharacterWorld` with distinct canonical
UUIDv7 `expected_from_world_id` and `target_world_id`, or
`TransferCharacterChannel` with one canonical UUIDv7 `world_id` and
distinct canonical UUIDv7 `expected_from_channel_id` and
`target_channel_id`. Channel IDs are restricted to authorized staff
with both placement scopes. The operation routes to the source World's current ADM GameNode. The
Character Authority validates the exact remembered source Channel.

The requester takes a Game dry run with fresh step-up. The reviewing
admin steps up within five minutes before approval. The GPO-0 approval
evidence binds the executing operation ID, both staff identities,
authority revision and exact Game preview. Approval is less than 30
minutes old. The executing requester steps up again if the original
step-up is older than five minutes. In Game, the permission and grant for
each placement are checked under the same locked authority snapshot for
both staff principals. Each grant target equals the signed request
target plus `placement_world_id`, `placement_channel_id` (null for a World
decision) and `placement_profile` (the authorization profile). The
`placement_world_id` differs between the two World grants. The signed
`target.world_id` in each grant remains the source routing World.

Game control provisions capacity permits for the exact executable operation
and Game intent digest. A permit binds the account, character, source and
destination placement, current policy and recovery generation, and expiry.
Game checks live destination eligibility at preview and execution.
The permit reserves one Game placement effect. Later login remains
subject to live destination admission policy and capacity. The purchase
and Wallet details remain private to Platform.

### Game preview and execution receipt

A successful dry run returns `succeeded` with `dry_run_preview` and no
public result. The Game preview digest binds the signed intent, recovery
generation, source custody generation, destination assignment and policy
fence, current character lease generation and prospective result. The
effect entry gives the character ID and before/after character revision.
The dry run records a preview and receipt without consuming the permit or
changing placement.

At commit, Character Authority fences fresh admission, reconnect and
transport handoff under the normal admission and account locks. It
requires durable offline status, active ownership, current revisions
and account eligibility. The World variant applies the existing transfer
cooldown, World rules and source-obligation checks, updates progression
and projections and rebinds the offline admission guard. The Channel
variant checks the remembered source Channel and normal switch restrictions
and updates progression and projections. It commits the selected Channel
for the next fresh admission. The admission receipt consumes that selection
only when the admitted World and Channel match and all normal admission
checks pass. The native World path refuses to move a character with an
unconsumed Channel placement.

A successful execution returns `succeeded` with a result, Game ledger ID
and completion time. There is no intermediate progress response. The
closed result contains `account_id`, `character_id`, decimal-string
`character_revision`, `projection_epoch`, `projection_revision`,
`recovery_generation` and `placement`. The World result placement
contains `command`, `from_world_id` and `world_id`. The Channel result
placement contains `command`, `world_id`, `from_channel_id` and
`channel_id`. The root, transition, permit consumption, authorization audit
and Game receipt commit or roll back together. Durable replay of the same
registered delivery returns the original receipt. Reuse with a different
intent fails with `ADM_IDEMPOTENCY_CONFLICT`.

| Refusal | Retryability and meaning |
| --- | --- |
| `ADM_UNKNOWN_OPERATION` | False. Operation is unavailable or version is unsupported. |
| `ADM_SIGNER_UNTRUSTED`, `ADM_BAD_SIGNATURE`, `ADM_REPLAY` | False. Signer, signature or delivery authentication failed. |
| `ADM_INVALID_PARAMS`, `ADM_LIMIT_EXCEEDED` | False. Invalid shape, binding or size. |
| `ADM_RISK_CLASS_MISMATCH`, `ADM_CONTROL_MISSING`, `ADM_FORBIDDEN` | False. Required step-up, case, approvals, policy or coverage is absent. |
| `ADM_EXPIRED` | False. The execution or consent window ended. |
| `ADM_PREVIEW_STALE` | False. Current state no longer reproduces the approved preview. |
| `ADM_IDEMPOTENCY_CONFLICT` | False. Conflicting operation, delivery or intent binding. |
| `ADM_TARGET_NOT_FOUND` | False. Selected route, character or owner binding failed. |
| `ADM_PRECONDITION_FAILED` | False. Offline, capacity, obligations, eligibility, policy or transfer preconditions failed. |
| `ADM_TARGET_UNAVAILABLE`, `ADM_BUSY`, `ADM_INTERNAL` | True. Reconcile the original operation first. |
| `ADM_AGENT_SUPERSEDED` | False for that route epoch. Reconcile through the current owner. |

### Placement reservation settlement

Platform verifies GPO-0's signed effect ledger evidence and current agent
ownership before settling a matching execution receipt. The result's
recovery generation must match Game's current recovery generation. Match
issuer, original operation, intent digest, projection and placement to
the held reservation. A dry-run receipt never settles a reservation.
Release only after Game's authoritative closed no-effect attempt fences
that exact publication and logical placement from executing. Treat a refusal returned without
that evidence, read failure, uncertain delivery, superseded and
unreconciled restore as pending. Platform retries by reading the original
operation and never resubmits the move. Game records no private Wallet
charge, entitlement ID or amount. Use the reservation and recovery rules in
[Panel proposed Game operations §1](https://github.com/Oteryn/Oteryn-Platform/blob/ebc8a14d5e4ddee046f5994f13d4e7068c4bddd7/docs/contracts/PANEL_PROPOSED_GAME_OPERATIONS.md#1-character-world-or-channel-transfer).

### Placement settlement after restore

The Game control entry point `reconcile_placement_settlement` takes the
exact original signed execution envelope, the trusted original signer,
the original issuer and the current route owner, epoch and admitted
recovery generation. Game control resolves the keys from environment
trust. The return is signed separately as
`oteryn.character-placement-settlement.v1`. The evidence contains
`contract`, `issuer`, `admin_operation_id`, `request_id`, `intent_digest`,
`current_agent_id`, `current_owner_epoch`, `recovery_generation`
(decimal string), `recovery_event_id` and a closed `outcome`. The outcome
contains `status` (`committed` or `no_effect`) and its corresponding
original node receipt or no-effect receipt. Platform verifies the
current result signer, route epoch and recovery event against Game trust.

Game verifies the retained placement transition and its exact receipt
before reattesting a surviving effect. The node receipt retains its
original generation and bytes. Game can reattest a closed attempt when
there is no contradictory receipt or transition. When the original
attempt and effect are missing after restore, Game only seals the
original intent after both the admitted recovery cut and the Game
clock pass the execution deadline. That cut persists a stop under the
same operation lock as the placement writer. Missing or contradictory
evidence and live windows keep reconciliation pending. Subsequent
generations can reattest the same stop. Platform retains the original
settlement and makes any remedy choice once under the original
reservation lock. The recovery fixtures carry the unchanged original
receipts alongside the successor proof.

### Enablement and fixtures

Game control enables the selected profiles through
`game_character_replace_placement_policy(environment, revision, owner_consent, staff_repair)`
with a higher policy revision. The initial policy enables neither profile.
Game control inserts the exact permit into `game_character_placement_reservations`
before preview. The permit covers Game placement at commit. Platform retains
ownership of the private paid reservation and all balance or entitlement
writes. The agent advertises the operation only under its configured R4
policy and node route. Provision GPO-0 trust, effect ownership, preview and
approval authority before enabling the policy. The Game owner requires an
authority snapshot, a placement permit and an admitted Character recovery fence. World obligations follow
the existing Character Service rules. Bazaar custody integration depends on
the Bazaar contract acceptance in GPO-14a.

The [placement fixtures](fixtures/gpo-14-b/) use the `placement-` prefix.
They include signed dry-run and execution requests, signed result envelopes,
canonical preview artifacts, refusal envelopes and Game ledger evidence.
The fixtures and executor are pinned at Game commit `79b321ed944c1b1e9e3692f8a92ffb6bf15dbca9`.
The fixture directory has Git tree `2876f3254d889438b4b8bde0668e646c49bdcfae`.
