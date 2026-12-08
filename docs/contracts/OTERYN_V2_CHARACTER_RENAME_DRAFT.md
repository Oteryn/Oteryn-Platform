# Oteryn-v2 character rename

Status: PROPOSED (Platform draft, awaiting Game acceptance)

Platform issue [#319](https://github.com/Oteryn/Oteryn-Platform/issues/319). This draft supplies the Platform-side requirements for the Game contract. It inherits [ADR 0030](../architecture/adr/0030-native-character-portfolio-account-center-v2.md), [ADR 0031](../architecture/adr/0031-native-oteryn-v2-integration-boundary.md), the [lifecycle authority guide](../architecture/character-lifecycle/NATIVE_CHARACTER_LIFECYCLE_AUTHORITY.md) and the [shared command contract](OTERYN_V2_CHARACTER_AUTHORITY_COMMAND_CONTRACT.md). The [G-3 character services proposal](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md) supplies the candidate rev 2 profile. The [#320 amendment](OTERYN_V2_WORLD_TRANSFER_AMENDMENT_2026-11-29.md) supplies the precedent for activation and recovery.

## 1. Authority and eligibility

Platform owns canonical AccountId, Account Center UX, authenticated confirmation of the old/requested name, CSRF, rate limits, recent MFA where required, product cooldown and any separately approved fee or entitlement policy. Platform also owns its saga, audit, history and presentation. Resolve AccountId server-side and authorize the requested CharacterId with fresh owner evidence. Browser IDs, history and cached eligibility are advisory inputs at most. Use explicit native service contracts and canonical IDs. Canary identifiers and SQL belong to legacy compatibility.

Game Character Authority owns CharacterId, current ownership, name validation and uniqueness, game eligibility and mutation results. Revalidate the owner, exact expected character revision, ACTIVE lifecycle, current offline/session status and conflicts with deletion, Bazaar custody or settlement, World and ownership transfer under Game concurrency controls. Missing or contradictory authority blocks mutation.

## 2. Reserve, execute and cooldown

| Action | Proposed behavior |
|---|---|
| Reserve | Reserve the new comparison key inside the deciding Game transaction. Availability previews use the creation name policy where exposed and convey no hold. The G-3 baseline uses CHAR-NAME-1 and a global ASCII lowercase key with spaces removed. Confirm creation parity, normalization and release semantics with Game. A separate durable reservation, if required, needs its own versioned operation, expiry and owner/character/name binding and must be consumed only by the matching execution. |
| Execute | Use rev 2 `RenameCharacter` / `PLATFORM_USER_RENAME` with `requested_name` and the expected character revision. Game recomputes the key and atomically checks uniqueness, assigns the new display name and places the prior key under the applicable retention policy. CharacterId and ownership are preserved. Requests for the current key, conflicting claims and unavailable names refuse without changing the name. G-3 cites a 30-day released-name hold under D183. |
| Cooldown | Platform checks its configurable product policy at confirmation and issuance and holds one outstanding rename per character through reconciliation. Start the cooldown only from the authoritative successful rename time, using the policy revision bound at issuance. Refusal consumes no cooldown. Exact replay cannot extend it. Any independent Game eligibility rule remains Game-owned and must be revalidated at execution. The released-name hold and the per-character cooldown have separate purposes. |

Any paid offer needs separately accepted commerce and entitlement policy. If qualified, reserve the charge or entitlement atomically with Platform intent issuance. Settle/consume once on the exact matching committed receipt and release once on durable no-commit proof. Retain the reservation while ambiguous. Use operation-bound financial idempotency and the separately accepted restore settlement policy before enabling paid issuance.

## 3. Operation identity, receipts and results

Persist one `operation_id` with the immutable issuer, command/version, authorization decision, source revision, AccountId, CharacterId, expected character revision, name intent and expiry. Preserve the Platform policy revision and any reservation reference locally. Exact retries and double submissions reuse the original binding. Conflicting reuse fails closed without overwriting a stored decision. Game serializes both concurrent operations on one character and competing claims on the same name key. Repeat delivery returns the stored outcome without a second rename or second release of the previous key.

Use candidate rev 2 receipt semantics from [G-3 §5](OTERYN_V2_CHARACTER_SERVICES_COMMAND_CONTRACT_PROPOSAL.md#5-receipts-refusal-and-paid-service-saga). A matching `COMMITTED / CHAR_CMD_OK` receipt provides AccountId, CharacterId, resulting character and service projection revisions, authoritative previous and new display names, decision time and recovery generation. Record Platform history and cooldown once per committed operation. Keep history access bounded by authorization and privacy policy.

A durable `REJECTED` receipt carries no success facts and guarantees no later commit for that attempt. Use `CHAR_CMD_NAME_INVALID` and `CHAR_CMD_NAME_UNAVAILABLE` alongside applicable shared intent, capability, owner, session, stale-precondition and lifecycle codes. Treat `CHAR_CMD_OPERATION_CONFLICT` as contradictory evidence requiring investigation. Keep Platform-local cooldown or commerce denials distinct from Game results. Use privacy-safe EN/PL feedback for owner, validation, collision, dependency and recovery states.

## 4. Outbox, projections and reconciliation

Commit Platform saga and intent/outbox together. Game records the mutation, receipt and projection work in its deciding transaction. Deliver at least once with acknowledgement after durable ingest and replay independent of each consumer. Deduplicate by operation and order projection updates by the accepted source epoch/revision for the relevant scope. Quarantine conflicting equal-revision messages. A later authoritative snapshot can repair the read model without rewriting a newer projection from an older receipt.

The Account Center may show a verified receipt in its operation status. Public search/profile, guild and Bazaar presentation, sitemap and caches converge by CharacterId through the [public projection contract](OTERYN_V2_PUBLIC_GAME_DATA_PROJECTION_CONTRACT.md) and the relevant owning read models. Invalidate old-name variants and enforce current privacy during replay. Default old-name lookup to no historical redirect until policy is agreed. Preserve immutable historical snapshots such as completed Bazaar records. Update mutable presentation references from current projections.

A timeout is neither success nor failure. A lost acknowledgement, missing receipt, empty pending page or expired local timer requires reconciliation of the same operation via replay or authoritative receipt lookup. Current name evidence can repair projections, while cooldown, history and commercial settlement require matching operation evidence. Hold competing requests while the original can still commit. Escalate contradictory evidence without minting a replacement operation or using legacy SQL.

Follow the [Game restore handshake](OTERYN_V2_GAME_RESTORE_RECONCILIATION_CONTRACT.md). Replay surviving receipts unchanged. Re-decide lost receipts only for explicitly reopened operations under the authorized generation, preserving the original binding and expiry. Reconcile name ownership, released-name hold, cooldown and any financial disposition before releasing recovery fences. Preserve superseded history with its recovery provenance. After a Platform restore, recover the request and side-effect bindings before resuming issuance.

## 5. Activation and rollback

Default off on both sides. Reuse the proposed G-3 Platform flags `character_services_v2.enabled` and `character_services_v2.rename`, Game's `platform.character_commands.services_v2_enabled` with its rename capability, and `character_services_v2.projection_enabled` on both sides. Keep separate reservation issuance and paid rename off pending their own accepted contracts. Select the same producer/consumer version, issuer and environment bilaterally. When disabled, stop fresh issuance and keep pending processing, receipt ingest, reconciliation and projection delivery available. Production requires separate approval.

Qualify creation-policy parity, same-character and same-key races, offline/Bazaar/deletion/transfer exclusions, replay after Game commit with a lost acknowledgement, both restore directions, projection invalidation and cooldown/settlement idempotency on the selected revisions.

## Open questions for Game

1. Can Game use the G-3 atomic reserve-and-execute profile, and which creation/name policy and release rules apply to normalization, same-key requests, collisions and the D183 hold? If pre-reservation is required, what are its scope, expiry and recovery guarantees?
2. Does Game enforce a separate cooldown? Which transaction-time evidence and result codes should Platform use for cooldown and name-policy denials?
3. Which session, Bazaar, lifecycle and transfer fences must execute together, and which private/public projection revisions and purge evidence can consumers use for old-name lookups?
4. Which exact producer revisions, capability flags and receipt/replay horizons will Game support, including a restore that rolls back a rename or its released-name hold?
