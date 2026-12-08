# Character services

T46 implements G-3 v2 with the owner's amendments: the game chooses the deletion
deadline, which must be strictly later than scheduling. Cancellation is strictly
before that deadline; Game rechecks session eligibility in its deciding transaction.
Released-name holds are Game's 30-day policy. World transfer and sex change
share the rev 2 command exchange and are disabled by default.

The browser route is `/{lang}/account/characters/{character}/services` (GET/POST,
`pl` or `en`). Web's session middleware enforces synchronizer CSRF and origin checks
before form extraction. POST also checks sudo against that same live session.
Current account permission, independent LCFA/service freshness, the shared epoch,
restore readiness, lifecycle and pending conflicts are checked again in the request
transaction. Old owners, absent facts and inconsistent projections are denied.
Owner responses are private/no-store. The page lists recent operation states.
Forms require an available sudo route and no outstanding Bazaar custody. Browser
submissions also require the qualified private v2 exchange with the same command
authority as the browser settings.

`web::internal_character_services_router` composes the five proposed v2 routes, v1 commands and restore notices on
the dedicated verified TLS listener. It takes the existing identity map: command
peers use `OTERYN_GAME_CHARACTER_COMMANDS`, service publishers use the separate
`OTERYN_GAME_CHARACTER_SERVICES` group. Never mount this as an unverified public
endpoint. Restore checks the exchange for each command family it needs to reopen.
The v1 pending and read routes cannot reveal v2 service operations. No new worker or outbound Game call is
needed: Game pulls the shared durable command outbox.

## Activation

Every flag defaults to false. `Settings` can be supplied explicitly by listener
composition. Browser configuration reads:

- `OTERYN_CHARACTER_SERVICES_ENABLED`
- `OTERYN_CHARACTER_SERVICES_SCHEDULE_ENABLED`
- `OTERYN_CHARACTER_SERVICES_CANCEL_ENABLED`
- `OTERYN_CHARACTER_SERVICES_RENAME_ENABLED`
- `OTERYN_CHARACTER_SERVICES_WORLD_TRANSFER_ENABLED` and `PORTAL_CHARACTER_SERVICES_WORLD_TRANSFER_CAPABILITY`
- `OTERYN_CHARACTER_SERVICES_SEX_CHANGE_ENABLED` and `PORTAL_CHARACTER_SERVICES_SEX_CHANGE_CAPABILITY`
- `OTERYN_CHARACTER_SERVICES_PROJECTION_ENABLED`
- `OTERYN_CHARACTER_SERVICES_EXCHANGE_ENABLED`
- `OTERYN_WALLET_ENABLED`
- `OTERYN_CHARACTER_SERVICES_COMMAND_AUTHORITY`
- `OTERYN_CHARACTER_SERVICES_PROJECTION_AUTHORITY`
- `OTERYN_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS`
- `OTERYN_CHARACTER_RENAME_PRODUCT_ID`
- `OTERYN_CHARACTER_RENAME_PRODUCT_VERSION`
- `OTERYN_CHARACTER_RENAME_PRICE` (positive integer coin units)

Each placement service requires both its submission flag and its selected Game
capability. World transfer requires an eligible source and at least one distinct
eligible destination, plus Wallet for the 750-Coin charge. Sex change is free
and depends on its own capability. See the [World transfer amendment](../../../../../docs/contracts/OTERYN_V2_WORLD_TRANSFER_AMENDMENT_2026-11-29.md)
for Game rollout and restore prerequisites. Placement decisions that require
restore reopening still require the qualified Game recovery and Platform PITR
procedures in that amendment. A reopened refusal or compensation is listed by
operation ID so Game can re-attest its terminal refusal in the new generation.
Reading that operation does not return executable intent bytes. A surviving
commit preserves its capture. A replacement terminal refusal can compensate a
lost captured transfer only on the authorized reopen.

A later submission clears a committed placement fence after the current
service projection and LCFA agree with the receipt. World transfer also
requires a ready, assigned destination route under admission's Registry and
runtime checks. The owner page previews the same qualification.

The transaction checks the browser quote against the current service price
and refuses stale quotes. Browser freshness is qualified only in `OTERYN_ENV`
`testing`/`preprod`, with a 30-second bound and explicitly configured clock
uncertainty. Production has no implicit clock/freshness allowance. Producer support,
private listener identities, product approval, clock/retention policy and exact
revision qualification remain activation prerequisites, never inferred from a flag.

Scheduling also requires cancellation enabled. Turning off scheduling leaves
cancellation available. Stop new submissions with per-action/master flags while
keeping exchange/projection and Wallet available to drain and reconcile work.
An unavailable account or Wallet during settlement holds the receipt/reservation
for retry, never fabricates financial success.

## Atomicity and restore

One transaction holds restore, account/character and issuer serialization, reserves
coins with Wallet's public transaction API, and inserts immutable intent and price
metadata. The 40-command backlog includes both wire versions. Exact request replay
returns its original operation; a changed request conflicts. At most ten new
orders per account per minute are accepted. Different uncertain operations for one
character cannot reserve concurrently. Expiry and timeout never release funds.

Receipt binding, Wallet capture/release, command terminality and the existing
restore history trigger share a transaction. Settlement has an immutable UUIDv7
idempotency key. Invalid/conflicting receipts leave funds held. Receipt facts never
replace a service snapshot or bump LCFA's v1 revision. A higher shared epoch
invalidates older facts on both read sides; equal-key contradictory snapshots are
quarantined. Post-restore submissions require independently refreshed feeds.

With `OTERYN_COIN_MATURITY_ENABLED=true`, Wallet reserves a same-account fee
from pending lots first and applies the existing debt check. An outgoing freeze
or outbound step-up has no effect on the fee. The reservation pins the Wallet
classification so receipt reconciliation preserves both pre-cutover holds and
maturity-tracked holds across a flag change. An authorized compensation flow can
use `Ledger::refund_own_use_in` with its original capture ID and payer to restore
the captured allocations on their original maturity dates, subject to Wallet's
debt and reversal rules.

A reopened paid operation keeps its original ledger history. A surviving commit
cannot charge again. If authoritative reconciliation replaces its lost commit with
a refusal, the original order grants one free replacement rename. The replacement
holds that credit until a receipt; refusal releases it for retry. If restore reopens
a rejected replacement, its commit must reclaim the still-valid original credit
under lock; another consumer or an invalid original credit denies reconciliation.
A contradictory later restore while that credit is in use denies for reconciliation.

PostgreSQL tests use isolated schemas and `PORTAL_TEST_DATABASE_URL`; when unset,
they print an explicit skip notice. Coverage includes insufficient funds,
concurrent reservations, double-settle, transaction rollback, receipt replay,
refusal, restore/free replacement, projection/epoch conflicts, owner denial,
cancellation boundary, browser CSRF/recent authentication and both wire versions.
