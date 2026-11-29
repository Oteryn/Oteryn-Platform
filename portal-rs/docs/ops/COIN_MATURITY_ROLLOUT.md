# Coin maturity rollout

Use the accepted
[Coin maturity amendment](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md)
as the activation contract. The source citations below describe Platform base
`07faf8e11763beb114c4a2b34ac75d173acbb010`. Qualify the exact Platform and Game release pair before
enabling fresh effects in any authority/world scope.

**Production is blocked at this base.** The Wallet and sandbox credit paths have maturity support,
while Bazaar's coin reserve still uses aggregate available balance and its seller payout is a plain
Wallet credit. The Game coin router serves v1 and maps maturity and recovery refusals to legacy
codes. Those paths alone cannot satisfy the amendment. Keep live credits, pending-funded Bazaar and
fresh v2 effects closed until the integrated release passes the gates below.
`portal-rs/crates/payments/src/coin_store.rs:1388`,
`portal-rs/crates/bazaar/src/game/coin_ports.rs:199`,
`portal-rs/crates/bazaar/src/game/coin_ports.rs:453`, `portal-rs/crates/wallet/src/wire.rs:18`,
`portal-rs/crates/wallet/src/wire.rs:162`,
`docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:103`.

## Configuration and rollback

Record the approved values for each role and scope and restart every affected process with matching
configuration. The Wallet ledger and coin checkout service capture maturity at construction, and the
Bazaar runtime parses its settings when built. `portal-rs/crates/wallet/src/ledger.rs:42`,
`portal-rs/crates/payments/src/coin_store.rs:391`,
`portal-rs/crates/bazaar/src/game/runtime/config.rs:112`.

### `OTERYN_COIN_MATURITY_ENABLED`

Only literal `true` enables maturity. Unset is off. Existing untracked balances open fully eligible
under the contract. `portal-rs/crates/wallet/src/maturity.rs:6`,
`portal-rs/crates/wallet/src/maturity.rs:208`,
`docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:13`.

**Rollback.** Before maturity records or obligations exist, unset or set `false` after fencing
issuance. Once lots or allocations exist, retain enforcing binaries and accounting. Fence fresh
credits and affected debits/reserves while reconciling. The off path skips maturity accounting,
including at credit. `portal-rs/crates/wallet/src/ledger.rs:104`,
`portal-rs/crates/payments/src/coin_store.rs:1388`.

### `OTERYN_BAZAAR_TIBIA_FUNDING`

Only literal `true` enables the listing marker in the Bazaar runtime, which requires
`OTERYN_BAZAAR_ENABLED=true`. The funding rule applies to marked coin-denominated character
auctions. Coin fixed-price, gold, item and unmarked legacy flows keep their existing funding rules.
`portal-rs/crates/bazaar/src/game/runtime/config.rs:9`,
`portal-rs/crates/bazaar/src/game/runtime/config.rs:112`,
`portal-rs/crates/bazaar/src/game/runtime/config.rs:231`,
`portal-rs/crates/bazaar/src/game/runtime/mod.rs:386`,
`portal-rs/crates/bazaar/src/repository.rs:772`.

**Rollback.** Unset or set `false` to stop marking new listings. Existing marked auctions retain
their reserve rule and stored deadlines. Keep the compatible worker and original receipt routes
available for payment, expiry and return. Fence affected scopes if unsafe to advance.
`portal-rs/crates/bazaar/src/game/runtime/funding.rs:146`,
`portal-rs/crates/bazaar/src/game/runtime/funding.rs:215`,
`portal-rs/crates/bazaar/src/repository.rs:772`.

### `OTERYN_BAZAAR_PAYMENT_WINDOW_HOURS`

Positive decimal integer without leading zeroes, up to `u32::MAX`. Default `72` elapsed hours. A
marked auction's close writes the deadline from `ends_at`, even if its worker runs late.
`portal-rs/crates/bazaar/src/game/runtime/config.rs:232`,
`portal-rs/crates/bazaar/src/game/game_wire.rs:124`,
`portal-rs/crates/bazaar/src/game/runtime/funding.rs:70`.

**Rollback.** Restore the previous approved setting or unset for `72`. The change applies to
subsequent closes. Preserve all stored deadlines.
`portal-rs/migrations/20261129150000_integration_bazaar_tibia_funding.sql:6`.

