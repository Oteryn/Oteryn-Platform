# B46 Platform triage (2026-11-29)

## Status

`OWNER DECISION RECORD AND AMENDMENT REVIEW STATUS`

Product decisions below are dated 2026-11-29. Repaired proposals are pending re-review. Each amendment's activation prerequisites apply independently of its review status.

| Item | Decision | Doc path |
|---|---|---|
| prg-001 + prg-005 · Prey Store entitlement | REPAIRED PROPOSAL, DEFAULT-OFF. D251 shares wildcards and permanent unlocks per account/world. Slot 1 is free. Slot 2 comes with Premium or a preserved permanent grant. Slot 3 is 900 TC. Wildcards cost 10 TC each or 50 TC for five. `Oteryn/Oteryn-Game@4c4855130d53a7f9f4bfe4af926a6b1a139bd3ca:reviews/revplat46_57ad3cd2.md:18` | [Prey Store entitlement amendment](OTERYN_V2_PREY_STORE_ENTITLEMENT_AMENDMENT_2026-11-29.md) |
| prg-031 · Premium Time pack export (S-5) | REPAIRED PROPOSAL. Game exports the four rows for Platform purchase. Native Game Buy requires a future amendment. Existing Premium purchase and snapshot rules govern grant and consumption. | [Premium Time pack export amendment](OTERYN_V2_PREMIUM_TIME_PACK_EXPORT_AMENDMENT_2026-11-29.md) |
| prg-045 + soc-081 · Character and world transfer | Bazaar account transfer is covered by the [Character Transfer Contract](CHARACTER_TRANSFER_CONTRACT.md). World transfer is a REPAIRED PROPOSAL, DEFAULT-OFF. Transfer is immediate after the durable transfer-specific logout barrier. Game remains `CHAR_CMD_UNSUPPORTED` until the consumer proves it. `Oteryn/Oteryn-Game@4c4855130d53a7f9f4bfe4af926a6b1a139bd3ca:reviews/revplat46_57ad3cd2.md:95` | [World transfer amendment](OTERYN_V2_WORLD_TRANSFER_AMENDMENT_2026-11-29.md) |
| soc-077 · IP bans | ACCEPTED, DEFAULT-OFF. Platform owns decisions. Gateway and Game verify trusted ingress. Activation requires the v2 projection, checkpoint, restore, capability and old-bytes tests. | [IP ban ownership amendment](OTERYN_V2_IP_BAN_OWNERSHIP_AMENDMENT_2026-11-29.md) |
| soc-078 · Authentication parity | AUDITED. The four scoped Platform capabilities are present. Game source includes account-revocation freshness and revoked-session checks on resume. Deployment and end-to-end proof remain open in this audit. `Oteryn/Oteryn-Game@4c4855130d53a7f9f4bfe4af926a6b1a139bd3ca:reviews/revplat46_57ad3cd2.md:74` | [Authentication parity audit](reviews/B46_AUTH_PARITY_AUDIT_2026-11-29.md) |
| prg-028 · Coin classes | REOPENED. Superseded by the coin maturity amendment (owner 2026-11-29, variant B, 30-day default). | [Coin maturity amendment](OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md) |
| soc-009 · Coin transferability | REOPENED. Superseded by the coin maturity amendment (owner 2026-11-29, variant B, 30-day default). | [Coin maturity amendment](OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md) |
| soc-083 | REOPENED. Superseded by the coin maturity amendment (owner 2026-11-29, variant B, 30-day default). | [Coin maturity amendment](OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md) |
| soc-080 · Bazaar | Oteryn coin sale commission is 10%, already covered by `OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:§1 Purpose, ownership and acceptance boundary (D13)`. LISTING DEPOSIT INTEGRATED in the Platform base. The default for character listings is the first free per account, then a 50 TC deposit returned on sale. [Deposit defaults](../../portal-rs/crates/bazaar/src/game/runtime/config.rs#L10) · [Deposit and sale refund](../../portal-rs/crates/bazaar/src/game/listing_deposit.rs#L15) TibiaWiki lists a 12% commission and a 50 TC listing charge for Global. [TibiaWiki — Char Bazaar](https://www.tibiawiki.com.br/wiki/Char_Bazaar) | [This decision record](B46_PLATFORM_TRIAGE_2026-11-29.md) · [Bazaar contract §1](OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md#1-purpose-ownership-and-acceptance-boundary) |
| soc-085 · VIP product | CLOSED by owner decision. Oteryn will offer no VIP product, following Global's product scope. | [This decision record](B46_PLATFORM_TRIAGE_2026-11-29.md) |
