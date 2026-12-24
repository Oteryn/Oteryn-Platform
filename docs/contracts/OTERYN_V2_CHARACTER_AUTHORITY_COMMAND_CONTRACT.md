# Oteryn-v2 Character Authority Command / Result Contract

## Status

`ACCEPTED PLATFORM CONSUMER / ORCHESTRATION ARCHITECTURE CONTRACT — OTERYN-V2 TRANSPORT AND RUNTIME IMPLEMENTATION DEFERRED`

This contract defines the semantic boundary that Oteryn Platform must use when orchestrating native character mutations owned by Oteryn-v2 Character Authority.

It does **not** define or authorize the Oteryn-v2 transport, endpoint, IDL, encoding, persistence schema, internal transaction/locking algorithm, command queue implementation, worker framework, deployment, product activation or production cutover.

## Authority

This contract is subordinate to accepted ADR 0030 and ADR 0031.

For the native target:

- Oteryn Platform owns authenticated Account Center/portal UX, Platform authorization, security/business/product gates, orchestration/saga state, notifications, audit and Platform-owned projections/preferences;
- Oteryn-v2 Character Authority owns canonical `CharacterId`, current `AccountId <-> CharacterId` ownership, authoritative character lifecycle/game-state eligibility, mutation execution and authoritative mutation outcome;
- Platform operation rows, caches, public projections and historical legacy engine rows never prove current ownership or successful native mutation;
- direct/shared SQL, `canary_account_id`, `canary_player_id` and operation-specific legacy engine write principals remain `Legacy Engine Compatibility` only.

A Platform command authorizes an **attempt to perform one semantic mutation**. It does not transfer game-domain authority to Platform.

## Scope

The shared semantic contract applies to these command profiles:

1. create character;
2. rename character;
3. schedule deletion;
4. cancel/restore deletion;
5. finalize deletion when the accepted native lifecycle requires an explicit command;
6. world/channel transfer only if that product capability is separately adopted;
7. account/Bazaar ownership transfer as a higher-risk profile subordinate to the Bazaar/commercial saga.

The common envelope does not make every listed profile automatically enabled or product-approved.

## Common semantic command envelope

The exact wire field names are deliberately deferred. Every accepted native implementation must preserve the following semantics.

```text
CharacterCommand
  operation_id
  command_family
  command_semantic_version
  authoritative_subject_scope
    AccountId
    CharacterId?                 # absent before create result
    WorldId / ChannelId?         # only when applicable
  intent
  precondition_evidence?         # advisory/optimistic, never final authority
  platform_policy_revision?      # Platform-owned business/security context
  correlation / causation context
```

### `operation_id`

`operation_id` is a stable Platform-issued identifier for **one semantic mutation attempt**.

Rules:

- all retries of the same semantic attempt reuse the same `operation_id`;
- retrying with a new `operation_id` is a new mutation attempt and must not be used merely because a response was lost;
- Oteryn-v2 must deduplicate or otherwise deterministically resolve repeated delivery of the same operation identity;
- the operation identity is scoped strongly enough that one command family/semantic payload cannot collide with another;
- reuse of one `operation_id` with a materially different command family, subject or intent must fail closed as an operation-identity conflict;
- `operation_id` is not an authentication credential and must not be treated as one.

The exact UUID/version/encoding belongs to the eventual producer contract. Stability and uniqueness semantics do not.

### Command family and semantic version

Every command identifies its semantic family and compatible semantic version.

A consumer or producer must not silently reinterpret the same command version with incompatible meaning. Breaking changes require a new semantic version or a separately negotiated compatible contract.

Transport/API versioning and command semantic versioning may evolve independently.

Versions are per command family. Create is at version 2 (`CreateCharacter` intent `contract_version` 2, see *1. Create character*); create v1 is retired. Every other command family keeps its versions and bytes unchanged: `TransferCharacterOwnership` intents stay v1, and the deletion and rename services keep their own intent and receipt versions on their own path. On the create/transfer route, the pending and read envelopes and the receipts, including the create receipt, remain v1.

