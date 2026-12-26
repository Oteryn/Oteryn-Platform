# Oteryn-v2 Store service kind amendment (2026-12-22)

## Status

`ACCEPTED FOR IMPLEMENTATION — DEFAULT-OFF`

Both sides agreed on 2026-12-22 to revision 2, the text and fixtures of Platform commit `5bfd7c4219e59565b06e0832779d2799301d1915`. Added since then, on the Platform side only: the limit `max_pending_services`, the refusal where coin operations need an authorization and the referral rule, all in §2. Revision 1 was agreed at `8dc4d874afaf8d76611c5d4969f07c46ca97804c`; revision 2 changes none of its intent or receipt bytes, and its rules are marked "(r2)".

Amends the [Store wire contract](OTERYN_V2_STORE_WIRE_CONTRACT.md) §2.2, §5.3, §5.5, §5.6, §6, §7 and §11, the S-5 price list, and the [Store purchase delivery contract](OTERYN_V2_STORE_PURCHASE_DELIVERY_CONTRACT.md) §3 and §8.2, for one new unit kind. Everything not named here stays as it is, byte for byte.

Owner decision 2026-12-22 ("Tak, dodajcie usługi"): the Store gets a service kind, sellable first. Outfits and mounts stay `COSMETIC` and refused until the entitlement read, the revocation in Game and the refund scenario work. Enabling them needs a separate owner decision.

This amendment authorizes no deployment, production sale or production mutation. The environment limit of wire contract §11 applies.

Fixtures: [`fixtures/store-service-v1/`](fixtures/store-service-v1/). The `store-wire-v1` and `store-price-list-v1` fixtures do not change. (r2) A catalogue or purchase answer that contains `SERVICE` follows `price-list.schema.json` and `purchase-answer.schema.json` of this set. They equal the base schemas plus the new kind, and `contract_version` stays `1`.

## 1. The kind

`unit_kind` gains the value `SERVICE`: one effect that Game applies once to the buying character, or to the account and world that Game derives from that character. It is not an item in the inbox, so it has no `CLAIM`, and its use does not depend on a Platform entitlement read, so it has no Profile-B fence.

`contract_version` stays `1` and the routes stay the same. A peer that does not know `SERVICE` never sees one, because the kind is sold only after both peers support it (§8).

| Offers | Count | `grant_key` |
|---|---:|---|
| `store:blessing:*` | 8 | `store-blessing:oteryn:blessing.*` |
| `store:hireling:1001`–`1004`, `2001`–`2009` (unlocks), `25437` (sex change), `25438` (rename) | 15 | equal to `offer_key` |
| `store:xp-boost-1` … `-5` | 5 | equal to `offer_key` |
| `store:prey-wildcards-5`, `store:prey-wildcards-20` | 2 | equal to `offer_key` |
| `store:permanent-prey-slot` | 1 | `permanent-prey-slot` |
| `store:charm-expansion` | 1 | `charm-expansion` |
| `store:character-name-change`, `store:character-sex-change` | 2 | equal to `offer_key` |
| (r3) `store:blessings:all-regular-1`, `store:blessings:all-regular-5`, `store:blessings:twist-of-fate-5`, `store:death-redemption`, `store:temple-teleport`, `store:permanent-weekly-task-expansion`, `store:instant-reward-access-30`, `store:main-character-change` | 8 | equal to `offer_key` |

Source: Game `425bbdb2882628f84c53a7109f04181a4996cc50`, `rulesets/economy/store/platform-catalogue.json`, where these 34 units are `COSMETIC`.

(r3) Platform accepts the eight keys marked "(r3)" as Game defines them in `STORE_SERVICES_AMENDMENT_V1` (Game `3ec02fe520ba9b0b846d1797970cf810aeb0d5ac`, `docs/contracts/protocol-oteryn/v1/store-services-amendment-v1.md`). They use the refusal codes and the refund of this amendment unchanged. An offer with one of these keys is sold only from a revision that Game published with it as `SERVICE`, so none is sold before the Game release that grants it.

Rules for every `SERVICE` unit:

- `product_id` is `oteryn.store.character_service`, `product_version` and `grant_revision` are `"1"`.
- `quantity` is `1` and the offer's `max_quantity` is `1`. A pack size (20 wildcards) is part of the grant, never a quantity.
- The offer has exactly one unit.
- `store:hireling:25440` stays `ITEM`: it delivers a real item.
- `prey-list-expansion` is `SERVICE` wherever a catalogue lists it. Platform's runtime-catalogue import maps it, `charm-expansion` and the hireling unlock, rename and sex change to `SERVICE` instead of `ITEM`.

