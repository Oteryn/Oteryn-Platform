# Oteryn-v2 character world transfer amendment (2026-11-29)

## Revision 2026-12-08

Revised the offline World transfer, rev 2 command and recovery rules, activation gates, and qualification requirements. Game review: Oteryn-Game#1622 comment 7513533574, Game staging d913eed2b3df70fa7659a34c9b5afe1d76a2309f.

## Revision 2026-12-09

Addresses Game review `6b19b129` against Game staging `1a1e671f445532d2458506f87ffd136c448d272a`. The earlier design acceptance applies to rev 3. Game re-reviews this delta before bilateral adoption.

## Status

`PROPOSED — DEFAULT-OFF`

prg-045 and soc-081. Defines the world-placement service deferred by the [Character Authority command contract](OTERYN_V2_CHARACTER_AUTHORITY_COMMAND_CONTRACT.md#6-world--channel-transfer) and reserved by the [Character services proposal](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md#4-commands-and-authoritative-transitions). Bazaar ownership changes remain governed by the [Character Transfer Contract](CHARACTER_TRANSFER_CONTRACT.md).

### Placement and admission binding

Transfer preserves `AccountId` and `CharacterId` and changes the character's durable `WorldId`. The picker selects a canonical destination `WorldId` distinct from the source. Platform may show explicitly registered `ChannelId` values belonging to that World as topology context. Treat `WorldId` and `ChannelId` as distinct typed values and validate their relationship against the registry. Never convert, default or infer either ID from the other. Game must establish a qualifying destination channel using current Game runtime evidence. The optional channel preference in Directory V1 stays optional, including the absent preference sent as JSON `null` at gateway login. A later pre-admission grant binds the explicit `(WorldId, ChannelId)` pair selected for admission, and Game verifies both IDs and their current assignment before committing admission. See [Game Directory V1] and [Game pre-admission grant V1]. The transfer intent and receipt carry the rev 2 World fields only.

## 1. Eligibility

Character Authority evaluates eligibility in the deciding Game transaction. Each owner must qualify its predicate and prove that every writer capable of invalidating it serializes with that transaction. Use owner locks held through commit or an owner-issued interlock with equivalent validity and exclusion through commit. Cover creation of conflicting rows as well as updates and removal, including when the predicate finds zero rows. Require an ACTIVE root and serialize deletion, rename and other services with transfer on the same root and expected revision.

| Game owner | Predicate required for transfer | Serialization to qualify |
|---|---|---|
| Bazaar | No unresolved character lock, listing, custody or settlement affecting the character or its assets. | Interlock listing, custody acquisition and release, and settlement against the character and affected custody until the transfer commits. |
| Housing | No house ownership, active bid or unresolved sale or disposition involving the character as seller or recipient. | Interlock ownership, bid, offer, acceptance and settlement writers on both sides of the sale with the placement decision. |
| Market | No active offer or unsettled gold, item escrow, delivery or release affecting the character. | Interlock offer insertion, matching, cancellation, escrow and delivery on the affected character and custody. |
| Coin Market | No active offer or unsettled coin, proceeds, escrow or delivery affecting the transfer. | Check the owning account and World scope as applicable. Interlock offer, settlement and delivery writers, including account-scoped writes. |
| Bank | The Bank owner proves safe disposition of World-bound balances and pending operations. Preserve account-owned source-World balances and history where they remain usable. | Interlock changes to the affected account/character and World balance and pending banking operations through commit. |
| Quest and items | Quest owner proves safe progression and disposition. Item owners prove safe disposition of inventory, depot, inbox, mail, quest items and other World-bound custody. | Interlock progression, rewards, inventory and custody writers, including delayed delivery and claims. |
| Guild and Store | No guild membership or leadership obligation and no pending Store character-service reservation tied to the original World. | Interlock membership and leadership changes and Store reservation creation and resolution with placement. |
| Destination policy | Current ready channel, assignment and published PvP policy; compatible route per the matrix below. Premium-only and capacity-restricted routes require their respective owner's current proof **at transfer time**. Seat allocation stays at admission. | Bind evidence to the eligible destination, current assignment and policy revision. Interlock or revalidate under an owner guarantee valid through transfer commit. |

Enforce six calendar months in UTC from the last committed World transfer. The PvP matrix follows the pinned [Game v2 command contract]. Rows are source policies, columns are destination policies, and the entries assume all other eligibility predicates pass.

| Source → destination | Optional | Open | Retro Open | Hardcore | Retro Hardcore |
|---|---|---|---|---|---|
| Optional | Allow | Allow | Allow | Refuse | Refuse |
| Open | Allow | Allow | Allow | Refuse | Refuse |
| Retro Open | Allow | Allow | Allow | Refuse | Refuse |
| Hardcore | Allow | Allow | Allow | Allow | Allow |
| Retro Hardcore | Allow | Allow | Allow | Allow | Allow |

A definite denial uses the applicable closed rev 2 refusal code. Missing, stale or contradictory owner evidence leaves the operation pending, with no placement or terminal settlement. Qualify missing destination policy separately from an authoritative policy refusal.

## 2. Request binding and offline transaction

Any eligibility preview is advisory. Platform binds the confirmed account, character, source World, destination World, expected character revision, request expiry and operation ID before listing the immutable intent. Game decides offline eligibility under the admission-relations, account-portfolio and character-root fences, with current process and recovery authority. If the request reaches the session check and a live or reconnectable session, character holder or account presence exists, return `REJECTED / CHAR_CMD_CHARACTER_IN_SESSION`. A post-quote login follows the same refusal rules. Game may commit only after it proves the character offline under those fences and verifies the exact `expected_character_revision` and `expected_from_world_id`. A mismatch returns `CHAR_CMD_STALE_PRECONDITION`. In the same transaction Game records the world transition, advances the character and progression revisions, rebinds the holder-free admission guard with a successor lease generation where initialized, advances and queues both account-characters (LCFA) and services projections and stores the receipt. A sex change alone advances and queues only the services projection; it preserves World placement and the LCFA watermark. See [Game v2 command contract]. Fresh admission and reconnect must reject stale source grants or generations after the move. The user may log out through the normal Game path and confirm a fresh request after the first operation settles.

## 3. Rev 2 commands, receipts and reconciliation

Use `TransferCharacterWorld` / `PLATFORM_USER_WORLD_TRANSFER` and `ChangeCharacterSex` / `PLATFORM_USER_SEX_CHANGE` on the rev 2 pending, read and receipt routes. The World intent appends `expected_from_world_id, target_world_id`. The sex-change intent appends `requested_sex`. Both bind `expected_character_revision` in the common prefix. Use `COMMITTED / CHAR_CMD_OK`, the exact rev 2 success fields, and the closed §5 refusal set. World transfer adds only `CHAR_CMD_WORLD_NOT_ACCEPTED`, `CHAR_CMD_CHARACTER_NOT_TRANSFERABLE` and `CHAR_CMD_HOUSING_NOT_PREPARED`. Sex change adds only `CHAR_CMD_SEX_CHANGE_NOT_ALLOWED`. `REJECTED` has only the common prefix and suffix. Disabled fresh commands can return `CHAR_CMD_UNSUPPORTED` before fresh eligibility. `CHAR_CMD_OPERATION_CONFLICT` is a reserved receipt codec shape. On a binding contradiction Game signals conflict with no receipt publication. Keep the operation pending for investigation.

Allocate one `operation_id` for the immutable request. Exact replays match command, listed source revision and intent bytes and return the identical stored receipt, subject to process, recovery and publication-stop rules. A timeout, missing receipt, stale-generation message or contradictory binding enters reconciliation of that same operation. Keep the existing disposition until a matching authoritative decision is established.

[Rev 2 transport](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md#2-directions-and-transport) · [Rev 2 intent fields](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md#4-commands-and-authoritative-transitions) · [Rev 2 receipt fields and refusal codes](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md#5-receipts-refusal-and-paid-service-saga)

### World recovery exchange

Platform reopens affected operations through the restore notice and lists and serves the original immutable intent on the existing rev 2 pending and exact-read routes. Apply [Game GPO-14b] to a matching World reopen. A prior-generation receipt alone leaves the reopen pending.

1. Under the current Game recovery and node-incarnation fences and original issuer operation lock, verify the exact original intent and the unquarantined retained decision. For a commit, verify the immutable World-move record, matching account, character, source and destination Worlds and resulting revision, and continuity through any authorized later moves to the current authoritative placement. For a refusal, verify the retained terminal no-effect decision and absence of a move for that operation.
2. Game publishes `PublishWorldTransferRecoveryEvidenceV1` to `POST /internal/v1/game-auth/world-transfer-recovery/evidence` using the private Character command mTLS identity. Use the 2,048-byte GPO-14b envelope with members in order `contract_version` (integer 1), `operation`, `source_authority`, `operation_id`, `current_recovery_generation`, `recovery_event_id`, `intent_sha256`, `original_receipt`. Bind the current event UUIDv7 and its generation (nonzero decimal uint64 string greater than the original receipt generation), the lowercase hex SHA-256 of the exact original intent bytes and the original canonical rev 2 receipt bytes carried as a JSON string. Keep the original receipt, including its decision time and generation.
3. Platform verifies the peer, matching original authority, operation, intent digest, original receipt binding and exact bytes against any retained copy, and the matching current event and generation. Take the shared restore lock before the original intent and settlement locks. Store the exact evidence bytes and their digest keyed by original operation and current recovery event and generation, answer the matching reopen and apply any §4 disposition in one transaction. Reply after commit with HTTP 200 containing exactly `contract_version` (integer 1) and `evidence_sha256` (lowercase hex SHA-256 of the exact evidence request bytes). For a lost or mismatched acknowledgement, Game retries identical evidence while that event and generation remain current. Exact replay acknowledges the same digest without another settlement. Stale events and conflicting evidence leave the current reopen pending. Game reconciles routing to the verified current placement after the matching acknowledgement and the §4 fence checks.
4. If both the original receipt and the transfer record are absent, the only close in this profile is GPO-14b expired close. Under the original operation lock and current Game fences, verify there is no uncertain commit and that both Game trusted time and the admitted recovery cut are past the original intent expiry. Store a current-generation native rev 2 `REJECTED / CHAR_CMD_INTENT_EXPIRED` and its late-execution fence in the same transaction. Publish that receipt on the existing rev 2 route for settlement and reopen closure.
5. Every other case stays pending, including a live window, a missing receipt with a move, a quarantined or contradictory decision, or an unverified cut. Any other recovery decision or re-execution requires a separately accepted path granting per-operation authority. A reopen by itself grants no execution authority. Sex change needs its own accepted restore handling for surviving and lost decisions and replay fencing before it can be enabled. The World evidence and expired-close paths apply only to World transfer.

See [Game GPO-14b], [Game survivor evidence fixture], [Game evidence acknowledgement fixture] and [Game expired close fixture].

## 4. Wallet settlement and captured-transfer restore

For a paid World transfer, persist the request, service record and reservation in the same Platform transaction. Use `Ledger::reserve_in` and persist the reservation ID and distinct Wallet UUIDs for the stable causal keys `world-transfer:reserve:<operation_id>`, `world-transfer:capture:<operation_id>` and `world-transfer:release:<operation_id>`. A refused reserve leaves no intent. Reuse the same UUID and binding on retry. Store the resulting Wallet disposition and service state atomically. `Ledger::reconcile_reservation_in` settles an already-held reservation for a known inactive account when qualified. [Wallet reserve](../../portal-rs/crates/wallet/src/ledger.rs#L1220) · [Wallet settlement and reconciliation](../../portal-rs/crates/wallet/src/ledger.rs#L1309)

| Authoritative outcome | Wallet action |
|---|---|
| Matching committed placement, active hold | Capture once and reserve incoming capacity equal to the captured charge in the same transaction. Retry using the original key and receipt |
| Matching terminal no-commit proof or cancellation that durably prevents commit, active hold | Release once and retain the no-commit tombstone for restore |
| Ambiguous outcome, pending operation, stale result, timeout or restore gap | Keep the existing disposition and reconcile the original operation |
| Surviving committed placement after capture | Reconcile placement and routing. Keep the original capture |
| Captured placement lost in restore, followed by authoritative refusal | Credit the original payer once under the separate compensation key below |

### Cancellation and settlement fences

Before first listing, cancel under the original Platform intent lock. Prove durably that the executable intent **was never listable**, mark it permanently unpublishable, and release the hold atomically. The first publication records an ever-listable marker with the outbox handoff under that same lock. A race between draft cancellation and publication has one winner.

Once ever listable, cancellation and release require either a qualified terminal Game no-effect decision under [Game GPO-14b] or a separately accepted cancellation protocol with a durable Game acknowledgement. That acknowledgement must bind the original intent and operation and prove that Game serialized cancellation against the deciding transaction under the original operation lock and durably excluded future execution. Use the GPO-14b release-eligible refusal set and require its durable decision and execution fence. An unsupported response, timeout or expiry alone leaves the hold in place. A Platform cancellation row cannot stop a Game worker that already read the intent. A winning Game commit settles as committed. Until authoritative terminal proof arrives, keep the operation and its hold pending.

A captured charge may be compensated only after §3 evidence proves no effect survived and a durable Game fence prevents late execution. Keep the original capture for a surviving commit. Retain compensation capacity until a credit consumes it or every supported restore preserves the placement or its reconciled replacement. Under the original settlement lock, consume the capacity and credit the original captured amount to the original payer in the same transaction that records `COMPENSATED`. Keep the captured hold history and use one Wallet UUID for `world-transfer:compensate:<operation_id>` across all generations. Replay returns the recorded disposition. A later reconciliation cannot fund both a compensating credit and a free replacement. [Wallet exclusive settlement](../../portal-rs/crates/wallet/src/ledger.rs#L1309) · [Wallet credit API](../../portal-rs/crates/wallet/src/debt.rs#L245) · [Wallet reserved payout](../../portal-rs/crates/wallet/src/ledger.rs#L1916)

### Frozen reconciliation before resumption

For every supported Game, Platform or joint restore that can erase a cancellation, release or compensation fence, freeze affected command listing, execution, stale writers and routing/admission before recovery work starts. Permit only the fenced recovery reader and settlement exchange for that scope during reconciliation. A Game-pulled control exchange could replace this procedure only after separate bilateral acceptance. The qualification for this amendment uses the frozen procedure:

1. Recover the original intent, ever-listable state, disposition and durable no-effect or cancellation proof from a qualified restore-independent operation index or independently retained and verified records. Include previously settled operations that the restore could make executable again, even when the restored database shows no pending work. Preserve the original lock identities and exact bindings.
2. Under the original Platform intent and settlement locks, rebuild the unpublishable markers, tombstones and settlement state from that evidence. Under current recovery and node-incarnation fences and the original Game operation lock, install or verify the durable Game late-execution fence for each ever-listable released or compensated operation. The Game worker must check this fence under the same lock before deciding, even for an intent read before the freeze. For a provably never-listable cancelled draft, restore the durable publication prohibition and verify that no executable handoff ever existed.
3. Verify both sides' rebuilt state against the current recovery event, reconcile Game placement and routing revision with the recorded financial disposition, and record completion for that event before unfreezing the affected scope. If evidence is incomplete, contradictory, or the fence cannot be rebuilt, keep the scope frozen and the operation pending for reconciliation. Apply this procedure again on every later restore that can erase a fence. Fresh requests for the character require the prior operation to be reconciled and the routing fence cleared.

[Restore reopening and lock order](OTERYN_V2_GAME_RESTORE_RECONCILIATION_CONTRACT.md#serialization) · [Platform PITR release procedure](OTERYN_V2_PLATFORM_PITR_FENCE_PROPOSAL.md#operator-procedure-and-release)

## 5. Activation prerequisites

Default both new command capabilities off. Select them bilaterally for the same issuer, environment and scope. Qualify fresh execution independently for each command at the Game consumer, node entry and durability transaction. The shared v2 switch or a retained-receipt gate grants no fresh execution authority. In a restored scope, keep fresh issuance off until the peers qualify proof of freshness for the current generation. World issuance additionally requires a distinct eligible second World in the Platform registry and qualified Game destination support. With one World, show no transfer picker and issue no World intent or hold. Sex change is independent of World count once its own execution capability and restore handling are accepted and qualified.

Implement and qualify without a D10 dependency. For a paid offer, reserve only under accepted commercial policy and capture only against the exact matching committed Game decision. Test or staging issuance without a charge requires explicit environment policy. Disabling new submissions preserves ingestion and reconciliation for existing operations. Production requires separate approval.

Qualify an independent Platform PITR fence plus durable request/operation index, or the equivalent frozen reconciliation in §4. Restore the original request, intent, operation and financial identities and reconcile Game effects before enabling writers or routing. Epoch-qualified operation fields need a separately selected version under the PITR contract. [Platform restore gap](OTERYN_V2_GAME_RESTORE_RECONCILIATION_CONTRACT.md#L174) · [PITR release criteria](OTERYN_V2_PLATFORM_PITR_FENCE_PROPOSAL.md#operator-procedure-and-release)

### Game staging inventory

- Game staging has historical World receipt publication and successor evidence behind default-off `platform.world_transfer_receipts_enabled` and `platform.world_transfer_recovery_enabled`. Recovery requires receipts, and receipts require `platform.services_v2_enabled`. Bilateral adoption of the exchange and qualification of fresh commands remain open. [Game GPO-14b]
- Fresh World and sex-change decisions remain outside the active Game v2 allowlist. The reserved conflict receipt shape is for codec compatibility. The producer publishes no receipt on a conflict. [Game v2 command contract]
- Owner qualification remains open for full Bazaar custody, Housing recipient and disposition, Market and Coin Market custody, Bank, Quest and item disposition, and transfer-time Premium and capacity proof where offered. The offline transaction in §2 is the execution model.

### Required qualification

- Pin exact request and receipt bytes for every applicable rev 2 result of each command. Run the same vectors through both peer codecs and prove command-specific refusal vocabulary, reserved conflict decoding, no producer receipt on conflict and unchanged v1 behavior. Exercise independent gates at the consumer, node and durability layers for each command.
- On a real Game worker, run each §1 owner predicate with a competing writer, including empty-state insertion and the Housing seller and recipient paths. Test every PvP matrix cell, missing target-policy evidence (pending), a definite policy denial (terminal refusal), and stale Premium or capacity proof when offered. Prove seat allocation remains at admission.
- Run the real Game worker end to end with both codecs. Cover post-quote login refusal, stale source grant and reconnect refusal, stale writer refusal, destination admission with the exact granted pair and rejection of mismatched World or Channel, and omitted and supplied Directory V1 channel preferences. Verify both projection updates on World transfer and services-only advancement on sex change. Prove lost acknowledgement replay, rollback before commit with no effect or settlement, and one-World gating with sex change enabled in its qualified configuration.
- Race draft cancel with first listing. Separately race cancellation with a Game worker that already read the intent, in both orders of the authoritative Game decision or acknowledged cancellation. Prove no release on a Platform-only cancellation, capture on a winning commit, and no later execution after a qualified no-effect fence.
- Restore with a retained commit and retained refusal, including placement continuity across a later authorized move. Replay a lost evidence acknowledgement, reject changed intent or receipt bytes and wrong event or generation, and keep routing fenced on incomplete proof. With neither receipt nor transfer, test each clock/cut condition independently and both past expiry, and prove late execution loses to the expired-close fence. Test missing receipt with a move, uncertain commit and live expiry window as pending. Qualify sex-change restore separately.
- Repeat restore after release and separately after compensation, using cuts that erase the Game fence and, where supported, the Platform fence. Prove frozen reconciliation rebuilds each fence under the original lock before execution or routing, preserves a never-listable cancellation, blocks a stale worker carrying bytes from before restore, and produces one release or compensating credit and no replacement funding. Cover Game, Platform and joint restore cuts as applicable.

## Game review 6b19b129 resolution

| Review item | Contract resolution |
|---|---|
| P1-1 · Preserved World decisions, expired close, pending cases and separate sex-change restore | [§3 World recovery exchange](#world-recovery-exchange), [§4 Wallet settlement](#4-wallet-settlement-and-captured-transfer-restore), [§5 Required qualification](#required-qualification) |
| P1-2 · First listing, in-flight worker and restore-safe release and compensation | [§4 Cancellation and settlement fences](#cancellation-and-settlement-fences), [§4 Frozen reconciliation](#frozen-reconciliation-before-resumption), [§5 Required qualification](#required-qualification) |
| P2 · Staging inventory, reserved conflict codec and per-command execution gates | [§3 Rev 2 commands](#3-rev-2-commands-receipts-and-reconciliation), [§5 Activation prerequisites](#5-activation-prerequisites), [§5 Game staging inventory](#game-staging-inventory) |
| P2 · Owner qualification, PvP, policy evidence, Premium and capacity | [§1 Eligibility](#1-eligibility), [§5 Required qualification](#required-qualification) |
| P2 · Admission pair, optional Directory preference, projections and real-worker acceptance | [Placement and admission binding](#placement-and-admission-binding), [§2 Offline transaction](#2-request-binding-and-offline-transaction), [§5 Required qualification](#required-qualification) |

[Game v2 command contract]: https://raw.githubusercontent.com/Oteryn/Oteryn-Game/1a1e671f445532d2458506f87ffd136c448d272a/docs/contracts/OTERYN_GAME_CHARACTER_AUTHORITY_COMMANDS_V2.md
[Game GPO-14b]: https://raw.githubusercontent.com/Oteryn/Oteryn-Game/1a1e671f445532d2458506f87ffd136c448d272a/docs/contracts/admin-control/v1/gpo-14-b.md
[Game survivor evidence fixture]: https://raw.githubusercontent.com/Oteryn/Oteryn-Game/1a1e671f445532d2458506f87ffd136c448d272a/docs/contracts/admin-control/v1/fixtures/gpo-14-b/world-recovery-committed.json
[Game evidence acknowledgement fixture]: https://raw.githubusercontent.com/Oteryn/Oteryn-Game/1a1e671f445532d2458506f87ffd136c448d272a/docs/contracts/admin-control/v1/fixtures/gpo-14-b/world-recovery-committed-ack.json
[Game expired close fixture]: https://raw.githubusercontent.com/Oteryn/Oteryn-Game/1a1e671f445532d2458506f87ffd136c448d272a/docs/contracts/admin-control/v1/fixtures/gpo-14-b/world-recovery-lost-expired.json
[Game Directory V1]: https://raw.githubusercontent.com/Oteryn/Oteryn-Game/1a1e671f445532d2458506f87ffd136c448d272a/docs/contracts/OTERYN_GAME_PLATFORM_CLIENT_DIRECTORY_V1.md
[Game pre-admission grant V1]: https://raw.githubusercontent.com/Oteryn/Oteryn-Game/1a1e671f445532d2458506f87ffd136c448d272a/docs/contracts/FND-04_PRE_ADMISSION_GRANT_PROFILE_V1.md