### `OTERYN_COINS_V2_WIRE`

Requested rollout setting with no reader at this base. Verify its actual parser, default, routes and
scope on the integrated candidate before using it. The base's coin router is v1.
`portal-rs/crates/wallet/src/wire.rs:18`, `portal-rs/crates/wallet/src/wire.rs:38`.

**Rollback.** At this base it has no effect. On a qualified candidate, withdraw fresh v2 admission
on both sides and use the verified off setting only if it preserves original-version reconciliation.
Keep exact committed v1/v2 replay, lookup, settlement and safe release until drained.
`docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:103`.

### `OTERYN_HIBP_CHECK`

Requested rollout setting with no reader at this base. Registration abuse checks and password reset
use the fail-closed checker. Its implemented override is `OTERYN_PWNED_PASSWORDS_URL`.
`portal-rs/crates/identity/src/abuse.rs:144`, `portal-rs/crates/identity/src/reset.rs:164`,
`portal-rs/crates/identity/src/breach.rs:24`, `portal-rs/crates/identity/src/breach.rs:55`.

**Rollback.** Changing it has no effect at this base. Recover an unhealthy checker by restoring the
last verified range-source configuration. Keep password-setting paths closed on unavailable
evidence. Qualify any future off behavior separately before rollout.
`portal-rs/crates/identity/src/breach.rs:97`, `portal-rs/crates/identity/src/breach.rs:172`.

### `OTERYN_HIBP_MIN_COUNT`

Requested rollout setting with no reader at this base. Every positive match is refused. Zero-count
padding is discarded and the cache stores suffixes only.
`portal-rs/crates/identity/src/breach.rs:110`, `portal-rs/crates/identity/src/breach.rs:132`,
`portal-rs/crates/identity/src/breach.rs:148`.

**Rollback.** Changing it has no effect at this base. If implemented later, verify the previous
threshold and cache compatibility before restoring it. Prove below, at and above threshold cases on
both cached and fresh ranges.

## Activation order and Game prerequisites

1. **Migrate with fresh effects closed.** Retain a pre-change checkpoint and record the migration
   versions on the staging copy and the deployment candidate. Run the portal's `migrate` role before
   starting the new serving and worker binaries. Preserve the outgoing guard tables, maturity lots,
   allocations, receipt snapshots, listing markers, windows and annulments.
   `portal-rs/bin/oteryn-portal/src/main.rs:195`, `portal-rs/crates/db/src/lib.rs:9`,
   `portal-rs/migrations/20261129120000_integration_wallet_outgoing_guard.sql:1`,
   `portal-rs/migrations/20261129140000_integration_coin_maturity_lots.sql:1`,
   `portal-rs/migrations/20261129150000_integration_bazaar_tibia_funding.sql:1`.
2. **Qualify password screening independently.** It has no code dependency on the coin flags at this
   base. Exercise registration and reset with the approved range source and verify fail-closed
   behavior before qualifying account recovery. If the candidate implements the two HIBP settings,
   confirm the approved threshold before enabling the check and verify fresh and cached behavior.
   `portal-rs/crates/identity/src/abuse.rs:144`, `portal-rs/crates/identity/src/reset.rs:164`,
   `portal-rs/crates/identity/src/breach.rs:97`.
3. **Obtain Game sign-off for the scope.** Require authenticated producer and consumer support for
   the exact selected coin, Store and Bazaar maturity revisions, peer and authority/world scope. Pin
   canonical fixtures to both release heads. Absent, stale or mismatched capability must refuse
   fresh effects before any debit, reserve, offer, grant, escrow intent or handoff. Include
   listing/discovery, exact reads, issuance and receipt ingest. Preserve stored v1 bytes/digests and
   routes for existing obligations, and refuse legacy projections that would present pending funds
   as transferable. `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:94`,
   `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:103`,
   `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:105`.
