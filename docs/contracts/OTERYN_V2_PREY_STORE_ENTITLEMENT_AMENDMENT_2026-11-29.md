# Oteryn-v2 Prey Store entitlement amendment (2026-11-29)

## Status

`PROPOSED — DEFAULT-OFF`

Amends the [Entitlement / Game Delivery Contract](OTERYN_V2_ENTITLEMENT_GAME_DELIVERY_CONTRACT.md), *Profile C — Durable gameplay grant*, and adds a versioned fulfilment branch to the [Store purchase delivery contract](OTERYN_V2_STORE_PURCHASE_DELIVERY_CONTRACT.md) §§3–9 and [Store wire](OTERYN_V2_STORE_WIRE_CONTRACT.md) §§5.3–5.8 and §9. Product decisions are from the owner on 2026-11-29. Store and Game must agree on the new wire version and capability before enabling the offers.

## 1. Slots and offers

Slot 1 is free. Slot 2 is included with Premium Time and has no Store product. Game evaluates its availability through the [Premium snapshot contract](OTERYN_V2_PREMIUM_TIME_SNAPSHOT_CONTRACT.md) §8, including loss of current Premium authority. Slot 3 is a permanent character grant independent of Premium. [TibiaWiki — Prey System](https://www.tibiawiki.com.br/wiki/Prey_System)

Game authors the offers in the S-5 catalog. TC prices map to the Store's single `COINS` balance. Each row has purchase quantity 1 and one character-scoped Profile C fulfilment unit. Both wildcard offers grant the same resource.

| Offer key | Store name | Price | Entitlement kind | Product ID | Grant key | Unit quantity |
|---|---|---:|---|---|---|---:|
| `store:permanent-prey-slot` | Permanent Prey Slot | 900 TC | `PREY_PERMANENT_SLOT` | `oteryn.prey.permanent_slot` | `permanent-prey-slot` | 1 |
| `store:prey-wildcard` | Prey Wildcard | 10 TC | `PREY_WILDCARD` | `oteryn.prey.wildcard` | `prey-wildcard` | 1 |
| `store:prey-wildcard-pack-5` | Prey Wildcard (5) | 50 TC | `PREY_WILDCARD` | `oteryn.prey.wildcard` | `prey-wildcard` | 5 |

Product and grant revisions start at `1`. The current runtime import maps `prey-list-expansion` to a generic `ITEM` grant. Game must publish explicit bindings for the offers above. If an existing Game grant already confers slot 3, Game reports the slot as owned and Platform reconciles that protection before making the new offer available. [catalog_runtime.rs](../../portal-rs/crates/store/src/catalog_runtime.rs)

## 2. Purchase binding and idempotency

- Each offer uses a Game-minted `purchase_request_id` per confirmed Buy action and Wallet key `store-purchase:<purchase_request_id>`. An exact replay returns the stored purchase answer. Changed bytes under the same request ID return `409 CONFLICT`.
- Bind the order, entitlement and immutable DELIVER intent to the confirmed `AccountId` and target `CharacterId`. Platform resolves ownership through its accepted private Character Authority evidence before charging. Game revalidates ownership and grant eligibility in the grant transaction. The versioned DELIVER intent carries the target `character_id`, and a committed receipt echoes it and the applied quantity. A Game session on another character cannot redirect delivery.
- For Permanent Prey Slot, Platform serializes on `(CharacterId, PREY_PERMANENT_SLOT)` before debit. An owned slot or a live purchase reservation (including pending, ambiguous or restore-reopened delivery) refuses a second purchase as `OFFER_UNAVAILABLE`, with no debit or new intent. Unavailable ownership or slot evidence returns retryable `503`. A reservation may be cleared after terminal proof that the slot was never applied and a refund has been reconciled. A terminal slot-owned refusal retains the owned protection.
- Each accepted fulfilment unit has one `entitlement_id` and one stable DELIVER `operation_id`. Game deduplicates by `(issuer_authority, DELIVER, operation_id)` and binds the receipt to the exact intent digest, including target, offer, revisions and quantity. Game also enforces a unique permanent unlock per `CharacterId` across operation IDs. A wildcard operation credits its full quantity atomically, including all five for the pack. Separate confirmed wildcard buys may each grant value.

## 3. Delivery and refusal codes

| Offer | Purchase result specific to Prey | Game DELIVER result |
|---|---|---|
| Permanent Prey Slot | `OFFER_UNAVAILABLE` for an owned/reserved slot or invalid offer quantity | `COMMITTED / STORE_OK` for one unlock. `REJECTED / STORE_PREY_SLOT_ALREADY_OWNED` when a different grant already unlocked the slot |
| Prey Wildcard | `OFFER_UNAVAILABLE` for invalid offer quantity | `COMMITTED / STORE_OK` for one wildcard. `REJECTED / STORE_PREY_WILDCARD_LIMIT` if Game's accepted capacity rule would refuse the credit |
| Prey Wildcard (5) | `OFFER_UNAVAILABLE` for invalid offer quantity | `COMMITTED / STORE_OK` for five wildcards. `REJECTED / STORE_PREY_WILDCARD_LIMIT` if the full pack would exceed the accepted rule |

All three offers use the shared purchase outcomes in Store wire §5.3 and DELIVER refusals from §5.6. This version adds `STORE_PREY_TARGET_INELIGIBLE` for a missing, ineligible or differently owned character. A wrong or unknown grant binding uses `STORE_GRANT_UNKNOWN`, and an unsupported version or kind uses `STORE_UNSUPPORTED`. All terminal refusals leave Game value unchanged. Game owns wildcard capacity and consumption rules. Any capacity precheck used before charging must come from Game, with the final check in its grant transaction.

## 4. Outbox and reconciliation

Store records the debit, order, entitlement and DELIVER outbox entry atomically. Game pulls pending operations, reads the exact intent and commits the grant and receipt together. These two character grants use DELIVER as the durable application step and have no item inbox CLAIM. The versioned branch uses the existing polling, exact-read, receipt and reconcile pattern. Only consumers with the new capability see these intents.

A lost response or pending result keeps the original operation and reservation. Game republishes a surviving receipt byte-identically. Apply the existing Store restore and reconciliation rules by operation identity and recovery generation. Game may reapply lost paid value under the same operation only when the restore fence proves that the original effect was lost. A terminal delivery rejection moves the paid unit to support review under S-6. Keep delivered-grant reversal default-off until the owner accepts a product-specific rule for permanent unlocks and spent wildcards. [Store purchase delivery contract §§6, 8–9](OTERYN_V2_STORE_PURCHASE_DELIVERY_CONTRACT.md)

## 5. Validation required before activation

Prove concurrent duplicate slot buys, same and changed purchase replays, target ownership changes, lost acknowledgements, atomic single and pack credits, capacity refusal without partial credit, restore fencing, and paid rejection reconciliation. Prove Slot 2 follows Premium expiry and revocation while the permanent grant persists.