### Canonical subject identity

Native command identity uses accepted canonical identifiers:

- `AccountId` from Platform identity authority;
- game-owned `CharacterId` after character creation;
- canonical Platform-issued `WorldId` / `ChannelId` when topology context is required.

Rules:

- browser-supplied identifiers are request input only and never establish authorization;
- Platform resolves/authorizes the initiating Identity to the applicable canonical AccountId server-side;
- Oteryn-v2 revalidates current AccountId↔CharacterId ownership before executing an owner-scoped mutation;
- Legacy engine numeric IDs may be carried only inside an explicitly named compatibility adapter and never become native authority;
- display name is mutable presentation data, not stable command identity.

### Intent payload

The intent contains only the business/game-domain facts required by the specific command profile.

The intent must not contain a copied character blob, hidden game state, credentials or arbitrary client-controlled server state.

The command profile defines which intent facts are required. Exact wire fields remain deferred.

### Preconditions and revisions

Platform may include known revision/precondition evidence to detect stale requests early, for example known ownership/lifecycle/topology/policy revision.

Such evidence is **optimistic evidence**, not final authority.

Oteryn-v2 must still revalidate current authoritative ownership, lifecycle and game-state eligibility at execution time. A stale Platform snapshot cannot force the game domain to honor an obsolete state.

## Platform pre-submit gates

Before issuing a native character mutation, Platform must establish the Platform-owned gates applicable to that product flow, including:

- authenticated Identity;
- object-level authorization to the intended AccountId/CharacterId relationship using accepted authority, not browser input alone;
- CSRF/rate-limit/recent-MFA policy where the product requires it;
- Platform business/product/entitlement/cooldown policy;
- mutually exclusive Platform workflow state such as Bazaar settlement, another pending service or an already terminal operation;
- canonical topology validation for Platform-owned WorldId/ChannelId policy when applicable.

A Platform-owned business denial should normally stop before sending a game command. It is not evidence that the game domain would also reject the mutation.

## Oteryn-v2 execution authority

For every received command Oteryn-v2 remains responsible for authoritative game-domain revalidation and execution, including as applicable:

- current AccountId↔CharacterId ownership;
- character existence and lifecycle state;
- current gameplay/session state when it affects eligibility;
- game-owned uniqueness/name rules;
- game-owned placement/world membership;
- guild/house/market/mail/depot/quest or other gameplay obligations when the command profile says they affect eligibility;
- concurrency with another mutation of the same character;
- authoritative transaction/locking/fencing needed to make the mutation safe.

Platform must not duplicate these checks by reading stale game persistence and then treat them as authoritative.

## Result / receipt semantics

A command must produce, or later be reconcilable to, a durable game-authoritative operation outcome.

The exact representation is deferred, but the semantic result must bind at least:

```text
CharacterCommandResult
  operation_id
  command_family
  command_semantic_version
  outcome_state
  authoritative_subject_identity
  authoritative_result_facts?     # only fields owned by this command
  authoritative_result_revision?  # comparable/reconcilable producer evidence
  rejection?                      # typed when terminally rejected
  recorded/effective semantics?   # when meaningful to the command profile
```

## Outcome state machine

The producer contract must make terminal versus non-terminal semantics explicit.

### `COMPLETED`

Terminal authoritative result. The mutation represented by the operation identity is durably committed under game authority.

A completed result must contain enough authoritative result facts for Platform to update the user-visible saga and to trigger/reconcile downstream projections without inventing facts.

### `REJECTED`

Terminal authoritative result for this operation identity: the requested mutation did not complete and the producer guarantees that this operation identity will not later commit the mutation.

A rejection carries an approved typed reason and must not leak unnecessary private gameplay state.