4. **Require §4 asset clearance before pending-funded Bazaar admission.** Game must sign explicit
   coverage and zero conveyed transferable value under character/custody locks, bound to the
   listing, seller, character, world, lock and asset revisions, snapshot digest, policy and recovery
   generation. Cover nested inventory, equipment, depot, inbox, stash, gold/bank, escrow and
   deferred character-keyed deliveries, including uncollected boss rewards. Game must fence or
   invalidate clearance on surveyed writes and recheck the immutable sale, buyer and funding binding
   at transfer binding and ownership commit. Unknown or incomplete coverage means matured-only
   funding. If accepted clearance later breaks, use the non-buyer-fault return path without forfeit.
   Enforce the onward cross-account ownership fence until the latest maturity used, including after
   relocation or restore. `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:59`,
   `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:62`.
5. **Qualify restore before market v2 or real credits.** Require independent Platform request/effect
   evidence across PITR and a durable cross-ledger inventory of acknowledged and interrupted Game
   fills. Fence fresh writes and stale generations during restore. A timeout or lookup miss leaves
   the effect unresolved. For `NO_SETTLEMENT`, require complete authoritative Platform evidence and
   a permanent tombstone serialized on the original fill key. Game verifies the proof, closes the
   fill and returns surviving take escrow once under the stable release identity. For manual BUY
   takes, also require the exact Platform per-take seller reservation release and Game parent and
   child terminal receipts. Preserve the standing BUY quantity and maker escrow. Reopen only with
   matched receipts/checkpoint and zero unresolved effects.
   `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:111`,
   `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:121`,
   `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:123`,
   `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:134`.
6. **Enable enforcement before opening issuance.** With fresh effects still fenced, enable
   `OTERYN_COIN_MATURITY_ENABLED=true` consistently across the writer, readers and all Wallet sinks.
   Prove own-use classification, outgoing recovery and step-up, and protected legacy entry points.
   Enable the verified `OTERYN_COINS_V2_WIRE` setting only after the bilateral capability and
   restore gates pass. Set `OTERYN_BAZAAR_PAYMENT_WINDOW_HOURS=72` before enabling
   `OTERYN_BAZAAR_TIBIA_FUNDING=true` for new auctions. Prove the §4 funding path on the integrated
   release before opening the scope. These are operator dependencies. The base parses Bazaar funding
   independently of the Wallet flag. `portal-rs/crates/wallet/src/ledger.rs:42`,
   `portal-rs/crates/bazaar/src/game/runtime/config.rs:231`,
   `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:103`.
7. **Keep real purchase credits last.** Qualify authenticated method, market/authentication class,
   capture timestamp, dispute history and cumulative reversal evidence before any live credit, with
   every reachable sink and restore drill passing. The pinned native checkout is sandbox-only, in
   testing/preprod, and controlled by `PORTAL_COIN_PURCHASES_ENABLED`. Browser test checkout is
   limited to testing. `portal-rs/bin/oteryn-portal/src/coin_purchases.rs:29`,
   `portal-rs/crates/payments/src/coin.rs:303`, `portal-rs/crates/store/src/web_payments.rs:343`,
   `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:70`.

## Staging verification

Record both release SHAs, effective flag values, scope and recovery generation. Use sandbox payments
and disposable accounts. Capture operation IDs, deadlines, dispositions and matching receipts. Use a
real PostgreSQL test database for the existing suites below and require the cases to reach their
assertions. Provide `PORTAL_TEST_DATABASE_URL` through the isolated test environment. Treat a
database skip as missing evidence. `portal-rs/crates/wallet/tests/postgres.rs:68`.

From `portal-rs`, run these Platform regression cases before the cross-peer
drills. Retain the named results from the PostgreSQL-backed runs.

```sh
cargo test --locked -p oteryn-wallet --test postgres maturity -- --nocapture
cargo test --locked -p oteryn-bazaar --lib tibia_ -- --nocapture
cargo test --locked -p oteryn-admin --lib wallet_actions_require_permission_and_csrf_and_write_audit -- --nocapture
```

- [ ] **Flag-off and migration baseline.** Migrate a representative database, boot with features
  off, and verify legacy full-maximum bids, credit and replay. Compare existing canonical
  request/receipt bytes, lengths and digests on both peers before and after migration. Mixed-version
  requests must produce the contracted refusal without a new effect.
  `portal-rs/crates/wallet/tests/postgres/maturity.rs:487`,
  `portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs:904`,
  `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:109`.
