# Oteryn-v2 character world transfer amendment (2026-11-29)

## Revision 2026-12-08

Revised the offline World transfer, rev 2 command and recovery rules, activation gates, and qualification requirements. Game review: Oteryn-Game#1622 comment 7513533574, Game staging d913eed2b3df70fa7659a34c9b5afe1d76a2309f.

## Status

`DESIGN-ACCEPTED BY GAME — DEFAULT-OFF` · Game re-review of rev 3 accepted all six fixes with no P0 (Oteryn-Game#1622 comment 7513942984, Game staging d913eed2b3df70fa7659a34c9b5afe1d76a2309f). Implementation and activation stay behind the activation gates and the Game producer gaps below.

prg-045 and soc-081. Defines the world-placement service deferred by the [Character Authority command contract](OTERYN_V2_CHARACTER_AUTHORITY_COMMAND_CONTRACT.md#6-world--channel-transfer) and reserved by the [Character services proposal](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md#4-commands-and-authoritative-transitions). Bazaar ownership changes remain governed by the [Character Transfer Contract](CHARACTER_TRANSFER_CONTRACT.md).

Transfer preserves `AccountId` and `CharacterId` and changes the character's durable `WorldId`. The picker selects a canonical destination `WorldId` distinct from the source. Platform may show explicitly registered `ChannelId` values belonging to that World as topology context. Treat `WorldId` and `ChannelId` as distinct typed values and validate their relationship against the registry. Never convert, default or infer either ID from the other. Game must establish a qualifying destination channel using current Game runtime evidence. A later admission selects and validates its explicit `(WorldId, ChannelId)` pair. The transfer intent and receipt carry the rev 2 World fields only.

## 1. Eligibility

Character Authority evaluates transfer eligibility once in the deciding transaction using the owning Game domains. Require an ACTIVE root and no unresolved Bazaar character lock, Bazaar custody or settlement affecting the character, deletion, or conflicting character service. Serialize rename and transfer on the same root and expected revision. Require no house ownership, active bid or unresolved house sale or disposition affecting the character, and no guild membership or leadership obligation. Require the Market owners to prove no active offer or unsettled gold, item escrow, delivery or release affecting the character, including Coin Market. Enforce six calendar months in UTC from the last committed world transfer. For mail, depot, inbox, inventory, bank, quests and other World-bound state, require the owner's safe disposition or settled proof before issuing a commit. Preserve account-owned source-World balances and history wherever the owner's disposition keeps them usable. Require current Game evidence of a ready, assigned destination channel and compatible route policy. Advertise a Premium-only or capacity-restricted route only once the corresponding Game owner can revalidate that rule at decision time. Use the existing rev 2 refusal codes for definite denials and keep the operation pending when authoritative evidence is absent or contradictory.

## 2. Request binding and offline transaction

Any eligibility preview is advisory. Platform binds the confirmed account, character, source World, destination World, expected character revision, request expiry and operation ID before listing the immutable intent. Game decides offline eligibility under the admission-relations, account-portfolio and character-root fences, with current process and recovery authority. If the request reaches the session check and a live or reconnectable session, character holder or account presence exists, return `REJECTED / CHAR_CMD_CHARACTER_IN_SESSION`. A post-quote login follows the same refusal rules. Game may commit only after it proves the character offline under those fences and verifies the exact `expected_character_revision` and `expected_from_world_id`. A mismatch returns `CHAR_CMD_STALE_PRECONDITION`. In the same transaction Game records the world transition, advances the character and progression revisions, rebinds the holder-free admission guard with a successor lease generation where initialized, queues the affected projections and stores the receipt. Fresh admission and reconnect must reject stale source grants or generations after the move. The user may log out through the normal Game path and confirm a fresh request after the first operation settles.

## 3. Rev 2 commands, receipts and reconciliation

Use `TransferCharacterWorld` / `PLATFORM_USER_WORLD_TRANSFER` and `ChangeCharacterSex` / `PLATFORM_USER_SEX_CHANGE` on the rev 2 pending, read and receipt routes. The World intent appends `expected_from_world_id, target_world_id`. The sex-change intent appends `requested_sex`. Both bind `expected_character_revision` in the common prefix. Use `COMMITTED / CHAR_CMD_OK`, the exact rev 2 success fields, and the closed §5 refusal set. World transfer adds only `CHAR_CMD_WORLD_NOT_ACCEPTED`, `CHAR_CMD_CHARACTER_NOT_TRANSFERABLE` and `CHAR_CMD_HOUSING_NOT_PREPARED`. Sex change adds only `CHAR_CMD_SEX_CHANGE_NOT_ALLOWED`. `REJECTED` has only the common prefix and suffix. Disabled fresh commands can return `CHAR_CMD_UNSUPPORTED` before fresh eligibility. Treat `CHAR_CMD_OPERATION_CONFLICT` as contradictory evidence requiring investigation, including when Game signals a conflict without publishing a receipt.

Allocate one `operation_id` for the immutable request. Exact replays match command, listed source revision and intent bytes and return the identical stored receipt, subject to process, recovery and publication-stop rules. A timeout, missing receipt, stale-generation message or contradictory binding enters reconciliation of that same operation. Hold the existing disposition until a matching authoritative decision is established. Replay surviving receipts unchanged under the rev 2 restore handshake. Re-decide a lost receipt only for an explicitly reopened operation using the original binding and expiry in the authorized recovery generation. Never infer success, rejection, refund or permission to mint a replacement operation from elapsed time or an HTTP response.

[Rev 2 transport](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md#2-directions-and-transport) · [Rev 2 intent fields](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md#4-commands-and-authoritative-transitions) · [Rev 2 receipt fields and refusal codes](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md#5-receipts-refusal-and-paid-service-saga)

## 4. Wallet settlement and captured-transfer restore

For a paid World transfer, persist the request, service record and reservation in the same Platform transaction. Use `Ledger::reserve_in` and persist the reservation ID and distinct Wallet UUIDs for the stable causal keys `world-transfer:reserve:<operation_id>`, `world-transfer:capture:<operation_id>` and `world-transfer:release:<operation_id>`. A refused reserve leaves no intent. Reuse the same UUID and binding on retry. Store the resulting Wallet disposition and service state atomically. `Ledger::reconcile_reservation_in` settles an already-held reservation for a known inactive account when qualified. [Wallet reserve](../../portal-rs/crates/wallet/src/ledger.rs#L709) · [Wallet settlement and reconciliation](../../portal-rs/crates/wallet/src/ledger.rs#L743)

| Authoritative outcome | Wallet action |
|---|---|
| Matching committed placement, active hold | Capture once and reserve incoming capacity equal to the captured charge in the same transaction. Retry using the original key and receipt |
| Matching terminal no-commit proof or cancellation that durably prevents commit, active hold | Release once and retain the no-commit tombstone for restore |
| Ambiguous outcome, pending operation, stale result, timeout or restore gap | Keep the existing disposition and reconcile the original operation |
| Surviving committed placement after capture | Reconcile placement and routing. Keep the original capture |
| Captured placement lost in restore, followed by authoritative refusal | Credit the original payer once under the separate compensation key below |

During Game restore, verify surviving placement against durable decision and projection provenance, including any later authorized placement revisions in the surviving timeline. Apply the rev 2 receipt and recovery rules in §3. For a new refusal, require proof under the operation lock that the transfer did not survive the restore and cannot later commit under that operation. Retain compensation capacity until a credit consumes it or every supported restore preserves the placement or its reconciled replacement. For a captured charge with that no-effect proof, consume the capacity and credit the original captured amount to the payer through a separate Wallet operation in the same transaction that records `COMPENSATED`. Persist one Wallet UUID for `world-transfer:compensate:<operation_id>`, unique across all generations, and preserve the captured hold history. Every later replay returns the recorded disposition. A release or compensation tombstone fences any later Game replay from executing the transfer, including after another restore. Reapply the tombstone to Game before replay or routing can resume. [Restore reopening](OTERYN_V2_GAME_RESTORE_RECONCILIATION_CONTRACT.md#L70) · [Wallet exclusive settlement](../../portal-rs/crates/wallet/src/ledger.rs#L791) · [Wallet credit API](../../portal-rs/crates/wallet/src/debt.rs#L145) · [Wallet incoming capacity](../../portal-rs/crates/wallet/src/ledger.rs#L1100)

Before resuming routing and admission after restore, reconcile the authoritative Game decision, placement and routing revision, and financial disposition. If proof is incomplete, continue restore reconciliation without further charge or credit. [Paid-service restore precedent and original scope](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md#5-receipts-refusal-and-paid-service-saga)

## 5. Activation prerequisites

Default both new command capabilities off. Enable World transfer issuance only with bilateral selection for the same issuer and environment, a distinct eligible second World in the Platform registry, and qualified Game destination support. With one World, show no transfer picker and issue no transfer intent or financial hold. Enable `ChangeCharacterSex` independently of World count under its own accepted capability. Implement and qualify the command and reconciliation paths without a D10 dependency. For any paid offer, Platform reserves under accepted commercial policy and captures once only after the exact matching Game `COMMITTED / CHAR_CMD_OK` receipt. Test or staging issuance without a charge requires an explicit environment policy. Disabling new submissions preserves ingestion and reconciliation for existing operations. Production requires separate approval.

Qualify an independent Platform PITR fence plus durable request/operation index, or equivalent frozen pre-resumption reconciliation. Recover the original request binding, operation, hold, capture or credit identity and Game effect before enabling writers or releasing routing. Fence stale writers and reconcile both restore directions before release. Epoch-qualified operation fields require a separately selected version under the PITR contract. [Platform restore gap](OTERYN_V2_GAME_RESTORE_RECONCILIATION_CONTRACT.md#L174) · [PITR release criteria](OTERYN_V2_PLATFORM_PITR_FENCE_PROPOSAL.md#operator-procedure-and-release)

Before activation, pin a canonical request and expected receipt for every applicable rev 2 result for each new command. Include a canonical codec fixture for the reserved `CHAR_CMD_OPERATION_CONFLICT` receipt shape and a separate producer test that contradictory operation evidence emits no receipt and enters reconciliation. Run both codecs against the exact bytes, test command-specific code rejection and unchanged v1 behavior, and exercise the enabled Game decider against real owner state. Prove same-operation replay after a lost acknowledgement, rollback before commit, one-World gating with sex change enabled, and destination admission after source-generation invalidation.

## Game producer gaps (from review)

- Independent fresh-command gates (MISSING)
- Annex logout-completion producer removed per fix 2
- Full Bazaar custody predicate (MISSING)
- Market custody predicate (incomplete)
- Housing disposition predicate incl. sale recipient (incomplete)
- Bank and Quest transfer disposition (MISSING)
- Transfer-time Premium/capacity decision (MISSING, only if offered)
- Published operation-conflict receipt and cross-generation re-attestation (MISSING)