After a terminal `REJECTED`, the same `operation_id` remains terminal and exact retries return/reconcile to that rejection. A later user/business decision to attempt the mutation again is a **new semantic attempt** and therefore uses a new operation identity after Platform re-runs all current gates.

### `ACCEPTED_PENDING`

Optional non-terminal result for implementations that legitimately execute asynchronously.

It means the game authority has accepted responsibility for the operation identity, **not** that the mutation completed. Platform remains pending/reconciling until a terminal result is observed.

### `RETRYABLE_PENDING`

Optional non-terminal producer result for a transient condition where the producer cannot yet return a terminal result but retains/requires the same operation identity.

Rules:

- it is not a terminal `REJECTED`;
- Platform retries/reconciles the **same** operation identity according to bounded operational policy;
- it cannot authorize a new operation identity while the original operation remains capable of completing;
- the producer must eventually make the operation terminal or expose durable operational escalation/reconciliation state.

A producer may represent this condition using a different machine code/state, but it must preserve these semantics.

### Platform-local `AMBIGUOUS`

`AMBIGUOUS` is a Platform orchestration state, not a game success/failure result.

It is entered when Platform cannot know whether the game authority received/committed the operation, for example timeout, connection loss or response loss.

Platform must reconcile by the same `operation_id`. It must not fabricate completion, rejection or issue a different semantic mutation merely to obtain certainty.

## Typed terminal rejection taxonomy

The final producer contract may use different machine codes, but terminal `REJECTED` outcomes must preserve enough structure for Platform to distinguish at least the following semantic categories where applicable:

- `invalid_command` — malformed/unsupported intent or semantic version and producer guarantees no mutation can later commit under this operation;
- `ownership_mismatch` — current authoritative AccountId↔CharacterId relation does not authorize the mutation;
- `character_not_found_or_not_applicable` — subject no longer exists or the command cannot apply, without leaking private existence where policy forbids it;
- `stale_precondition` — optimistic revision/precondition no longer matches;
- `lifecycle_conflict` — deletion/restore/rename/transfer state conflicts;
- `session_conflict` — current gameplay/admission/session state blocks the operation;
- `name_conflict_or_policy` — game-owned create/rename name rules reject the intent;
- `topology_or_placement_conflict` — destination/source placement is invalid for a transfer profile;
- `operation_identity_conflict` — same operation identity was reused with incompatible semantics;
- `capability_not_supported` — command profile/version is not supported by the target authority;
- `non_retryable_internal_failure` — terminal producer failure **only when** the producer guarantees the mutation did not and cannot later commit under this operation identity.

Platform-owned product/business-policy denial is separately represented in Platform orchestration and should not be misreported as a game-domain rejection unless the game contract also owns that policy.

## Non-terminal / transport failure taxonomy

These classes must not be collapsed into terminal `REJECTED` unless the producer can prove terminal no-commit semantics:

- `authentication_or_service_authority_failed` — transport/service authority failed before a privileged mutation could be accepted; exact behavior belongs to the transport security contract;
- `dependency_unavailable` — an authoritative dependency cannot safely answer and operation terminality is not proven;
- `retryable_internal_failure` — transient producer failure represented as `RETRYABLE_PENDING`, `ACCEPTED_PENDING`, transport failure or another explicitly non-terminal/reconcilable state.

If any failure occurs after the producer may have accepted or committed the command, Platform treats the result as pending/ambiguous and reconciles the same operation identity.

This distinction prevents both failure modes:

- looping forever on a terminal operation identity while pretending it is retryable; and
- minting a second operation identity while the first operation may still commit.

## Idempotency and conflicting reuse

The command boundary assumes at-least-once request delivery is possible.

For one `operation_id`:

- first accepted command establishes the semantic fingerprint for that operation;
- an exact semantic retry returns/reconciles to the same authoritative operation outcome or current non-terminal state;
- duplicate delivery cannot create a second character, second rename, second deletion schedule, second transfer or second ownership transfer;
- a materially different payload under the same operation identity fails closed;
- a retry after ambiguous transport failure reuses the same identity;
- Platform must retain enough local operation metadata to know which semantic request an operation ID represented.