- [ ] **Purchase and Wallet.** Verify quoted and captured dates, approved method defaults (30 days,
  designated methods 180 days), and trust (90 days, three distinct qualifying purchases, Active,
  confirmed MFA, no disputes and verified method evidence). Lose trust between quote and capture and
  prove the standard hold returns. Verify the 500 earned plus 1,000 pending own-use example, exact
  maturity equality, pending/transferable/reserved conservation, ordering for equal dates, and
  partial refund to original lots on replay. Exercise browser and Game own-use, transfer, market
  SELL/take BUY and Store value-out, including refusal for unknown delivery policy.
  `portal-rs/crates/wallet/tests/postgres/maturity.rs:120`,
  `portal-rs/crates/wallet/tests/postgres/maturity.rs:254`,
  `portal-rs/crates/wallet/tests/postgres/maturity.rs:368`,
  `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:11`.
- [ ] **Auction funding and expiry.** Verify `ceil(maximum / 10)`, top-up of just the increase,
  release of losers and excess reserve, first listing free, the default 50 TC subsequent deposit, and seller cancellation
  refused after the first bid. Check automatic full funding and winner-only manual Wallet payment with step-up
  against the stored deadline. Race pay against expiry and prove a late checkout credits the Wallet
  only. Verify `ANNULLED` for nonpayment with a house forfeit equal to the lesser of the original
  reserve and price, actual seller deposit refund (or zero-fee reason), no ownership handoff, and
  one receipt-bound return on replay. Restart with funding disabled and prove old
  windows keep their deadlines and disposition rules.
  `portal-rs/crates/bazaar/src/game/runtime/config.rs:10`,
  `portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs:484`,
  `portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs:547`,
  `portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs:601`,
  `portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs:780`,
  `portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs:831`.
- [ ] **Game clearance and inherited lots.** Prove missing, stale and mismatched proof, nested
  assets, uncollected rewards and racing custody mutations refuse pending funding or handoff. Prove
  mature-funded continuity. Chain two cleared sales and verify original maturity dates, exact
  proportional seller net, inherited-lot ordering, onward ownership fencing, and reversal liability
  on the directly funded seller. Exercise dispute before payment credit, during a waiting hold,
  during ambiguous handoff and after a completed sale. Reconcile the original handoff before
  assigning liability and verify no repeat or downstream debit.
  `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:59`,
  `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:68`,
  `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:142`.
- [ ] **Outgoing authorization and staff.** Exercise first recipient and above-threshold step-up,
  expired and replayed proofs, exactly-once notices, and recovery deadlines on a pre-existing SELL,
  including manual and background fills. Verify own-use continues. Test unauthorized/self-target
  requests, freeze, separate lift and unfreeze, a later credential event starting a new hold, and a
  transfer reversal with recipient shortfall and exact replay. Verify all committed actions in the
  audit. `portal-rs/crates/admin/src/commerce/tests.rs:2896`,
  `portal-rs/crates/admin/src/commerce/tests.rs:3083`,
  `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:80`.
- [ ] **Restore and mixed wire.** Drill a lost response after the coin commit, including a
  previously acknowledged Game fill, and a surviving take hold before the coin commit. Drill
  `NO_SETTLEMENT` including the manual BUY parent/child path, lost release acknowledgement and
  repeated restore. Attempt delayed settlement under the tombstoned ID. Prove historical exact
  replay and v2 HTTP 409 refusals `coins_pending_maturity`, `outgoing_recovery_hold` and
  `outgoing_confirmation_required`. Verify actor-only amount/deadline details and strict versioned
  shapes.
  Drill Platform PITR before a recovery hold and staff lift, preserving the original deadline,
  reviewed event keys, separate freeze/unfreeze and consumed step-up proofs. Reopen only after exact
  reconciliation, matching evidence and zero unresolved effects.
  `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:98`,
  `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:128`,
  `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:138`.
- [ ] **Password screening.** On registration and reset, exercise clean, positive, zero-padding,
  malformed and unavailable ranges and a complete cache hit. Verify failed checks create no
  credential change or Wallet recovery event. If the integrated candidate implements either HIBP
  setting, repeat with each approved setting and validate cache semantics and availability.
  `portal-rs/crates/identity/src/breach.rs:97`, `portal-rs/crates/identity/src/breach.rs:148`,
  `portal-rs/crates/identity/src/reset.rs:164`.

