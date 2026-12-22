# Season pass qualification (GAP-63 / T89)

## Platform operation

- `OTERYN_SEASON_PASS_ENABLED=true` exposes the Season pass in Play and mounts the private season view and progress, purchase and claim handlers. The flag defaults to off.
- On the configured staff host, an operator with `admin.access`, `events.publish` and a current MFA grant can open `/{lang}/admin/pass/operator` from the staff dashboard. This uses the existing admin panel, host and MFA settings. A season with a `PREMIUM_TIME` reward also needs `products.premium.manage`, the permission for every staff Premium grant. By default `content_editor` does not have it and `platform_admin` does. Without it the editor explains the rule instead of offering Premium rewards, and publication is refused. The server checks it in the publishing transaction. The status page shows the active and next scheduled seasons and current source, Wallet and delivery availability. Publication is audited as `pass.season.published`.
- Submit a JSON object with `id`, RFC 3339 `starts_at` and `ends_at`, positive integer `price` in coins, and arrays `challenges` and `rewards`. Each challenge has `id`, `source` (`portal` or `journal`), `metric`, positive integer `target` and positive integer `xp`. Each reward has `id`, boolean `paid`, positive integer `xp`, `kind` and, for `PREMIUM_TIME`, integer `premium_days`. A reward without `kind` is `COSMETIC` and needs `grant_key` and decimal string `grant_revision`. The editor below the definition adds a Premium reward for you: choose the kind, track, points and days, then select **Add reward**. The server checks the whole definition each time. A refused reward or publication returns the editor with everything you entered. Use distinct UUIDv7 IDs, 1–200 challenges and 1–200 rewards. A season is deliverable only when it has at least one reward and every reward can be delivered; otherwise, including a stored season whose reward list is empty, it is refused at publication and cannot be bought. The start must be in the future, the window 42–56 days, and the reward threshold within the season's total XP. The database refuses overlapping seasons. Published definitions are immutable in the database: it refuses any change to or removal of a season, challenge or reward, and any challenge or reward added after publication. The admin data browser lists the season pass tables and the puzzle answers with every value masked and refuses every edit, insert and delete, including those of player progress and claims. The audit record lists every reward with its track, points, kind and days.
- The qualified Portal metric is `daily_puzzles.solved`. Each correct persisted answer by the signed-in player within the season window contributes one solve. The target cannot exceed three puzzles per UTC date in the season window. An operator needs to schedule enough daily puzzles for the chosen target. The player selects **Sync puzzle progress** on the challenge. The transaction records answer IDs and awards XP only on first completion. The account, solve result, timestamp and XP come from Platform storage.
- The paid track uses the existing Wallet only when `OTERYN_ENV=testing` and `OTERYN_SEASON_PASS_WALLET_ENABLED=true`. An accepted claim shows its support reference.

## Rewards

Owner decision 2026-12-22: the pass may give Premium days as rewards. The price stays fixed, the player sees every reward before buying, nothing is random, and coins, items and gold are never rewards.

- `PREMIUM_TIME` rewards need `OTERYN_SEASON_PASS_REWARDS_ENABLED=true`, `OTERYN_PREMIUM_ENABLED=true` and `OTERYN_ENV=testing`. The flag defaults to off, and outside testing it has no effect. Oracle staging turns it on with the other sandbox sales flags.
- One reward gives 1 to 30 days, the same as the smallest Premium pack in the Store. One season gives at most 56 days on both tracks together, the longest season length. The code and the database both refuse more.
- A claim writes the days to the Premium ledger in the claim transaction, on a request identity fixed by account, season, reward and track. The [Premium amendment](../contracts/OTERYN_V2_PREMIUM_TIME_SEASON_PASS_AMENDMENT_2026-12-22.md) is the contract. Game reads the result from the existing Premium snapshot.
- `COSMETIC` rewards wait for the Game contract. A season that contains one cannot be published or sold. They end with the season, so the pass page promises to keep only Premium rewards.
- When rewards cannot be delivered, publication and purchase are refused and no coins are taken. Progress continues. Premium rewards already earned stay on the pass page and can be claimed when the flag returns, also after the season ends and when sales are off.
- A claim that would take the account over the 3660-day Premium limit is refused, and the reward is kept for later.

### Refund and closure

- The paid track has no automatic refund, and no refund flow touches it.
- Granted days are never taken back automatically: not when a season ends, a flag is turned off or a coin payment is reversed. If support reverses a purchase, an operator decides about the days and uses the existing Premium revocation (snapshot contract §2.3). That revocation ends all remaining Premium time of the account, so grant back the days that came from other sources.
- An account that is closed, suspended or otherwise not eligible for value cannot claim. The Premium ledger keeps its history under its own rules.

## Remaining Game and Store qualification

Premium-day rewards do not wait for these steps. Steps 2 to 4 apply to cosmetic rewards.

1. Agree which G-9/G-11 events count toward each season metric, including catalogue revision, account/character ownership at the event cut, time, stable event identity and replay semantics. The Platform adapter must verify those facts against the accepted journal authority before recording progress.
2. Qualify the Store cosmetic authority read and atomic entitlement/DELIVER issuance. Bind the account, reward and content revision to one operation, and cover transferability and retry behavior in the accepted contract.
3. Qualify a Game consumer and authoritative receipt that binds that operation and reward to the applied effect, including duplicate delivery, contradictory receipts, timeout and reconciliation. Wire the Platform claim adapter and receipt projection only after qualification under a default-off delivery gate. Until then cosmetic claims stay unavailable in configured routes.
4. Run cross-repository qualification for one eligible free claim and one eligible paid claim, repeat each to verify the original receipt, and confirm refusal of a foreign or unearned claim, unknown season and conflicting replay.
