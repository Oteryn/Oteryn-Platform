# Oteryn-v2 character deletion lifecycle

Status: PROPOSED (Platform draft, awaiting Game acceptance)

Platform issue [#317](https://github.com/Oteryn/Oteryn-Platform/issues/317). This draft supplies the Platform-side requirements for the Game contract. It inherits [ADR 0030](../architecture/adr/0030-native-character-portfolio-account-center-v2.md), [ADR 0031](../architecture/adr/0031-native-oteryn-v2-integration-boundary.md), the [lifecycle authority guide](../architecture/character-lifecycle/NATIVE_CHARACTER_LIFECYCLE_AUTHORITY.md) and the [shared command contract](OTERYN_V2_CHARACTER_AUTHORITY_COMMAND_CONTRACT.md). The [G-3 character services proposal](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md) supplies the candidate rev 2 command profile. The [#320 amendment](OTERYN_V2_WORLD_TRANSFER_AMENDMENT_2026-11-29.md) supplies the precedent for activation and recovery.

## 1. Authority and eligibility

Platform owns canonical AccountId, authenticated Account Center UX, explicit confirmation showing the character name and deletion consequences, CSRF, rate limits, recent MFA where required, business gates, saga state, notifications, audit and presentation. Resolve the acting AccountId server-side and authorize the requested CharacterId with fresh owner evidence. Browser IDs, stale read models and saga rows carry no authority. Native integration uses versioned service contracts. Canary IDs, timestamps and SQL belong to legacy compatibility.

Game Character Authority owns canonical CharacterId, current ownership, lifecycle, effective times and mutation decisions. Under its concurrency controls, Game must revalidate the expected character revision, current owner, session/admission state, lifecycle and relevant conflicts with Bazaar custody or settlement, rename, World transfer and ownership transfer. Decide using evidence from the owning domains for obligations that affect deletion. Missing or contradictory evidence blocks mutation. Platform can deny issuance on its own business gates, including conflicting Bazaar workflows.

## 2. Commands and authoritative transitions

| Action | Proposed request and effect |
|---|---|
| Schedule | Use rev 2 `ScheduleCharacterDeletion` / `PLATFORM_USER_DELETE` for an eligible, offline ACTIVE character. Game records `DELETION_PENDING`, the schedule operation ID, and authoritative scheduled/effective times. A second schedule cannot extend the deadline. |
| Cancel | Use rev 2 `CancelCharacterDeletion` / `PLATFORM_USER_CANCEL_DELETE` with the committed scheduling ID as `deletion_operation_id` and the expected current revision. Game returns the same character to ACTIVE only for that pending generation and while offline, strictly before effective time. |
| Restore | Present restore during grace as the same pending-to-ACTIVE transition through cancel. Preserve CharacterId. Any distinct restore state or command requires Game agreement and a selected version. |
| Finalize | Propose the G-3 automatic Game finalizer. At or after the effective time, use trusted Game time, recheck safe disposition and serialize against cancel/restore and conflicting mutations. Record the final state and emit an authoritative tombstone. Never reuse a finalized CharacterId. If Game selects an explicit external finalize command, agree on an authorized service caller, generation/revision binding and durable result before Platform can issue it. |

Platform may show the Game-provided grace window and request time. Game sets the effective time, which must follow the scheduled time. G-3's 60-day grace is Game policy. At equality the cancellation window closes even if finalization is still pending. Unsafe time leaves the outcome unresolved and blocks mutation. A Platform countdown has no authority to close or finalize a deletion.

## 3. Operation identity, receipts and results

Persist one `operation_id` per immutable command attempt with its issuer, command/version, authorization decision, source revision, AccountId, CharacterId, expected character revision, intent/expiry and schedule reference where applicable. Cancel gets its own operation ID and binds the original schedule. Exact retries and duplicate submissions reuse the stored intent and ID. Conflicting reuse cannot mutate or overwrite a prior result. Game durably binds the decision and any effects to the operation so a replay reproduces the recorded result.

Use the candidate rev 2 receipt rules from [G-3 §5](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md#5-receipts-refusal-and-paid-service-saga). A matching `COMMITTED / CHAR_CMD_OK` receipt supplies the resulting character and service projection revisions and recovery generation. Schedule includes pending lifecycle, schedule ID and both times. Cancel includes ACTIVE and the referenced schedule ID. Automatic finalization needs durable lifecycle evidence tied to that schedule, including the tombstone and finalization time.

Use `REJECTED` only for durable no-commit outcomes. Relevant proposed codes include `CHAR_CMD_OWNER_MISMATCH`, `CHAR_CMD_CHARACTER_NOT_FOUND`, `CHAR_CMD_STALE_PRECONDITION`, `CHAR_CMD_CHARACTER_IN_SESSION`, `CHAR_CMD_LIFECYCLE_CONFLICT`, and cancel-only `CHAR_CMD_DELETION_WINDOW_CLOSED`, alongside the applicable shared intent and capability codes. The rev 2 rejection carries no success facts. Treat `CHAR_CMD_OPERATION_CONFLICT` as contradictory evidence requiring investigation. Keep Platform policy denials local and map user-visible states to privacy-safe EN/PL messages.

## 4. Outbox, visibility and reconciliation

Commit the Platform saga and listable intent/outbox together. Game durably records each decision and queues affected projections with the authoritative change. Publish at least once and acknowledge only after durable ingest. Keep receipt, private service-state and public projection delivery independently recoverable. Process by stable CharacterId and accepted epoch/revision ordering. Deduplicate exact delivery, reject conflicting equal revisions and prevent stale delivery from undoing newer tombstones or restrictive privacy.

Proposed visibility is normal policy for ACTIVE and restored characters, an owner-only pending row with deadline and eligible cancel/restore action during grace, and a bounded owner operation record after finalization. Suppress pending and finalized characters from public profile/search and downstream variants through the [public projection contract](OTERYN_V2_PUBLIC_GAME_DATA_PROJECTION_CONTRACT.md). A restore can republish only after fresh authority and current privacy checks. For an unresolved operation show pending or recovery-required to the owner. Keep uncertain public visibility suppressed until authoritative state and purge/replay evidence converge.

A timeout is neither success nor failure. Lost replies, missing receipts, an empty queue or a local deadline move the same operation into reconciliation. Re-list/replay the original intent or retrieve the durable receipt and compare authoritative lifecycle evidence. Current state can repair projections, while command completion requires matching operation evidence. Hold conflicting new work until the operation is terminal or durably fenced against later commit. Escalate unresolved cases without issuing a substitute operation or falling back to legacy SQL.

Follow the [Game restore handshake](OTERYN_V2_GAME_RESTORE_RECONCILIATION_CONTRACT.md). Replay surviving receipts unchanged. Re-decide a lost receipt only for an explicitly reopened operation, with the original binding and expiry under the authorized recovery generation. Fence restored Platform writers and recover operation identities before resuming issuance. Reconcile lifecycle, tombstones and projections before declaring recovery complete.

## 5. Activation and rollback

Default off on both sides. Reuse the proposed G-3 Platform flags `character_services_v2.enabled`, `character_services_v2.schedule_deletion` and `character_services_v2.cancel_deletion`, Game's `platform.character_commands.services_v2_enabled` with corresponding per-command capabilities, and `character_services_v2.projection_enabled` on both sides. Keep any separately exposed restore or finalize command off pending explicit agreement. Enable scheduling only with cancellation/restore, authoritative finalization and reconciliation qualified for the same environment and issuer. Disabling scheduling stops new schedules while preserving cancellation for existing grace periods, accepted Game finalization, receipt ingest and projection/recovery drain. Production requires separate approval.

Qualify the exact producer/consumer versions for schedule/cancel replay, ownership and session changes, Bazaar conflicts, the cancel/finalize boundary, lost acknowledgement after commit, both restore directions and stale public data after a tombstone.

## Open questions for Game

1. Can Game use the G-3 schedule/cancel profile unchanged? Does restore share the cancel transition throughout grace, and does automatic Game finalization cover every pending deletion?
2. What trusted-time guarantees and admission, Bazaar and other obligation checks govern scheduling and finalization? How do these interact with account closure and any moderation restrictions?
3. Which durable finalization evidence and private/public tombstone revisions will Game publish? Is pending-character suppression supportable across every affected public family, and how will restoration converge?
4. Which exact producer revisions, capabilities, result codes and backup/replay horizons will Game support, including recovery after a lost finalization or receipt?