## Monitoring and stop conditions

Compare with the flag-off staging baseline per instance and scope. Use matched route patterns and
status class for HTTP metrics. Correlate with durable request/operation IDs during investigation.
Keep credential material, password hashes, range prefixes and request bodies out of rollout logs.

- **Protected `/metrics`.** Watch `portal_http_requests_total` and
  `portal_http_request_duration_seconds` for new 4xx/5xx and latency changes on instrumented Wallet,
  Bazaar and Identity routes. Counters group status classes, so verify typed refusals using
  controlled probes and receipts. Watch `portal_metrics_db_up`, `portal_db_pool_connections`,
  `portal_worker_jobs{state="dead"}`, `portal_outbox_backlog`, `portal_outbox_oldest_age_seconds`
  and `portal_mail_outbox_backlog`. These are aggregate metrics.
  `portal-rs/crates/web/src/observability.rs:101`, `portal-rs/crates/web/src/observability.rs:385`,
  `portal-rs/crates/web/src/observability.rs:411`, `portal-rs/crates/web/src/observability.rs:449`.
- **Worker and HTTP errors.** Check `migrations applied`, `portal stopped`,
  `portal error recording unavailable` and inspect the `bazaar.authority` outbox job's last error
  for `bazaar authority reconciliation failed`. Investigate custody drift, changed resync evidence
  and unavailable receipts against the original operation and generation.
  `portal-rs/bin/oteryn-portal/src/main.rs:119`, `portal-rs/bin/oteryn-portal/src/main.rs:197`,
  `portal-rs/crates/web/src/observability.rs:290`, `portal-rs/bin/oteryn-portal/src/worker.rs:572`,
  `portal-rs/crates/bazaar/src/game/runtime/worker.rs:16`.
- **Wallet and checkout.** From read-only evidence track pending and transferable quantities,
  allocation/receipt mismatches, blocked fresh effects, debt and `coin_purchase.payment_held` and
  `coin_purchase.reversal_recorded` audit events. In v1, `insufficient_transferable` and
  `transfer_blocked` aggregate multiple refusal reasons.
  `portal-rs/crates/wallet/src/maturity.rs:208`, `portal-rs/crates/wallet/src/wire.rs:162`,
  `portal-rs/crates/payments/src/coin_store.rs:1345`,
  `portal-rs/crates/payments/src/coin_store.rs:1602`.
- **Bazaar and Game.** Track unpaid windows (exclude fully funded and annulled listings), their time
  past deadline, unacknowledged handoffs/returns, annulment counts and amounts, and the independent
  inventory's unresolved effects. Match each annulment's forfeit and refund operation (or zero-fee
  reason) and return receipt. Track capability and proof refusals on the integrated peers. These are
  reconciliation checks using durable records, independent of generic scrape counters.
  `portal-rs/migrations/20261129150000_integration_bazaar_tibia_funding.sql:6`,
  `portal-rs/crates/bazaar/src/game/runtime/funding.rs:215`,
  `portal-rs/crates/wallet/src/ledger.rs:1479`,
  `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:128`.
- **Password screening.** Track aggregate breached and unavailable outcomes and request latency
  using controlled probes. A clean candidate refused during range-source failure is expected. A
  failed lookup followed by a credential mutation blocks rollout.
  `portal-rs/crates/identity/src/breach.rs:97`, `portal-rs/crates/identity/src/reset.rs:180`.

On any balance/conservation violation, unauthorized effect, duplicate credit, incompatible receipt
or unexplained custody gap, stop widening rollout. Fence fresh effects for the affected scope and
preserve recovery authority for authenticated reconciliation. Match the original operations and
receipts before reopening. Keep any ambiguous gold or coin hold until the original effect is proved.
`docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:117`,
`docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:136`.

### Durable effects during rollback

