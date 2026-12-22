# Premium time season pass rewards

Status: owner decision 2026-12-22. Amends the [premium snapshot contract](OTERYN_V2_PREMIUM_TIME_SNAPSHOT_CONTRACT.md) §1/§2.2 and the issuance source list of the [2026-11-18 purchase amendment](OTERYN_V2_PREMIUM_TIME_STORE_PURCHASE_AMENDMENT_2026-11-18.md).

Issuance sources in v1: OPERATOR_GRANT, REFERRAL, STORE_PURCHASE and SEASON_PASS.

1. **Grant.** Platform applies a SEASON_PASS grant in the transaction that records the player's claim of a `PREMIUM_TIME` pass reward. `duration_days` is the number of days published with the reward. Days merge as in §2.2.
2. **Authority.** The stored progress is the authority: enough season points and, for a paid-track reward, a recorded purchase of the paid track. The browser names only the reward. Publishing a season with a `PREMIUM_TIME` reward needs the §2.5 permission `products.premium.manage` and confirmed MFA, and the database keeps the published season unchanged.
3. **Identity.** The request identity is a UUIDv8 from the first 16 bytes of SHA-256 over `season-pass:premium:v1`, the 16-byte account, season and reward ids, and the track (`free` or `paid`), in that order. A replay changes nothing.
4. **Limits.** One reward gives 1 to 30 days. The rewards of one season give at most 56 days on both tracks together. A grant over the 3660-day cap refuses the claim, records nothing and leaves the reward claimable.
5. **Time.** Points stop at the end of the season. An earned reward has no expiry.
6. **Reversal.** Pass purchases have no automatic refund, and no event revokes granted days automatically. Reversal is the §2.3 operator revocation.

The snapshot wire, its fields and Game's reading of it do not change: a SEASON_PASS grant is one ordinary ledger grant. Platform does not send the source to Game. The rewards are behind the default-off `OTERYN_SEASON_PASS_REWARDS_ENABLED`, which works only with `OTERYN_ENV=testing`.