The kind is part of the catalogue bytes, so the change gives a new `catalog_revision`. Orders and intents already written keep the kind they were sold under. Neither side rewrites them. A purchase that Game sent under the old revision gets its stored answer, or `STALE_QUOTE` with no debit (wire §5.3, step 3).

(r2) The Game runtime catalogue has no kind member: Platform assigns the kind at import, and the same file keeps its revision and its stored offers. Game therefore publishes a changed file before `SERVICE` is enabled on a stack that uses it. While `SERVICE` is enabled, Platform answers `OFFER_UNAVAILABLE`, with no debit, for an offer that §1 makes a `SERVICE` but that the active revision still holds as another kind.

## 2. Purchase

`PurchaseStoreOfferV1` and its answer keep their members. In the answer, `units[].unit_kind` may be `SERVICE`.

- Only Game starts a `SERVICE` purchase. The portal's own checkout refuses the kind, because only Game can check the character and hold the player's choice, for example the new name.
- Before the first attempt Game checks that the service can be applied, reserves it where a limit or a name is involved, and stores that choice with the `purchase_request_id`. A failed check costs nothing: no request is sent.
- (r2) Game releases that reservation on every stored `200` answer other than `ACCEPTED`, on a rejected delivery and on the `409` of the intent read (§7). A `409` to the purchase does not prove that nothing was charged: Game keeps the reservation, alarms and does not retry.
- Platform refuses with `PURCHASE_DISABLED` unless `SERVICE` is in `enabled_unit_kinds`.
- Funding uses the rule of `ITEM` units: matured coins only. (r2) Where [coin maturity](OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md) is active, `SERVICE` is not sold yet: the answer is `PURCHASE_DISABLED`, with no debit, never an endless `503`. Its v2 purchase route needs a later amendment. The same answer applies where Platform requires an authorization for each coin operation, because the v1 route cannot carry one.
- A `SERVICE` purchase does not count as a paid purchase in the referral campaign, because it can still be refunded.
- (r2) The purchase transaction reserves incoming Wallet capacity for the full price, so that a later refund always fits under the balance limit. The reservation also blocks closing the account through Platform. A refund consumes it, a `COMMITTED` receipt releases it. Without capacity the answer is `OFFER_UNAVAILABLE`, with no debit.
- (r2) Pending `SERVICE` deliveries can wait for the player, so they do not count towards `max_pending_operations`. Instead they have two limits of their own: at most 32 undecided `SERVICE` units for one account, and `max_pending_services` (default 10000) for all accounts together, so that the shared feed stays bounded. Above either limit a `SERVICE` purchase gets `OFFER_UNAVAILABLE`, with no debit.
- (r2) Character name and sex change also exist as Character Authority commands (portal). Only one of the two paths may be open for a character. In the purchase transaction Platform answers `OFFER_UNAVAILABLE`, with no debit, for `store:character-name-change` and `store:character-sex-change` while such a command is undecided for that character. Platform also refuses to issue one while a `SERVICE` unit with `grant_key` `store:character-name-change` or `store:character-sex-change` is undecided for it. If a portal command still arrives while Game holds a Store name or sex change, Game finally refuses it with `CHAR_CMD_LIFECYCLE_CONFLICT`, so the two never wait for each other. Delivery contract §3 keeps Profile D for the portal commands. The Store offers follow this amendment. The two paths have separate prices, and the portal sex change is free today: the owner decides about that before the offer goes on sale.

The check before purchase does not replace the decision at delivery. The state can change between the two (§4).

## 3. Delivery intent

A `SERVICE` DELIVER intent carries three members that the other kinds do not have. They let Game find the purchase and the character from the intent alone, also after a lost answer. Its members in order:

`contract_version`, `operation_kind`, `issuer_authority`, `source_revision`, `operation_id`, `order_id`, **`purchase_request_id`**, `entitlement_id`, `account_id`, **`character_id`**, **`world_id`**, `product_id`, `product_version`, `unit_kind`, `catalog_revision`, `offer_key`, `grant_key`, `grant_revision`, `quantity`, `issued_at_source`, `audience`

