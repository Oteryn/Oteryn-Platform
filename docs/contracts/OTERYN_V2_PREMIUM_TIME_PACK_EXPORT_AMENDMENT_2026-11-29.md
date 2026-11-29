# Oteryn-v2 Premium Time pack export amendment (2026-11-29)

## Status

`PROPOSED — REPAIRED, PLATFORM PURCHASE ONLY`

prg-031. The [Premium snapshot contract](OTERYN_V2_PREMIUM_TIME_SNAPSHOT_CONTRACT.md) §§4–5 and §8 already specify the account authority that Game reads. The [2026-11-18 Store purchase amendment](OTERYN_V2_PREMIUM_TIME_STORE_PURCHASE_AMENDMENT_2026-11-18.md) specifies the effect of a purchase. This amendment specifies the concrete pack rows that Game publishes under [Store purchase delivery §12, S-5](OTERYN_V2_STORE_PURCHASE_DELIVERY_CONTRACT.md#12-owner-decisions).

## 1. Pack rows

| `offer_key` | Days per offer | `unit_price` (TC) |
|---|---:|---:|
| `premium-30d` | 30 | `"250"` |
| `premium-90d` | 90 | `"750"` |
| `premium-180d` | 180 | `"1500"` |
| `premium-360d` | 360 | `"3000"` |

The 30-day key matches the Platform S-5 purchase test. The other keys follow the same convention. The prices are from the in-game Store listing verified on 2026-11-29. [TibiaWiki — Store](https://www.tibiawiki.com.br/wiki/Store) · [Store purchase test](../../portal-rs/crates/store/src/purchase_tests.rs#L2098)

Each row uses `currency: "COINS"`, `max_quantity: 1`, the Game-authored `purchasable` flag and exactly one unit, with `product_id: "oteryn.premium_time"`, `product_version: "1"`, `unit_kind: "PREMIUM_TIME"`, `grant_key: "premium_time"`, `grant_revision: "1"` and integer `quantity` equal to the listed days. A repeat confirmed purchase uses a new request ID and remains subject to the 366-day grant and 3660-day horizon checks in the Store purchase amendment.

## 2. Game export and Platform-only purchase

Game authors and exports these rows in the canonical S-5 price list for Platform import. Platform activates the exact imported bytes and uses their SHA-256 revision for Platform quotes and purchase validation. This amendment has no native Game quote or Buy for these packs. Game's runtime catalog skips `PREMIUM_TIME`, the native Buy dispatch accepts `ITEM` and `COSMETIC`, and Game's quote conformance test excludes Premium. [S-5 price-list format](fixtures/store-price-list-v1/README.md#store-price-list-v1) · `Oteryn/Oteryn-Game@4c4855130d53a7f9f4bfe4af926a6b1a139bd3ca:reviews/revplat46_57ad3cd2.md:34` (runtime catalog, Buy dispatch and quote test)

Use the existing S-5 `PREMIUM_TIME` kind, the existing purchase binding for offer key, price and revision, and the existing Game DELIVER registration and Premium snapshot lease fence. These rows require no new Game migration, snapshot version or capability bit. The D2(b) runtime importer lacks the Premium binding. A deployment using that artifact must withhold these rows unless it switches to S-5 or separately qualifies a versioned D2(b) mapping selected by explicit mutual capability with an old-bytes compatibility test. [S-5 validator](../../portal-rs/crates/store/src/catalog.rs#L132) · [Runtime mapping](../../portal-rs/crates/store/src/catalog_runtime.rs#L132) · `Oteryn/Oteryn-Game@4c4855130d53a7f9f4bfe4af926a6b1a139bd3ca:reviews/revplat46_57ad3cd2.md:38` (registration store and request contract)

The [November 18 Store purchase amendment](OTERYN_V2_PREMIUM_TIME_STORE_PURCHASE_AMENDMENT_2026-11-18.md#premium-time-store-purchases) controls issuance and duration for these rows. Read Store wire §5.5's duration wording as fulfilment-unit `quantity` in days, allowing all four quantities under product version `"1"`. Read the snapshot contract's original issuance table with the added `STORE_PURCHASE` source. Platform applies each grant by `entitlement_id` in the debit transaction. Game receives registration evidence through DELIVER and derives usability from the snapshot. Premium Store refunds are unavailable under November 18, and operator revocation follows snapshot §2.3. [Store wire duration wording](OTERYN_V2_STORE_WIRE_CONTRACT.md#L354) · [Snapshot issuance table](OTERYN_V2_PREMIUM_TIME_SNAPSHOT_CONTRACT.md#L14) · [Platform grant and rollback](../../portal-rs/crates/store/src/purchase_repository.rs#L403)

## 3. Platform purchase acceptance

For each exported row, demonstrate the exact imported revision yields a Platform quote and confirmed Platform purchase at the specified TC price and grants the specified days. Verify stale quotes refuse, exact retry returns the stored answer without double-extension, grant and horizon cap refusals debit nothing, and Game registers DELIVER and observes the resulting benefit through its existing Premium snapshot. Activation requires the shared Store PITR fence and request index, or qualified equivalent pre-resumption reconciliation. Demonstrate recovery preserves the request, debit, entitlement and delivery identities before enabling purchases. [Platform replay](../../portal-rs/crates/store/src/purchase_repository.rs#L155) · [Store wire PITR prerequisite](OTERYN_V2_STORE_WIRE_CONTRACT.md#L485) · [Platform PITR fence](OTERYN_V2_PLATFORM_PITR_FENCE_PROPOSAL.md#authoritative-fence-and-request-index)

## 4. Future native Game Buy amendment

Native Buy requires a separate amendment to make `PREMIUM_TIME` eligible in Game's runtime catalog and quote set, teach the Game Buy dispatch and unit-kind lookup to accept Premium offers, and route confirmed purchases to Platform with the exact exported key, price, quantity and revision. That amendment must update Game quote conformance and prove the native quote-to-confirmed-Buy path. `Oteryn/Oteryn-Game@4c4855130d53a7f9f4bfe4af926a6b1a139bd3ca:reviews/revplat46_57ad3cd2.md:34` (Game `store/catalogue.rs:125`, `store.rs:153`, `store/platform_price_list_tests.rs:122`)