Exactly-once network delivery is **not** assumed.

## Reconciliation contract

Every command implementation must provide an authoritative way to reconcile an operation identity or equivalent durable command state.

The exact query/API/event mechanism is deferred.

Required semantics:

```text
submit operation_id X
  -> COMPLETED                    => terminal success
  -> REJECTED                     => terminal rejection; X stays terminal
  -> ACCEPTED_PENDING             => reconcile X
  -> RETRYABLE_PENDING            => retry/reconcile X under bounded policy
  -> timeout / transport loss     => Platform state AMBIGUOUS
                                     reconcile X
                                     never mint X2 as a blind replacement
```

A reconciliation response that means "operation not found" is not automatically permission to mint a new operation unless the producer contract guarantees that the original operation can no longer appear later. Retrying the **same** operation identity remains the safe default while terminality is uncertain.

Platform may additionally reconcile authoritative current character state, but state comparison alone must not erase the operation receipt when durable operation history is required for audit/business recovery.

After a Game restore, Platform reopens affected operations by recovery generation and acknowledges Game's restore notice as defined in `OTERYN_V2_GAME_RESTORE_RECONCILIATION_CONTRACT.md`.

## Concurrency and mutual exclusion

No distributed ACID transaction between Platform persistence and Oteryn-v2 persistence is assumed.

The game authority must serialize, fence, version-check or otherwise safely resolve conflicting character mutations under its own persistence model.

At minimum future implementations must prove deterministic behavior for relevant races among:

- rename vs rename;
- rename vs schedule deletion;
- schedule deletion vs restore/cancel;
- finalize deletion vs restore/cancel;
- transfer vs rename/delete/restore;
- ownership transfer/Bazaar settlement vs other character mutations;
- any mutation vs active gameplay/session state when the product contract disallows it.

Platform may add stricter workflow exclusion before submission, but authoritative game-state races are resolved by Oteryn-v2 and returned as a typed result/conflict.

## Command profiles

### 1. Create character

Authoritative mutation owner: Oteryn-v2 Character Authority.

Native request identity:

- canonical `AccountId`;
- no authoritative CharacterId exists yet;
- stable Platform `operation_id`;
- accepted creation intent required by the future native product/game contract.

Oteryn-v2 revalidates account/game creation eligibility and game-owned naming/character rules.

`COMPLETED` must return the newly minted canonical game-owned `CharacterId` plus the authoritative initial public/account facts explicitly owned by the creation result.

Duplicate retry of the same operation cannot create a second character.

Public/account projections update from authoritative result/source projections; a Platform placeholder ID must never become CharacterId.

#### Create intent v2 (Issue #1937)

A World whose creation policy is `REQUIRED`, or that has none, takes the vocation at character creation. A World whose policy is `FORBIDDEN` leaves the choice to the game and uses create intent v3 (below).

The create intent is canonical JSON with these members, in this order:

```text
contract_version     2 (unsigned integer)
command              "CreateCharacter"
variant              "PLATFORM_USER_CREATE"
issuer_authority
issuer_decision_id
source_revision
operation_id
account_id
target_world_id
requested_name
requested_sex        "Female" | "Male"
requested_vocation   "Knight" | "Paladin" | "Sorcerer" | "Druid" | "Monk"
issued_at_source
expires_at_source
audience
```

These are the v1 members, with `requested_sex` and then `requested_vocation` inserted right after `requested_name`. Both values are case-sensitive strings from the closed sets above. They have no default and no numeric form. A body with a missing, extra, reordered or differently cased member is invalid. The consumer decodes it with unknown fields denied, and its canonical re-encoding must equal the body.