The three values equal those of the purchase request. They are Game's own statement returned to it, not Platform evidence of who owns the character. DELIVER intents of `ITEM`, `COSMETIC` and `PREMIUM_TIME` keep their current members.

The chosen name is not on the wire. Game reads it from its own purchase record. If that record is missing:

- a character rename, hireling rename or hireling sex change is rejected (§4, `STORE_SERVICE_TARGET_INELIGIBLE`), and the player gets the coins back;
- for every other service the intent is enough, because it names the request, the character and the world. Game may apply it or reject it with the same code.

## 4. Decision and receipt

Game decides each `operation_id` once. The effect, the receipt and the receipt outbox row commit in one Game transaction. The receipt keeps the members of wire §5.6, with `delivered_quantity` = `1` when `COMMITTED`.

| Outcome | Code | When |
|---|---|---|
| `COMMITTED` | `STORE_OK` | the effect is applied |
| `REJECTED` | `STORE_SERVICE_NAME_UNAVAILABLE` | only `store:character-name-change`: the name is taken, reserved or not allowed. Hireling names are not unique |
| `REJECTED` | `STORE_SERVICE_ALREADY_OWNED` | a one-time unlock or an active effect that cannot be added again is already there. Never a blessing: each purchase adds a copy |
| `REJECTED` | `STORE_SERVICE_LIMIT_REACHED` | the whole unit does not fit under a limit; Game never applies a part |
| `REJECTED` | `STORE_SERVICE_TARGET_INELIGIBLE` | the account is closed; the character is deleted, no longer on this account or world, or cannot receive the service, for example a sex change that no longer fits; the hireling named for a rename (`25438`) or sex change (`25437`) is gone, sold or active; or Game has no record of the player's choice (§3) |
| `REJECTED` | `STORE_LINE_REVOKED` | a refund request won (§5) |
| `REJECTED` | `STORE_ACCOUNT_NOT_FOUND`, `STORE_GRANT_UNKNOWN`, `STORE_INTENT_INVALID`, `STORE_UNSUPPORTED`, `STORE_OPERATION_CONFLICT` | as in wire §5.6 |

- The four `STORE_SERVICE_*` codes are valid only for a `SERVICE` DELIVER. `STORE_LINE_REVOKED` becomes valid for a `SERVICE` DELIVER in addition to CLAIM.
- **A rejection is final.** Game stores it like a commit, so that operation can never apply later. Returning an error to the player without a stored receipt is not enough: Platform would hold the money forever.
- **A temporary problem is not a rejection.** Character offline or in a state that will pass, a dependency down, an uncertain commit: Game writes nothing and the intent stays pending.
- (r2) **During a restore offline is not a temporary reason.** Admission opens only when every reopened intent has a new receipt, so no character can log in to unblock one. While admission is closed, Game decides each reopened `SERVICE` against the stored character: it applies the service to the stored state, or rejects it with `STORE_SERVICE_TARGET_INELIGIBLE` and the player is refunded. An undecided portal command is not a temporary reason then either.
- **Unsupported is final too.** `STORE_UNSUPPORTED` and `STORE_INTENT_INVALID` lead to a full refund. Game does not use them for a unit that it only temporarily cannot handle, for example after a rollback to an older build. That unit stays pending. (r2) Every Game build released after `SERVICE` is enabled must hold such units this way. Game does not roll back below the first build that does so while `SERVICE` units are undecided.
- **Retry.** Reading an operation that has a receipt republishes the same bytes and applies nothing. The same `operation_id` with other intent bytes applies nothing and alarms.

## 5. Refund

The service is refundable only while Game has not applied it. After `COMMITTED` there is no automatic refund and no reclaim. The effect stays, used or not.

**Refusal by Game.** When Platform stores a `REJECTED` receipt for a `SERVICE` DELIVER, it does all of this in the same transaction:

1. credits the full price paid for the unit to the same Wallet, with operation type `store_reversal` and idempotency key `store-service-refund:` + `entitlement_id`;
2. returns the coins to the funding lots they came from, with their original maturity. (r2) Coin maturity §1 applies first: open coin debt is recovered before anything becomes spendable, and coins of a reversed purchase never come back as a refund;
3. revokes the entitlement and marks the unit `REFUNDED`.

The player's history shows the credit as `STORE_REVERSAL`. The one exception is `STORE_OPERATION_CONFLICT`: it does not prove that nothing was applied, so the unit goes to manual review and no coins move.

