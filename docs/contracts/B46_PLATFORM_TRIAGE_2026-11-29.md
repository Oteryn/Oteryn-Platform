# B46 Platform triage (2026-11-29)

## Status

`OWNER DECISION RECORD AND PROPOSED CONTRACT AMENDMENTS`

Product decisions below are dated 2026-11-29. Proposed amendments require acceptance before activation.

| Item | Decision | Doc path |
|---|---|---|
| A · Prey Store entitlement | PROPOSED. Slot 1 is free. Slot 2 comes with Premium and has no Store offer. Slot 3 is 900 TC once per character. Wildcards cost 10 TC each or 50 TC for five. | [Prey Store entitlement amendment](OTERYN_V2_PREY_STORE_ENTITLEMENT_AMENDMENT_2026-11-29.md) |
| prg-031 · Premium Time pack export (S-5) | Game's Premium authority read is already covered by `OTERYN_V2_PREMIUM_TIME_SNAPSHOT_CONTRACT.md:§§4–5, §8`. Pack purchase semantics are already covered by `OTERYN_V2_PREMIUM_TIME_STORE_PURCHASE_AMENDMENT_2026-11-18.md:Issuance sources in v1`. The S-5 amendment proposes the concrete export rows for Game. | [Premium Time pack export amendment](OTERYN_V2_PREMIUM_TIME_PACK_EXPORT_AMENDMENT_2026-11-29.md) |
| prg-045 + soc-081 · Character and world transfer | Bazaar account ownership transfer is already covered by `CHARACTER_TRANSFER_CONTRACT.md:Bounded operation; Cross-database saga` and `OTERYN_V2_CHARACTER_AUTHORITY_COMMAND_CONTRACT.md:§7 Account / Bazaar ownership transfer`. World transfer is PROPOSED with Platform-forced logout and Wallet hold settlement or release. The save barrier is a Game decision. Current Game result is `CHAR_CMD_UNSUPPORTED`. | [World transfer amendment](OTERYN_V2_WORLD_TRANSFER_AMENDMENT_2026-11-29.md) |
| soc-077 · IP bans | PROPOSED. Platform owns decisions, the login gateway asserts the trusted source address and Game pulls the versioned enforcement stream. | [IP ban ownership amendment](OTERYN_V2_IP_BAN_OWNERSHIP_AMENDMENT_2026-11-29.md) |
| soc-078 · Authentication parity | AUDITED. All four scoped capabilities are present. The audit records workflow differences and the limit of source evidence for Game session revocation. | [Authentication parity audit](reviews/B46_AUTH_PARITY_AUDIT_2026-11-29.md) |
| prg-028 · Coin classes | CLOSED by owner decision. All coins stay transferable, already covered by `OTERYN_V2_COIN_TRANSFER_AND_MARKET_CONTRACT.md:One coin class`. | [Coin transfer and market contract](OTERYN_V2_COIN_TRANSFER_AND_MARKET_CONTRACT.md#one-coin-class) |
| soc-009 · Coin transferability | CLOSED by owner decision. All coins stay transferable, already covered by `OTERYN_V2_COIN_TRANSFER_AND_MARKET_CONTRACT.md:One coin class`. | [Coin transfer and market contract](OTERYN_V2_COIN_TRANSFER_AND_MARKET_CONTRACT.md#one-coin-class) |
| soc-080 · Bazaar | Oteryn coin sale commission is 10%, already covered by `OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:§1 Purpose, ownership and acceptance boundary (D13)`. Proposed amendment to D13's free-listing rule for TC listings per the 2026-11-29 owner decision. The first listing per account is free. Subsequent listings take a 50 TC deposit, returned on sale. TibiaWiki lists a 12% commission and a 50 TC listing charge for Global. [TibiaWiki — Char Bazaar](https://www.tibiawiki.com.br/wiki/Char_Bazaar) | [This decision record](B46_PLATFORM_TRIAGE_2026-11-29.md) · [Bazaar contract §1](OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md#1-purpose-ownership-and-acceptance-boundary) |
| soc-085 · VIP product | CLOSED by owner decision. Oteryn will offer no VIP product, following Global's product scope. | [This decision record](B46_PLATFORM_TRIAGE_2026-11-29.md) |