- Platform produces v2 whenever the create carries a vocation. Both values are part of the immutable intent binding, so a retry of the same submission with another sex or vocation is an identity conflict.
- Create v1 is retired. A v1 create intent that Platform stored before this change and that is still pending fails closed. `pending` does not list it, and `read` answers 404 for it, so Game never receives a v1 create after this change. The row stays pending until it is reconciled. A v1 receipt for it is still accepted, because Game may have read it before the change.
- The receipt is unchanged: `PublishCharacterCommandReceiptV1`. It does not echo sex or vocation.
- Game consumer agreement (Game server lane, 2026-11-17): at `Oteryn/Oteryn-Game@e2152d050038cecdb3728c222af2ac184e1cac5a`, the consumer `crates/gameplay/durability/src/durability/character_command.rs` (`CreateWire`, lines 60-78, `deny_unknown_fields`, strict member order) pins create v1 at line 124. It moves to v2 in its own change. Until that change is deployed, the Game consumer does not accept a v2 create, so the Platform create flags stay off.
- Vectors: `docs/contracts/fixtures/character-create-v2/`, checked byte for byte by `portal-rs/crates/characters/src/commands/create_v2_tests.rs`.

#### Create intent v3 and the World creation policy

Owner decision 2026-12-24: the player chooses the vocation in the game. Proposed on the Game side in `docs/contracts/OTERYN_GAME_CHARACTER_VOCATIONLESS_CREATION_V1_PROPOSAL.md` at `Oteryn/Oteryn-Game@a0f8b2d8e0f7709ce6f90001fe57b7019f89c9b6`. The Platform side is behind `OTERYN_CHARACTER_CREATE_VOCATIONLESS_ENABLED` (default off) and stays off until the deployed Game accepts it.

- Create v3 is create v2 with `contract_version` 3 and without `requested_vocation`. Absence is the only spelling: a null, empty or `None` value is invalid. v2 stays valid.
- An operation is served in the version it was issued in and never converted. The same submission re-issued in the other version is an identity conflict.
- `POST /internal/v1/game-auth/character-commands/world-policy` lets Game tell Platform which mode a World uses, in this member order:

```json
{"contract_version":1,"operation":"PublishWorldCreationPolicyV1","source_authority":"oteryn:character-authority:primary","world_id":"01934f10-7c02-7001-805b-3b1122334401","vocation_at_creation":"FORBIDDEN","policy_revision":"2","observed_at":"1790000000"}
```

- `vocation_at_creation` is `REQUIRED` or `FORBIDDEN`. A higher `policy_revision` replaces the held policy. The same revision with the same value succeeds without a change. A lower revision, or the same revision with another value, is `409`. An unknown World is `404` and a malformed body is `400`. Success is `{"contract_version":1,"result":"accepted","world_id":"…","policy_revision":"2"}`. The `409` body names the held revision, `{"contract_version":1,"result":"conflict","world_id":"…","policy_revision":"7"}`, so a restored Game can raise its own above it and publish again.
- Until the choice is made, Game refuses a Bazaar listing and a World transfer of the character with the existing `CHAR_CMD_CHARACTER_NOT_TRANSFERABLE`.
- The policy only keeps Platform forms in step. Game decides each create itself and may answer the final result code `CHAR_CMD_VOCATION_MODE_MISMATCH` (create only). The player then starts a new creation with the matching form.
- Rollback, in this order: Game publishes `REQUIRED` for every World and Platform holds it; Platform stops issuing create v3 and bootstrap v5; 300 seconds pass, the longest life of an intent; Game stops the publisher; the older Game starts.
- Vectors: `docs/contracts/fixtures/character-create-v3/`, checked byte for byte by `portal-rs/crates/characters/src/commands/create_v3_tests.rs`.

### 2. Rename character

Authoritative mutation owner: Oteryn-v2 Character Authority.

Request semantics include:

- canonical `AccountId`;
- canonical `CharacterId`;
- stable operation identity;
- requested new name intent;
- optional optimistic current-name/lifecycle revision evidence.