If the transaction fails for a reason that can pass, neither the credit nor the receipt commits. Platform answers `503` and Game republishes.

(r2) If the Wallet refuses the credit for a reason that no retry removes (the account is closed, or a unit reopened by a restore no longer has reserved capacity and the balance is full), Platform stores the receipt, revokes the entitlement, marks the unit `REFUNDED`, moves no coins, records the amount as an owed refund for support and alarms. Every rule for a `REFUNDED` unit applies to it, §7 included, so no later restore can deliver it. The unit counts as decided, so it holds up neither Game's outbox nor a restore. Support pays an owed refund with the same idempotency key.

This replaces, for `SERVICE` only, the discretionary support refund of S-6.

**Refund before delivery.** While the DELIVER has no receipt, support may ask for a refund. Platform writes one `REVOKE_UNCLAIMED` intent with `unit_kind` = `SERVICE`; the other members are as in wire §5.5. For this kind it is allowed before a DELIVER receipt exists. Game takes the lock of the DELIVER operation and decides both in one transaction:

| State in Game | REVOKE_UNCLAIMED | DELIVER |
|---|---|---|
| not decided | `COMMITTED` / `STORE_OK`, `revoked_quantity` = `1` | `REJECTED` / `STORE_LINE_REVOKED` |
| applied | `REJECTED` / `STORE_LINE_ALREADY_CLAIMED` | the stored receipt, unchanged |
| already rejected, other than `STORE_OPERATION_CONFLICT` | `COMMITTED` / `STORE_OK`, `revoked_quantity` = `1` | the stored receipt, unchanged |
| (r2) rejected with `STORE_OPERATION_CONFLICT` | `REJECTED` / `STORE_OPERATION_CONFLICT` | the stored receipt, unchanged; the unit stays in manual review |

(r2) The transaction that marks the unit `REFUNDED` also closes an open `REVOKE_UNCLAIMED` for it. That operation is then neither listed as pending nor counted as outstanding. A receipt that Game has already decided for it is still accepted and credits nothing. A chargeback while the DELIVER is pending uses the same `REVOKE_UNCLAIMED` with reason `CHARGEBACK`; the credit follows step 2 above.

Only the DELIVER receipt moves money. The REVOKE_UNCLAIMED receipt never credits, so the two receipts can arrive in any order and the player is credited once.

(r2) `STORE_LINE_ALREADY_CLAIMED` here is the ordinary end of a lost race. The unit stays delivered, needs no manual review and does not restrict the account.

`RECLAIM`, `FLAG` and `CLAIM` are never issued for `SERVICE`. A chargeback of the coins behind an applied service follows S-4: account lock and manual review, no change in Game.

## 6. What the player sees

| Situation | Player sees | Coins |
|---|---|---|
| check fails before purchase | the reason, nothing sold | not charged |
| Game refuses after payment | the reason, and that the refund appears in the coin history | returned in full; (r2) an owed refund or a manual review is paid or settled by support, so Game never states that coins were already returned |
| answer lost, or character offline | "being processed" | charged, delivered or returned later |
| applied | the effect | charged |

## 7. Restore

Wire §7 applies, with one addition: a refunded unit must never be delivered.

- The restore notice reopens neither the DELIVER nor (r2) the `REVOKE_UNCLAIMED` of a `REFUNDED` unit. The unit, its receipt and the refund stay as they are, and they do not count as outstanding.
- `ReadStoreOperationIntentV1` gains one answer, for a DELIVER and (r2) a `REVOKE_UNCLAIMED`:

  | Status | Body | Meaning | Game |
  |---|---|---|---|
  | `200` | the intent | the unit may be decided | decides it |
  | `409` | empty | the unit is `REFUNDED`, and nothing else | stores a local decision for that `operation_id` (`STORE_LINE_REVOKED` for a DELIVER, `STORE_OK` for a `REVOKE_UNCLAIMED`), publishes nothing, keeps it out of the receipt outbox and releases the reservation |
  | `404` or any other | as in the wire contract | no decision | leaves the operation pending |

  Platform never answers `409` on this route for another reason.