Roll back fresh admission before changing accounting or wire configuration. Treat applied migrations
as forward-only operationally. Leave the migration history, enum, lot evidence, ledger rows,
windows, guards and receipts in place. Check compatibility before any binary rollback that could
encounter a new state. Use the qualified PITR fence and independent inventory for database
restoration. A flag change or an older binary cannot undo a committed house forfeit, deposit refund,
reversal or Game ownership write. A forfeit retains its original Wallet key and annulment record.
Correct a proven error through an authorized, separately audited compensating action and reconcile
custody. Keep issued handoffs bound to their original receipt even if new admissions are disabled.
`portal-rs/crates/db/src/lib.rs:9`,
`portal-rs/migrations/20261129140000_integration_coin_maturity_lots.sql:20`,
`portal-rs/migrations/20261129150000_integration_bazaar_tibia_funding.sql:1`,
`portal-rs/migrations/20261129150000_integration_bazaar_tibia_funding.sql:19`,
`portal-rs/crates/bazaar/src/game/runtime/funding.rs:260`,
`docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:136`.

## Staff procedures

Use **Admin → Commerce** (`/admin/commerce`) with the approved admin panel,
`OTERYN_ADMIN_COMMERCE=true` and `OTERYN_WALLET_ENABLED=true`. Sign in with verified MFA and require
`admin.access` and `marketplace.manage` (`ManageMarketplace`). Use the CSRF-protected form with a
10–500 character reason, immutable target UUIDv7 and the form's request ID. Deny self-targets,
including either party of a reversal. For an uncertain response inspect operation/audit status and
retry the exact request with the same actor, target, command, reason and ID. A changed binding
conflicts. `portal-rs/crates/admin/src/commerce/http.rs:54`,
`portal-rs/crates/admin/src/commerce/http.rs:89`,
`portal-rs/crates/admin/src/commerce/page.html:28`, `portal-rs/crates/admin/src/commerce/mod.rs:58`,
`portal-rs/crates/admin/src/commerce/mod.rs:201`, `portal-rs/crates/admin/src/commerce/mod.rs:234`,
`portal-rs/crates/admin/src/commerce/mod.rs:298`, `portal-rs/crates/admin/src/commerce/mod.rs:517`,
`portal-rs/crates/admin/src/rbac/catalog.rs:265`,
`portal-rs/crates/admin/src/rbac/catalog.rs:314`.

### Freeze outgoing coins

Select `freeze-outgoing` for the account UUID. Enter a reason code of 1–64 lowercase ASCII letters,
digits or underscores and a review reason. Confirm `wallet.outgoing_frozen` and an active guard.
Reconcile any already-issued operations against their original intents.
`portal-rs/crates/admin/src/commerce/http.rs:477`, `portal-rs/crates/wallet/src/outgoing.rs:54`.

### Unfreeze outgoing coins

After review, submit `unfreeze-outgoing` for the account with a separate request ID and reason.
Verify `wallet.outgoing_unfrozen` and the guard state. A credential hold or debt may still block
outgoing value. `portal-rs/crates/admin/src/commerce/http.rs:480`,
`portal-rs/crates/wallet/src/outgoing.rs:8`, `portal-rs/crates/wallet/src/outgoing.rs:89`.

### Lift the recovery hold early

Review the completed credential events visible for the target and record the reason in
`lift-recovery-hold`. Confirm `wallet.recovery_hold_lifted` and the reviewed event keys in
`wallet_lifted_credential_events`. The base records all currently visible keys for the account.
Verify the candidate's reviewed-event binding during staging. A later event starts a new hold. An
active staff freeze requires its own unfreeze request and audit. Keep the accepted 24-hour policy
and verify original deadlines across restore. `portal-rs/crates/admin/src/commerce/http.rs:481`,
`portal-rs/crates/wallet/src/outgoing.rs:6`, `portal-rs/crates/wallet/src/outgoing.rs:116`,
`docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:86`.

### Reverse a completed transfer

Select `reverse-transfer` with the original transfer operation UUID and evidence-based reason.
Verify `wallet.transfer_reversed`, the reversal keyed to that transfer, the sender credit and the
recipient debit or debt for any shortfall. Repeat only with the original request binding. Provider
refund/chargeback instead enters through the verified payment event workflow. Keep disputed or
ambiguous Bazaar funds under their original reconciliation rules, with completed-sale liability
assigned per §4. `portal-rs/crates/admin/src/commerce/http.rs:482`,
`portal-rs/crates/wallet/src/ledger.rs:1328`, `portal-rs/crates/payments/src/coin_store.rs:1315`,
`docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:60`.