Oteryn-v2 owns final name eligibility/uniqueness and current lifecycle/session eligibility.

`COMPLETED` should expose enough authoritative old/new-name/result revision facts for Platform saga/history reconciliation without making Platform the name registry.

Public search/profile/guild/Bazaar presentation reconciliation follows `OTERYN_V2_PUBLIC_GAME_DATA_PROJECTION_CONTRACT.md`; stale search state cannot reserve or preserve authority over a name.

### 3. Schedule deletion

Authoritative mutation owner: Oteryn-v2 Character Authority.

Request identifies the current AccountId/CharacterId and the stable operation. Platform may carry its accepted user confirmation/business policy revision, but the game owns lifecycle eligibility and actual deletion state.

`COMPLETED` must expose the authoritative resulting lifecycle state and effective/grace/finalization semantics only if the native lifecycle contract actually supports them.

Platform must not invent a deletion deadline from a compatibility-era legacy engine timestamp rule.

Public/account presentation updates only after authoritative lifecycle/result evidence and under the projection/privacy contracts.

### 4. Cancel / restore deletion

Authoritative mutation owner: Oteryn-v2 Character Authority.

The command reuses canonical AccountId/CharacterId and a new stable operation identity for the restore/cancel semantic attempt. It may reference the prior schedule operation when useful, but current authoritative lifecycle state controls.

`COMPLETED` establishes the authoritative restored/cancelled lifecycle outcome. Repeated delivery cannot perform multiple transitions.

A restore request racing finalization must return a deterministic terminal or reconcilable outcome; Platform cannot assume the earlier UI-visible grace state is still current.

### 5. Finalize deletion

This profile exists only if the accepted native lifecycle makes finalization an explicit external command.

The common contract does **not** require Platform to drive deletion finalization. Oteryn-v2 may own automatic finalization internally.

If an explicit command exists, Oteryn-v2 must revalidate that finalization is currently allowed and must serialize it against restore/cancel and other character operations. `COMPLETED` must provide an authoritative tombstone/finalization result suitable for Platform cleanup/reconciliation.

### 6. World / channel transfer

This profile is **capability-gated** by Issue #320 and a separate product decision. Its presence here does not approve world transfer.

When adopted:

- Platform supplies canonical source/destination `WorldId`/`ChannelId` policy context as applicable;
- Oteryn-v2 owns current authoritative placement, transfer eligibility and mutation;
- Platform topology projections do not prove the character can be moved;
- Oteryn-v2 revalidates game-owned houses/guilds/market/depot/quest/world-specific obligations defined by the future transfer product contract;
- `COMPLETED` returns authoritative resulting placement using canonical identifiers;
- timeout after potential commit enters reconciliation by operation identity.

No legacy engine world column or numeric channel ID defines native capability semantics.

### 7. Account / Bazaar ownership transfer

This is a higher-risk profile subordinate to the Character Bazaar/commercial saga and preserves the accepted transfer-before-wallet-settlement ordering in `CHARACTER_TRANSFER_CONTRACT.md`.

Platform owns commercial eligibility, listing/auction/buy-now workflow, wallet reservation/settlement policy and the decision to request ownership transfer only after the commercial saga reaches its permitted handoff point.

Oteryn-v2 owns the authoritative CharacterId ownership mutation.

The command must bind:

- stable Platform operation identity;
- canonical `CharacterId`;
- expected current source `AccountId`;
- canonical destination `AccountId` authorized by the eligible Platform commercial flow;
- accepted correlation to the Platform commercial operation without exposing secrets/payment payloads.

Oteryn-v2 revalidates current ownership and game-state transfer eligibility.

The required saga ordering is:

```text
Platform settlement-pending / funds remain reserved
  -> submit authoritative CharacterId ownership transfer
  -> COMPLETED ownership result from Oteryn-v2
  -> Platform wallet settlement using its existing idempotency keys
  -> commercial saga completed
```

Rules:

- wallet debit/credit settlement must not occur merely because the game transfer command was submitted or became ambiguous;
- timeout/response loss after transfer submission keeps funds reserved and the Platform saga pending/recovery-required until the same game operation identity is reconciled;
- a terminal game `REJECTED` means wallet settlement for that transfer must not execute and the owning Bazaar contract decides reservation release/cancellation behavior;
- after game `COMPLETED`, a later wallet-settlement timeout is reconciled through the wallet's own append-only/idempotency evidence and must not re-run the game ownership transfer;
- wallet settlement or a Platform sale row is never proof that game ownership moved.

This preserves the existing invariant: **authoritative ownership transfer precedes wallet settlement**.

## Platform saga state

Platform may persist bounded orchestration state such as:

- immutable Platform operation/public identifier;
- authenticated Identity reference and canonical AccountId;
- canonical CharacterId when it exists;
- command family/version and a semantic request fingerprint;
- Platform policy/business revision;
- pending/completed/rejected/recovery-required state;
- authoritative receipt/result reference and bounded typed failure category;
- timestamps only where they are Platform-owned or supplied by authoritative result;
- reconciliation counters/metadata appropriate to operations policy;
- privacy-safe audit and notification metadata.

Such state never becomes game-domain ownership/lifecycle authority.

## Downstream projections and privacy

Character mutations frequently affect public/account read models. The command channel does not create a second projection pipeline.

Rules:

- user-visible Platform saga state may update directly from the authoritative command result;
- public character/search/ranking/activity/guild/presence state reconciles through `OTERYN_V2_PUBLIC_GAME_DATA_PROJECTION_CONTRACT.md` or another accepted source projection owned by that domain;
- Platform may use the authoritative command result as bounded reconciliation evidence where the projection contract allows it, but it must not fabricate unrelated public game facts;
- restrictive Platform privacy decisions remain an independent upper bound over fresh game facts;
- a rename/delete/restore/transfer result must trigger or eventually reconcile every affected Platform index/cache/search surface by stable identity;
- stale projections cannot reverse a newer authoritative mutation or a newer privacy deny.

## Security boundary

The future transport must provide service-to-service authentication and authorization appropriate to a privileged mutation channel.

At minimum implementation must define and test:

- authenticated producer/consumer identity;
- audience/scope restriction;
- replay/deduplication behavior in addition to operation idempotency;
- request size/schema validation;
- command semantic-version validation;
- authorization failure before privileged mutation;
- secret/token redaction;
- correlation/audit without full sensitive payload logging;
- rate/abuse controls appropriate to the caller and command family.

This contract deliberately does not choose mTLS, signed tokens, message signatures or another primitive.

## Observability

Future implementations should expose bounded metrics/traces for:

- command family and semantic version;
- accepted/completed/rejected/pending outcomes;
- operation duplicate/replay/conflicting-reuse counts;
- reconciliation age and ambiguous-operation backlog;
- typed conflict/rejection classes;
- projection reconciliation lag after completed mutations.

Logs must not contain credentials, bearer tokens, voucher/payment payloads or unnecessary private gameplay state.

## Legacy Engine Compatibility

Existing legacy engine mutation/read contracts remain useful only inside explicitly named compatibility or migration tasks.

Rules:

- Legacy engine direct SQL cannot implement this native semantic contract by implication;
- `canary_account_id`, `canary_player_id` and legacy engine numeric world/channel IDs remain adapter details;
- a compatibility path must name the remaining consumer, exact privileges, rollback and removal gate;
- do not run native and legacy mutation paths concurrently for the same semantic operation without an explicit cutover/fencing design;
- legacy fallback after a native command becomes ambiguous is forbidden because it could create a second authority/mutation;
- migration must prove native producer/consumer idempotency and reconciliation before disabling the legacy operation.

## Versioning and compatibility

Breaking semantic changes require explicit contract revision when changing any of:

