# Oteryn-v2 Premium Time pack export amendment (2026-11-29)

## Status

`PROPOSED — S-5 GAME CATALOG EXPORT`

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

## 2. Export and purchase binding

Game includes these rows in the single versioned S-5 price list alongside its other offers. Game and Platform use the same canonical artifact and SHA-256 revision for quotes and purchase validation. Platform imports the document verbatim and activates the revision through the existing catalog flow. The existing D2(b) runtime catalog projection in Platform has no Premium binding. A deployment using that artifact needs an agreed versioned mapping with equivalent offer and revision binding before it can expose these packs. [S-5 price-list format](fixtures/store-price-list-v1/README.md) · [Runtime projection](../../portal-rs/crates/store/src/catalog_runtime.rs)

Platform applies the grant in the purchase transaction, keyed by the unit's `entitlement_id`. Game treats the DELIVER receipt as registration evidence and reads benefit through the Premium snapshot and its lease fence. Acceptance requires the same catalog revision to produce the same quote and day count in Game and Platform, including stale quote refusal, no double-extension on retry, and no debit on grant-cap refusal. [Store wire §§5.3, 6.1](OTERYN_V2_STORE_WIRE_CONTRACT.md)