- The order after a restore is fixed: Game sends the restore notice of the new recovery generation, Platform accepts it, and only then does Game read the intent. Game applies a service only after a read made in the current generation. A read from before the accepted notice does not count.
- A `COMMITTED` service whose effect the restore lost is reopened and decided again once. If Game now rejects it, §5 refunds it. The effect and its receipt share one transaction, so a missing receipt in the restored store proves a missing effect.
- In the reconcile listing a refunded DELIVER is `REJECTED`. If Game has no receipt for it, or (r2) for the `REVOKE_UNCLAIMED` of a `REFUNDED` unit, that is the local decision above, not an alarm.
- (r2) If Game holds a `COMMITTED` effect for a unit that Platform holds as `REFUNDED`, a store from an abandoned timeline was restored. Platform answers its receipt with `409` and alarms, and both sides leave coins and effect alone until a person decides. A second restore never uses a point of an abandoned timeline.
- (r2) Reopening a `COMMITTED` service reserves incoming capacity again where it fits. Where it does not, the notice still succeeds and §5 covers a later refusal.

A Platform restore stays covered by the open fence (Q6). Purchases stay off on any stack where Platform can be restored without it.

## 8. Relation to the Prey amendment

The [Prey Store amendment](OTERYN_V2_PREY_STORE_ENTITLEMENT_AMENDMENT_2026-11-29.md) defines `PREY_PERMANENT_SLOT` and `PREY_WILDCARD` on separate `v2` routes with other offer keys. Its ownership rules stay in force for Game: wildcards and the permanent slot belong to the account and world. For one world, the `oteryn.store.prey.v2` capability and `SERVICE` offers for Prey must not be on sale together, because both would sell the same slot. Game refuses the `SERVICE` Prey offers for a world where its v2 sales are selected. As a second guard, Platform treats that configuration as invalid and answers `503` on the purchase routes.

## 9. Rollout

1. Agreement of Oteryn-Game on this text and the fixtures, revision 2 included.
2. Platform and Game each merge support with `SERVICE` absent from `enabled_unit_kinds`.
3. Game publishes the catalogue with the 34 units as `SERVICE`; Platform imports and activates that revision.
4. `SERVICE` is enabled on the shared test stack only, after the scenarios of §10 pass.

Rollback: remove `SERVICE` from `enabled_unit_kinds`. Paid operations keep being delivered or refunded.

## 10. Scenarios to prove

1. Buy and apply one offer of each group in §1; one debit, one effect, one receipt.
2. Lose the purchase answer, then the receipt acknowledgement; retry both; still one debit and one effect.
3. Name taken between purchase and delivery: rejected, full refund, history shows it, retried receipt credits nothing more.
4. Wildcards over the limit: rejected as a whole, full refund.
5. Refund request against a pending delivery, raced with the delivery: exactly one of applied or refunded.
6. Refund request after the service was applied: refused, no coins move.
7. Restore Game to before a rejection that was refunded: the service is not applied.
8. Restore Game to before an applied service: applied once more or refunded, never both.
9. `STORE_OPERATION_CONFLICT`: manual review, no credit.
10. `SERVICE` not enabled: `PURCHASE_DISABLED`, no debit. Outfits and mounts: `PURCHASE_DISABLED` also when `COSMETIC` is listed.
11. A `SERVICE` offer in the portal checkout is refused.
12. A second copy of a blessing is delivered. A second purchase of an owned hireling unlock is rejected and refunded.
13. The hireling chosen for a rename or sex change is sold before delivery: rejected, full refund.
14. Game rolls back to a build without `SERVICE`: the unit stays pending and is decided after the upgrade.
15. (r2) Restore with every character offline: each reopened service gets a receipt and admission opens.
16. (r2) Refund to an account with a full balance or a closed account: paid from the reserved capacity, or recorded as owed, and never retried without end.
17. (r2) Restore Game to before a refund request that was already settled: Game publishes no second receipt for either operation.
18. (r2) Portal rename and Store rename for the same character: only one is open at a time.
19. (r2) A refused purchase releases the reserved name.
20. (r2) The 33rd undecided service of one account is refused with no debit. The purchases of other accounts go on. At `max_pending_services` only `SERVICE` purchases are refused.
21. (r2) Refund request and rejection in both orders, also across a restore: no operation stays pending or outstanding.
22. (r2) Chargeback of the funding purchase while the delivery is pending: the reversed coins do not become spendable again.
23. (r2) Coin maturity active, or a revision that still holds the offer as another kind: terminal refusal, no debit.