- ownership/authority split;
- canonical identity meaning;
- operation identity/idempotency semantics;
- terminal outcome meaning;
- reconciliation guarantees;
- conflicting-reuse behavior;
- typed conflict classes required by Platform recovery;
- per-command authoritative result facts.

Wire evolution is allowed when these semantics remain compatible.

## Rollout and rollback

Native mutation rollout is per command family, not one global flag.

Before one family cuts over:

1. accepted Oteryn-v2 producer/consumer semantic mapping exists;
2. canonical identity mapping is proven;
3. stable operation identity and duplicate/conflicting-reuse tests pass;
4. typed terminal/non-terminal/ambiguous/reconciliation behavior passes;
5. cross-command concurrency cases pass;
6. Platform saga and downstream projection reconciliation pass;
7. legacy consumer inventory/removal gate is known;
8. rollback does not require replaying an uncertain mutation through a second authority.

Rollback may route **new** operations back to a proven compatibility path only when the cutover design says that is safe. An already submitted native operation must first reach a reconciled terminal state or an explicitly proven cancellation/fencing state.

## Validation requirements for later runtime implementation

At minimum every implemented command family must prove on exact producer/consumer revisions:

1. server-side owner authorization and foreign-object denial;
2. canonical identity validation;
3. duplicate same-operation replay produces one mutation/result;
4. same operation identity with changed intent fails closed;
5. timeout before receive, during execution and after commit all reconcile deterministically;
6. terminal rejection versus retryable/non-terminal failure uses deterministic operation-identity semantics;
7. stale ownership/lifecycle precondition is rejected or reconciled safely;
8. relevant concurrent command races produce one coherent authoritative state;
9. gameplay/session conflicts behave according to the command profile;
10. Platform saga never advances from ambiguous transport state as if completed;
11. Bazaar transfer proves game ownership transfer before wallet settlement, and wallet reconciliation cannot replay the game transfer;
12. downstream projection/search/cache reconciliation follows the accepted projection/privacy contracts;
13. rollback/cutover cannot double-apply one semantic operation;
14. logs/audit omit secrets and unnecessary private state.

User-facing implementations additionally require the product-specific EN/PL and zero-retry browser/E2E evidence owned by Issues #317/#319/#320 or their successors.

## Deferred details

Still intentionally `UNKNOWN` / external authority:

- exact Oteryn-v2 service/module name for Character Authority;
- exact transport/endpoint/IDL/serialization;
- exact operation identifier encoding;
- exact result persistence/retention mechanism;
- exact query/event used for reconciliation;
- exact game-internal transaction, locking and serialization strategy;
- exact name/lifecycle/world-transfer product policies;
- exact automatic-vs-explicit deletion finalization behavior;
- exact world-transfer capability adoption;
- exact staging/production rollout topology.

These unknowns do not allow Platform to fail open, invent game state or fall back to direct native game-table mutation.

## Non-authorization

This contract authorizes no:

- Laravel runtime implementation;
- Platform database migration;
- Oteryn-v2 or legacy engine repository write;
- command endpoint or message-broker deployment;
- deletion/rename/world-transfer product activation;
- Character Bazaar ownership-transfer cutover;
- payment/entitlement activation;
- staging or production mutation.

## References

- ADR 0030 — Native Character Portfolio / Account Center v2
- ADR 0031 — Native Oteryn-v2 Integration vs Legacy Engine Compatibility
- `docs/architecture/character-lifecycle/NATIVE_CHARACTER_LIFECYCLE_AUTHORITY.md`
- `docs/contracts/OTERYN_V2_PUBLIC_GAME_DATA_PROJECTION_CONTRACT.md`
- `docs/contracts/CHARACTER_TRANSFER_CONTRACT.md` — accepted transfer-before-wallet-settlement saga ordering for the current Bazaar boundary
- Issue #919 — focused shared command/result architecture owner
- Issues #317, #319, #320 — product-specific lifecycle consumers
