| ID | Gap | Severity | Effort | Oteryn-Game | Owner decision |
| --- | --- | --- | --- | --- | --- |
| [MONEY-01](#money-01-production-payment-provider) | Production payment provider | blocker-for-launch | L | Native qualification | Yes, provider and rails |
| [MONEY-02](#money-02-authoritative-capture-and-dispute-evidence) | Authoritative capture and dispute evidence | blocker-for-launch | L | No | No, once rails selected |
| [MONEY-03](#money-03-durable-provider-intent-recovery) | Durable provider intent recovery | blocker-for-launch | L | No | No |
| [MONEY-04](#money-04-live-webhook-routing-and-event-recovery) | Live webhook routing and event recovery | blocker-for-launch | L | No | No |
| [MONEY-05](#money-05-cumulative-partial-reversals) | Cumulative partial reversals | blocker-for-launch | L | No | No |
| [MONEY-06](#money-06-delivered-top-up-reversal-and-staff-refund) | Delivered top-up reversal and staff refund | blocker-for-launch | L | No | No |
| [MONEY-07](#money-07-provider-and-payout-reconciliation) | Provider and payout reconciliation | blocker-for-launch | L | No | Yes, settlement ownership |
| [MONEY-08](#money-08-native-quote-and-checkout-maturity) | Native quote and checkout maturity | blocker-for-launch | L | Yes | No |
| [MONEY-09](#money-09-cancel-or-recover-an-unpaid-order) | Cancel or recover an unpaid order | important | M | Native UX qualification | Decided 2026-11-29, 24 hours unpaid |
| [MONEY-10](#money-10-browser-store-purchase-composition) | Browser Store purchase composition | blocker-for-launch | L | Yes, targeted grants | No |
| [MONEY-11](#money-11-browser-transfer-production-composition) | Browser transfer production composition | blocker-for-launch | M | No | No |
| [MONEY-12](#money-12-store-v2-and-revision-bound-funding) | Store v2 and revision-bound funding | blocker-for-launch | L | Yes | No |
| [MONEY-13](#money-13-native-step-up-issuance) | Native step-up issuance | blocker-for-launch | L | Yes | No |
| [MONEY-14](#money-14-legacy-market-recovery-fence) | Legacy market recovery fence | blocker-for-launch | M | Yes | No |
| [MONEY-15](#money-15-recovery-deadlines-and-reviewed-event-binding) | Recovery deadlines and reviewed event binding | blocker-for-launch | M | No | No |
| [MONEY-16](#money-16-outbound-money-notices) | Outbound money notices | important | M | For integrated proof | No |
| [MONEY-17](#money-17-pending-funded-character-bazaar) | Pending-funded Character Bazaar | blocker-for-launch | L | Yes | No |
| [MONEY-18](#money-18-cross-ledger-market-restore) | Cross-ledger market restore | blocker-for-launch | L | Yes | No |
| [MONEY-19](#money-19-platform-point-in-time-recovery) | Platform point-in-time recovery | blocker-for-launch | L | Yes | Yes, recovery authority and release |
| [MONEY-20](#money-20-store-reversal-intent-issuance) | Store reversal intent issuance | blocker-for-launch | L | Yes | Yes, downstream reversal policy |
| [MONEY-21](#money-21-paid-delivery-support-resolution) | Paid delivery support resolution | blocker-for-launch | L | Yes, terminal evidence | Decided 2026-11-29, only unspent coins from the original purchase |
| [MONEY-22](#money-22-cosmetic-profile-b-authority) | Cosmetic Profile-B authority | blocker-for-launch | L | Yes | Yes, product binding and rollout |
| [MONEY-23](#money-23-store-delivery-restore-activation) | Store delivery restore activation | blocker-for-launch | L | Yes | Yes, production contract |
| [MONEY-24](#money-24-store-fulfilment-drift-monitoring) | Store fulfilment drift monitoring | important | M | Yes | No |
| [MONEY-25](#money-25-catalogue-four-eyes-and-staff-workflow) | Catalogue four-eyes and staff workflow | important | M | No | No |
| [MONEY-26](#money-26-targeted-codes-delivery-and-history) | Targeted codes delivery and history | important | L | Yes | Yes, code products |
| [MONEY-27](#money-27-item-and-cosmetic-browser-catalogue) | Item and cosmetic browser catalogue | important | M | Yes | Yes, rollout |
| [MONEY-28](#money-28-character-service-compensation-after-capture) | Character service compensation after capture | important | M | For receipt evidence | Yes, compensation policy |
| [MONEY-29](#money-29-player-payment-and-receipt-detail) | Player payment and receipt detail | important | M | No | Yes, tax and billing requirements |
| [MONEY-30](#money-30-player-payment-alerts-and-support) | Player payment alerts and support | important | M | No | Yes, refund policy and communications |
| [MONEY-31](#money-31-staff-payment-exception-queue) | Staff payment exception queue | important | M | No | Yes, role and cases |
| [MONEY-32](#money-32-filtered-player-money-history-and-export) | Filtered player money history and export | nice-to-have | M | No | No |
| [MONEY-33](#money-33-provider-and-game-activation-test-gaps) | Provider and Game activation test gaps | blocker-for-launch | L | Yes | Yes, release approval |
| [MONEY-34](#money-34-reversal-and-debt-history-labels) | Reversal and debt history labels | important | S | No | No |
| [MONEY-35](#money-35-store-restore-and-reversal-contract-drift) | Store restore and reversal contract drift | important | S | Yes, amend shared contract | No |
| [MONEY-36](#money-36-payment-readme-drift) | Payment README drift | important | S | No | No |
| [MONEY-37](#money-37-reversal-migrations-break-clean-install-and-upgrade) | Reversal migrations break clean install and upgrade | blocker-for-launch | S | No | No |
| [MONEY-38](#money-38-browser-transfer-recovery-guard) | Browser transfer recovery guard | blocker-for-launch | M | No | No |
| [MONEY-39](#money-39-browser-held-payment-recovery) | Browser held payment recovery | important | M | No | No |
| [MONEY-40](#money-40-premium-grant-product-validation) | Premium grant product validation | important | S | For catalogue qualification | No |
| [MONEY-41](#money-41-premium-renewal-and-provider-managed-subscriptions) | Premium renewal and provider-managed subscriptions | nice-to-have | L | No | Yes, subscription model |
| [MONEY-42](#money-42-store-maturity-rollback-classification-and-regression) | Store maturity rollback classification and regression | blocker-for-launch | M | No | No |

The audit covers Platform commit `c55771ec0968cb8965cdd9b7716745838993a65f`. Evidence paths and line numbers refer to that commit. Launch severity applies to the affected money feature. S is a localized change, M spans a flow, and L spans a ledger, provider or cross-repository boundary. Game dependencies come from Platform-side code, contracts and fixtures.

The base has working sandbox coin purchases, browser test-bank top-ups, signed sandbox reversals, Wallet lot and debt accounting, staff approval and refund retry, Premium Time grants and snapshots, and Store purchase and delivery receipt persistence. Default-off is expected for these paths. Proposed Prey and Premium Time pack exports are tracked in the relevant catalogue entries as future compatibility. The November 18 Premium Time decision permits operator revocation and excludes a v1 premium purchase refund.

### MONEY-01 Production payment provider

**Evidence.** `portal-rs/crates/payments/src/provider.rs:33` defines the abstraction and `:75` implements the only runtime provider, which generates a local reference. `portal-rs/bin/oteryn-portal/src/coin_purchases.rs:29` constructs it for native and account-browser checkout; `portal-rs/crates/payments/src/coin.rs:312` limits the service to testing/preprod; `portal-rs/crates/store/src/web_payments.rs:345` wires the separate testing-only bank. D3 calls Stripe an example and requires selection before the first deposit. The maturity amendment records the expectation of fast card and BLIK settlement. Stripe, card processing, BLIK and bank-transfer adapters are absent. No other PSP, PayPal or digital wallet is committed in these sources. [Plan D3](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L908) · [Maturity §4](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L57)

**Implementation.** Own the provider registry and approved PSP adapters in `portal-rs/crates/payments/src/provider*`, hosted session/redirect setup in `coin_http*`, and runtime selection in `portal-rs/bin/oteryn-portal/src/coin_purchases.rs` and `worker.rs`. Select card/3DS, BLIK and other methods against the merchant's markets and settlement needs. Keep test and live credentials, merchant accounts, event namespaces, callback environments and qualification flags isolated. Qualify browser return and the native handoff against the selected provider.

### MONEY-02 Authoritative capture and dispute evidence

**Evidence.** The accepted amendment requires provider capture time, distinct capture identity, method/market/authentication class and a dispute lifecycle. `portal-rs/crates/payments/src/coin.rs:257` carries event ID, reference, amount and state. `portal-rs/crates/payments/src/coin_store.rs:1431` reads a sandbox capture time and passes a synthetic method with `sandbox: true`. `portal-rs/crates/wallet/src/maturity.rs:74` implements age/MFA/history checks, but excludes disputes through terminal chargeback fields only. It cannot see a pending, withdrawn or won dispute. [Maturity §§1–2 and 5](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L11)

**Implementation.** Own normalized evidence, provider verification and additive storage in `portal-rs/crates/payments/src/{provider,coin_store}.rs` and new `portal-rs/migrations/` files. Join immutable merchant/capture and dispute revisions into `portal-rs/crates/wallet/src/maturity.rs`. Bind the method, eligible authentication policy and trust result to the quote, re-evaluate under payer locks at credit, retain historical disputes and hold unverifiable payments for review.

### MONEY-03 Durable provider intent recovery

**Evidence.** `portal-rs/crates/payments/src/storage.rs:76` creates a fresh key and calls the remote before the first local write. `:111` has a stable-key variant with a local lookup but still calls the provider before recording its reference. Native orders reserve the ID then discard the call error and retry on checkout open at `portal-rs/crates/payments/src/coin_store.rs:918` and `:1069`. Browser test-bank claims already retain the intended ID and fail closed on plausible legacy orphans at `portal-rs/crates/store/src/web_payments.rs:66`. There is no provider query/status method in `provider.rs:33` or autonomous recovery for a provider-side success lost before reference binding.

**Implementation.** Own a durable provider request/outbox at `portal-rs/crates/payments/src/{storage,provider}.rs`, new migrations and `portal-rs/bin/oteryn-portal/src/worker.rs`. Persist immutable order, environment, merchant, amount and stable request key before I/O. Recover the exact remote session by key or authenticated query, quarantine conflicting references, and keep early verified events pending until their binding is proved. Cover timeout before and after remote commit, restart and parallel replay.

### MONEY-04 Live webhook routing and event recovery

**Evidence.** `portal-rs/crates/payments/src/provider_webhook.rs:288` verifies the existing HMAC envelope with a timestamp. `:303` decodes only refund/chargeback effects and `:373` stores other events as ignored, which is the v1 behavior. `:406` resolves only a coin order under the sandbox signer's provider and `:428` re-signs the translated event. `:342` uses a global event ID, and `:411` finalizes unknown references as terminal. `:377` retains a digest and disposition. An ambiguous Bazaar reversal depends on exact redelivery, with no internal consumer to resume it if upstream stops retrying. `portal-rs/crates/payments/tests/provider_webhook.rs:1688` covers a committed wait in that existing route.

**Implementation.** Own merchant-scoped provider ingress, supported capture/dispute state transitions and a durable verified-event inbox in `portal-rs/crates/payments/src/provider_webhook.rs`, `coin_store.rs`, new migrations and `portal-rs/bin/oteryn-portal/src/worker.rs`. Preserve v1 sandbox semantics. Scope IDs and keys to provider, merchant and environment, bind the raw digest, schedule unresolved events against authoritative status and expose dead or ambiguous events for authorized reconciliation.

### MONEY-05 Cumulative partial reversals

**Evidence.** `portal-rs/crates/payments/src/coin_store.rs:1288` requires equality with the full order amount; `:1325` loads one order reversal. `portal-rs/crates/payments/src/bazaar_chargeback.rs:160` also requires the full amount, `:241` records one reversal, and `:490` computes liability for the full directly funded sale portion. Full payer clawback up to balance, debt, full seller liability and refund-to-chargeback advancement already exist. The gap is cumulative financial deltas and incremental seller liability required by the accepted amendment. [Maturity §5](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L74)

**Implementation.** Own incremental, capture-scoped refund/dispute entries in `portal-rs/crates/payments/src/{coin_store,bazaar_chargeback}.rs`, `portal-rs/crates/wallet/src/{debt,bazaar_funding}.rs` and additive migrations. Reconcile overlap of refund and dispute amounts before converting to cumulative rounded-down coins, apply the difference and take the exact remainder on a full reversal. Preserve seller/commission tranches and hold ambiguous handoffs pending proof. Exercise partial increments, stale and duplicate events, fees, open/closed disputes and full reversal after partial capture refunds.

### MONEY-06 Delivered top-up reversal and staff refund

**Evidence.** `portal-rs/crates/payments/src/storage.rs:265` deliberately refuses a generic browser reversal after the worker credit, and `portal-rs/crates/admin/src/commerce/effects.rs:428` refuses already-credited intents at staff review and dispatch, including native credited orders. The native signed event route can reverse its own credited order. The existing staff dispatcher sends one full test-provider refund and records dispatch, and the current dead-job revival preserves the key. The E2E refusal in `portal-rs/e2e/money/commerce.spec.mjs:262` confirms the browser gap is deliberate.

**Implementation.** Own browser delivered-credit reversal and staff orchestration in `portal-rs/crates/payments/src/{storage,coin_store}.rs`, `portal-rs/crates/admin/src/commerce/effects.rs` and `portal-rs/bin/oteryn-portal/src/wallet_topup.rs`. Reuse Wallet allocations and debt for already credited orders and preserve the pre-credit worker fence. Keep approval, submission and verified return of funds as distinct states. Cover approval versus credit races, already spent balance, provider refusal and receipt-bound replay.

### MONEY-07 Provider and payout reconciliation

**Evidence.** `portal-rs/crates/admin/src/commerce/effects.rs:477` records `reviewed_no_payment_state_change`. `portal-rs/crates/admin/src/commerce/reconcile.rs:45` only selects dead dispatch jobs without known completion. `portal-rs/crates/payments/src/coin_store.rs:835` retries a locally verified, restricted/ceiling-held credit. `portal-rs/crates/payments/src/provider.rs:33` has neither an authenticated status query nor settlement-report capability. The qualification runbook explicitly requires provider reports and payout reconciliation. [Provider qualification](../../crates/payments/PAYMENT_PROVIDER_QUALIFICATION.md#L19)

**Implementation.** Own authenticated provider import/polling and immutable matching in `portal-rs/crates/payments/src/`, staff reports in `portal-rs/crates/admin/src/commerce/` and schedules in `portal-rs/bin/oteryn-portal/src/worker.rs`. Match intent, capture, fee, refund, dispute, clearing currency and payout to wallet effects, preserving evidence digests and producing an exception for orphan or mismatched rows. Provide repeatable dry runs, metrics and reviewed resolutions. Prove timeout recovery and settlement total conservation with provider sandbox reports.

### MONEY-08 Native quote and checkout maturity

**Evidence.** `portal-rs/crates/payments/src/coin.rs:80` and `:99` expose v1 quote/balance shapes without method, confirmed/estimated maturity, pending or next deadline. `portal-rs/crates/payments/src/coin_store.rs:644` snapshots policy but returns only v1 package terms at `:687`. `:759` computes the revision from mutations, so maturity may change eligibility without a revision change. `portal-rs/crates/payments/templates/coin/browser.html:23` and `checkout.html:16` display price and coins without maturity. The Store test-bank checkout has its own immediate-transferability display and the Shop wallet already groups pending coins by date. [Maturity §§7–8](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L88)

**Implementation.** Own versioned native and account-web projections in `portal-rs/crates/payments/src/{coin,coin_store,coin_http}.rs` and `templates/coin/`. Derive the split from one Wallet snapshot, issue a replacement quote on method change, label timezone and refresh at the maturity deadline. At verified credit show the actual date and enqueue a notice if it moved later. Preserve v1 client bytes and coordinate version negotiation, actor-only dates and deadline refresh with Game.

### MONEY-09 Cancel or recover an unpaid order

**Owner decision (2026-11-29).** Automatically cancel unpaid coin orders at 24 hours. Payments implements a bounded, audited expiry sweep and Stripe Checkout expiry with session read-back after an ambiguous response. Player checkout and payment history label the resulting state as cancelled. The native v1 status keeps its terminal `failed` state with the distinct `COIN_ORDER_CANCELLED` support code. Periodic registration in the portal worker remains open.

**Evidence.** The plan calls for withdrawal of an unpaid transfer. `portal-rs/crates/payments/src/coin_http.rs:33` mounts create, status and credit reconcile, with hosted sandbox complete actions; `coin_store.rs:519` retires unused sandbox orders opportunistically after quote expiry. `portal-rs/crates/store/src/web_payments.rs:150` supports test-bank cancellation as a synthetic failed event. `portal-rs/crates/payments/src/account.rs:37` has read-only payment history/receipts. There is no native or account-history cancellation against authoritative unpaid provider state. [Plan §5.5](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L320)

**Implementation.** Own a cancel/resume order action, state and explanation in `portal-rs/crates/payments/src/{coin_http,coin_store,provider,account}.rs` and payment templates. Verify payer and unpaid status, bind cancellation to the original provider key, handle a racing settlement with a provider-confirmed outcome, and let an expired order be requoted with a new key. Support timeout, duplicate cancellation and foreign-order refusal.

### MONEY-10 Browser Store purchase composition

**Evidence.** `portal-rs/crates/store/src/web.rs:250` hardcodes `purchases: false`. The normal `web_backend.rs:355` target adapter always returns false, and the production domain omits its purchase service. `web_backend.rs:230` already supports an injected T29 purchase service, while `portal-rs/crates/store/src/web_README.md:101` documents the hard disable. Premium Time grant logic in `purchase_repository.rs:477` is implemented for the in-game wire and injected purchase path. T32 expects browser offers and purchases.

**Implementation.** Own configured purchase composition, account-scoped Premium Time and qualified character/world-bound offers in `portal-rs/crates/store/src/{web,web_backend,purchase_repository}.rs` and the binary's shop composition. Bind targeted requests to an authoritative ownership fence through the debit, reuse the existing premium ledger and request replay, and keep new issuance default-off. Exercise the configured browser success, denied owner, stale or malformed quote and post-commit replay over PostgreSQL.

### MONEY-11 Browser transfer production composition

**Evidence.** `portal-rs/crates/store/src/web.rs:256` requires `OTERYN_ENV=testing` and `OTERYN_SHOP_TEST_PAYMENTS_ENABLED` for transfers as well as the transfer flag. `web_backend.rs:180` already delegates the proof-bearing flow to Wallet. `portal-rs/crates/store/src/web_README.md:94` documents the testing restriction. T26/T32 call for a normal player transfer path.

**Implementation.** Own independent default-off transfer configuration in `portal-rs/crates/store/src/web.rs`, keep the existing Wallet maturity, account restrictions and step-up adapters, and qualify it independently of the test bank. Check success, new-recipient authorization, recipient refusal, invalid form, CSRF, frozen/debt state and replay in the configured runtime.

### MONEY-12 Store v2 and revision-bound funding

**Evidence.** `portal-rs/crates/store/src/purchase_http.rs:20` mounts v1; `purchase_repository.rs:359` folds funding refusals into v1 outcomes for Game and `:610` emits available/reserved only. `catalog.rs:77` correctly recognizes the exact own-use Premium Time tuple and fails closed for every other revision. There is no S-5 delivery policy for other bound grant versions, external Store capability/quote binding or v2 route. The proposed Prey and pack export formats are also outside the parsed runtime branches at `catalog_runtime.rs:91` and `:132`. [Maturity §8](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L99)

**Implementation.** Own S-5 versioned grant-policy import and a capability-qualified Store v2 purchase/balance router in `portal-rs/crates/store/src/{catalog,catalog_runtime,purchase,purchase_http,purchase_repository}.rs`, `portal-rs/bin/oteryn-portal/src/game_routes.rs` and `docs/contracts/fixtures/`. Use affirmative Game evidence for each grant revision and treat a mixed bundle as value-out if any component can leave. Keep original intent and receipt versions, test stale/malformed policies and both funding classes, and add proposed Prey or pack codecs only after their own acceptance.

### MONEY-13 Native step-up issuance

**Evidence.** `portal-rs/crates/wallet/src/ledger.rs:2715` accepts intent/session IDs for v2 transfer and offer, and `:2905` consumes a `wallet_coin_wire_intents` row after checking the exact request digest, peer and generation. Production issuance is absent. `rg -n 'wallet_coin_wire_intents' portal-rs` finds the schema, test seed at `ledger.rs:2174` and the consumer at `:2913`. Settlement also requires an intent row, even though `:2722` has no session fields for that route. Browser proofs in `op_auth.rs:11` cover a different set of effects and issue no v2 native rows. With op auth enabled, Game Store V1 value-out purchases require the browser-style store proof at `ledger.rs:357`, with no Game issuer.

**Implementation.** Own session- and security-generation-bound issuance and proof consumption in `portal-rs/crates/wallet/src/{op_auth,ledger}.rs`, `portal-rs/crates/internal-api/src/coins_v2.rs` and the native account and Store routers. Use verified current MFA or a one-use email proof when required. Derive market fills from the admitted original reserve and exact allowed settlement, including background fills within authorization. Qualify native capability, refusal, missing/stale/malformed proof, changed recipient/amount, and committed replay.

### MONEY-14 Legacy market recovery fence

**Evidence.** `portal-rs/crates/wallet/src/wire.rs:471` still calls the legacy settlement against a v1 reserve. `ledger.rs:1333` marks that settlement non-outbound for the fresh v1 fence and `:2876` returns success from the new recovery guard with no v2 wire context. The accepted amendment requires manual and background fresh fills against surviving SELL reserves to check the seller hold, while committed replay and safe release remain available. `wire.rs:455` retains a v2-shaped refusal arm inside v1. The configured maturity flag fences fresh v1 offers earlier at `ledger.rs:52` and `:2510`, so that arm supplies no compatible fresh-market transition. [Maturity §§6, 8](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L84) · [Coin wire v1](../../../docs/contracts/OTERYN_V2_COIN_TRANSFER_AND_MARKET_CONTRACT.md#L81)

**Implementation.** Own fresh-effect checks for the v1 settlement path and stable v1 refusal encoding in `portal-rs/crates/wallet/src/{ledger,wire}.rs`. Check recovery inside the seller/Wallet serialization after replay lookup and before consuming the reserve. Provide v2 deadline details only on the qualified wire. Prove fresh vs committed settlement, existing SELL vs manual BUY take, staff freeze and cancellation while held.

### MONEY-15 Recovery deadlines and reviewed event binding

**Evidence.** `portal-rs/crates/wallet/src/outgoing.rs:8` reads an environment override and calculates expiry from the latest credential change on every call. `portal-rs/migrations/20261129120000_integration_wallet_outgoing_guard.sql:31` is a source-event view with event keys and timestamps, no fixed deadline or generation per Wallet event. `outgoing.rs:118` inserts every visible key at approval time without accepting an event set bound to staff review. Split freeze/unfreeze/lift actions and durable lifted keys already exist. [Maturity §6](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L86)

**Implementation.** Own fixed deadlines and security generations in `portal-rs/crates/{wallet,identity}/src/` and an additive migration. Persist an event at credential commit, backfill historical evidence conservatively and bind selected event keys or an exact reviewed snapshot to the staff command and audit in `portal-rs/crates/admin/src/commerce/`. Exercise late-arriving events, changed configuration, restore, self-target/permission refusal and preservation of a separate active freeze.

### MONEY-16 Outbound money notices

**Evidence.** `portal-rs/migrations/20261130020000_integration_coin_op_auth.sql:52` implements the once-per-operation browser transfer notice. Its trigger only queues when it finds a browser proof at `:77`. The Game v2 receipt path at `portal-rs/crates/wallet/src/ledger.rs:2537` consumes the separate wire intent and persists the receipt, and `:1353` credits the market buyer without queuing a notice. The accepted amendment includes gifts and external settlements. [Maturity §6](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L85)

**Implementation.** Own a transactional outgoing notice hook in `portal-rs/crates/wallet/src/ledger.rs`, additive migrations and `portal-rs/crates/notify/`. Queue notices with operation, amount, occurrence time and permitted counterparty context for browser transfer, native gift and external settlements; deduplicate the existing browser notice and redact cross-account data. Test repeated delivery and independent mail retries in both languages.

### MONEY-17 Pending-funded Character Bazaar

**Evidence.** `portal-rs/crates/bazaar/src/game/runtime/mod.rs:317` denies a fresh coin Character Bazaar listing with maturity enabled because the runtime only supports legacy authority. `portal-rs/crates/wallet/src/bazaar_funding.rs:27` uses a mature-only allocation, and `:113` clears inherited provenance on the next sale while `:147` copies only matured direct lots. Existing funding deadlines, mature-only allocation tracking, seller liability and ambiguous handoff wait are not the missing part. The accepted amendment requires proof-bound pending funding and preservation of its maturity dates across the next sale. [Maturity §4](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L48)

**Implementation.** Own Platform capability/clearance verification and handoff binding in `portal-rs/crates/bazaar/src/game/` and `portal-rs/crates/internal-api/`. Extend `portal-rs/crates/wallet/src/{bazaar_funding,maturity}.rs` to keep funding provenance and onward maturity with first-sale-only liability, and connect it to `portal-rs/crates/payments/src/bazaar_chargeback.rs`. Require Game-bound asset clearance at issue and handoff, preserve custody on uncertainty and prove chain funding, maturity ties, partial/failed payments, refund and debt.

### MONEY-18 Cross-ledger market restore

**Evidence.** `portal-rs/crates/wallet/src/ledger.rs:1320` and `:2559` retain a Wallet settlement operation and receipt but lack the cross-ledger evidence linking exact Game gold effects, generation and a manual BUY parent/per-take reserve. `rg -n 'NO_SETTLEMENT|coin_market_inventory' portal-rs/{crates,bin,migrations}` finds no production terminal evidence protocol. Normal release and operation lookup are present. The accepted amendment requires durable inventory, positive evidence for both legs, and a serialized permanent tombstone including the manual BUY release path. [Maturity §8](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L111)

**Implementation.** Own the Platform inventory, fences, disposition and receipt codec in `portal-rs/crates/{wallet,internal-api}/src/`, `portal-rs/bin/oteryn-portal/src/game_routes.rs` and additive migrations. Bind both ledgers to the original fill ID, join Game hold/bank outcomes, and keep writes frozen until both effects are proved or safely reversed. Coordinate permanent tombstones and exact per-take reserve release with Game, including repeated restores and lost acknowledgements.

### MONEY-19 Platform point-in-time recovery

**Evidence.** `portal-rs/crates/store/src/purchase_repository.rs:215` deduplicates against the same restored database as the debit and delivery intent. `delivery.rs:245` fences Game generation in that database. `portal-rs/crates/wallet/src/ledger.rs:2559` and `portal-rs/crates/payments/src/provider_webhook.rs:377` likewise store their receipts/event bindings locally. `rg -n 'ReadPlatformRestoreFenceV1|PublishPlatformRestoreInventoryV1|platform_restore_epoch' portal-rs/{crates,bin,migrations}` found no money issuer integration. The accepted maturity contract requires an independent index or equivalent before activation. [Maturity §8](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L134) · [Platform PITR proposal](../../../docs/contracts/OTERYN_V2_PLATFORM_PITR_FENCE_PROPOSAL.md#L18)

**Implementation.** Own issuance and commit guards in `portal-rs/crates/{wallet,store,payments,internal-api}/src/` and binary ingress/worker composition. Bind a new database incarnation to independently durable request, outbox and receipt evidence, fence old writers and recover original effects, used proofs, guard deadlines and IDs before reopening. Reconcile provider truth and Game effects against complete inventory, and require matched checkpoints and restore drills with zero unresolved effects.

### MONEY-20 Store reversal intent issuance

**Evidence.** `portal-rs/crates/store/src/delivery_wire.rs:89` recognizes REVOKE_UNCLAIMED, RECLAIM and FLAG. The receipt service binds and validates RECLAIM at `delivery.rs:205`; it only issues a follow-up CLAIM at `:212`. `rg -n 'INSERT INTO store_operations|REVOKE_UNCLAIMED|RECLAIM' portal-rs/{crates,bin}` leads to the production DELIVER and CLAIM writers, receipt codecs and a test-inserted RECLAIM at `delivery_tests.rs:880`, with no reversal issuer. The payment recovery in `portal-rs/crates/payments/src/bazaar_chargeback.rs:524` stops at Wallet recovery. S-3/S-4 establish exact-item reclaim and shortfall handling. Whether to initiate downstream reversals for a Profile E top-up loss is a separate policy choice. [Store wire §6.3](../../../docs/contracts/OTERYN_V2_STORE_WIRE_CONTRACT.md#L458) · [Store semantics §8](../../../docs/contracts/OTERYN_V2_STORE_PURCHASE_DELIVERY_CONTRACT.md#L155)

**Implementation.** Own a transactional Store reversal service in `portal-rs/crates/store/src/{delivery,delivery_wire,purchase_repository}.rs` and an authorized initiation path through `portal-rs/crates/{payments,admin}/src/`. Issue immutable intents only from confirmed evidence, serialize an unclaimed revoke against claim, advance an already-claimed result to exact-unit reclaim, and issue FLAG plus an auditable support case on shortfall. Preserve paid pending work through uncertainty and prove first-effect, conflict, replay and restore with Game.

### MONEY-21 Paid delivery support resolution

**Owner decision (2026-11-29).** A voluntary refund can cover up to the unspent coins from the original purchase, including a partial quantity. Payments can check that quantity against the payer's original Wallet lot under lock. Staff and player dispatch still need to consume the same lot in the refund transaction. Paid delivery support resolution continues to require terminal Game evidence.

**Evidence.** `portal-rs/crates/store/src/delivery.rs:303` sets a rejected paid delivery to MANUAL_REVIEW and `delivery_tests.rs:363` verifies that state. `purchase_repository.rs:246` distinguishes a plain rejected delivery from a reversal shortfall. The staff Store operation status at `portal-rs/crates/admin/src/commerce/operation_status.rs:67` reads evidence. `portal-rs/crates/wallet/src/ledger.rs:396` supports an allocation-preserving refund, but `rg -n 'refund_in\(|refund_own_use_in\(' portal-rs/crates/store/src portal-rs/crates/admin/src/commerce` finds no Store compensation caller. S-6 calls for support review and optional refund for proven undeliverable paid work. [Store semantics S-6](../../../docs/contracts/OTERYN_V2_STORE_PURCHASE_DELIVERY_CONTRACT.md#L254) · [Maturity §1](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L16)

**Implementation.** Own the durable resolution state, support action and audit in `portal-rs/crates/store/src/delivery.rs` and `portal-rs/crates/admin/src/commerce/`, with Wallet refund bound to the original debit. Require terminal non-delivery proof before returning funds or another accepted resolution before reissuing a grant. Preserve dates and revoked-source suppression, reconcile contested receipts and keep a distinct case disposition. Follow the v1 Premium Time operator-revocation decision where applicable.

### MONEY-22 Cosmetic Profile-B authority

**Evidence.** `portal-rs/crates/store/src/purchase_repository.rs:443` writes generic fulfilment and DELIVER records for COSMETIC, but `:477` only writes a separate authority ledger for PREMIUM_TIME. `portal-rs/bin/oteryn-portal/src/game_routes.rs:453` composes `NoGenericLedger`, which returns unavailable for a configured product at `portal-rs/crates/store/src/premium_profile_b.rs:125`. Game registration receipts alone cannot authorize a cosmetic. The runtime catalogue projection also flags the Game ITEM versus Platform COSMETIC mismatch at `catalog_runtime.rs:132`. [Store wire §§6.1, 6.3](../../../docs/contracts/OTERYN_V2_STORE_WIRE_CONTRACT.md#L442)

**Implementation.** Own a product-specific cosmetic authority source in `portal-rs/crates/store/src/{premium_profile_b,purchase_repository,catalog_runtime}.rs` and its binary composition in `game_routes.rs`. Bind product and grant revisions at import, publish issuance/revocation and B2 hints transactionally, require an authorized Game consumer using the finite Profile-B lease, and preserve the dedicated Premium Time snapshot. Cover sale, revoked/expired lease, overlap refusal, duplicate receipt and restore.

### MONEY-23 Store delivery restore activation

**Evidence.** The accepted Store wire calls for delivery routes to be available for restore-only reconciliation and refuses notices if Store work cannot be served. `portal-rs/crates/store/src/delivery.rs:27` requires `delivery_enabled` via purchase settings. `portal-rs/bin/oteryn-portal/src/game_routes.rs:392` only supplies the Store restore adapter when those settings enable delivery, so the restore flag alone does not open the four routes. `delivery.rs:270` also atomically refuses a restore of more than 128 affected operations, despite the wire requiring every affected intent to reopen and allowing a much larger backlog. `purchase.rs:125` limits v1 to testing/preproduction, consistent with v1 and a real-sale activation dependency. [Store wire §§7, 11](../../../docs/contracts/OTERYN_V2_STORE_WIRE_CONTRACT.md#L472)

**Implementation.** Own restore-only transport composition and resumable full-generation reconciliation in `portal-rs/bin/oteryn-portal/src/game_routes.rs`, `portal-rs/crates/store/src/{delivery,delivery_http}.rs` and `portal-rs/crates/characters/src/restore/`. Maintain a single durable restore fence across batches, preserve all prior receipt bytes, and acknowledge only after all reopened receipts resolve. Coordinate the version that authorizes production cash-funded purchases and Game restore behavior. Test restore with purchases disabled and with more than 128 intents, receipt races and stale generations.

### MONEY-24 Store fulfilment drift monitoring

**Evidence.** `portal-rs/crates/store/src/delivery.rs:75` pages operation states by revision and `:170` logs an orphan receipt on ingress. `portal-rs/crates/admin/src/commerce/operation_status.rs:67` provides exact lookup. There is no periodic cross-ledger aged-intent/receipt comparison or bounded Store drift metric. `rg -n 'store_operations|store_receipts|store_reconcile' portal-rs/bin/oteryn-portal/src/worker* portal-rs/crates/web/src/observability.rs` supplies no such production job or metric. The contract distinguishes pending CLAIM awaiting the player from delivery lag. [Store semantics §9.3](../../../docs/contracts/OTERYN_V2_STORE_PURCHASE_DELIVERY_CONTRACT.md#L210)

**Implementation.** Own drift calculation in `portal-rs/crates/store/src/delivery.rs`, the scheduled worker in `portal-rs/bin/oteryn-portal/src/worker.rs`, and bounded metrics and a protected staff queue in `portal-rs/crates/{web,admin}/src/`. Compare order, entitlement, operation and acknowledged Game receipts at a stable cutoff. Exclude player-waiting CLAIM from delivery lag, alarm on orphan or inconsistent effects and use exact evidence for resolution.

### MONEY-25 Catalogue four-eyes and staff workflow

**Evidence.** The plan requires commerce price-list management and two-person activation. `portal-rs/README.md:69` documents CLI-only import and activate. `portal-rs/bin/oteryn-portal/src/catalog_cli.rs:95` calls the service and `portal-rs/crates/store/src/catalog.rs:337` authorizes a single actor then changes the revision pointer under lock at `:374`. Canonical import, history and audit already exist. `rg -n 'store.catalog.activate|CatalogStore' portal-rs/crates/admin/src portal-rs/bin/oteryn-portal/src/catalog_cli.rs` shows the permission and CLI seam but no staff catalogue approval workflow. [Plan §5.4](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L230)

**Implementation.** Own the staff import preview, revision comparison and activation request/approval in `portal-rs/crates/admin/src/commerce/`, with one shared MFA/RBAC and second-actor enforcement path for web and `portal-rs/bin/oteryn-portal/src/catalog_cli.rs`. Bind the proposed manifest and prior revision, recheck both on commit, and test valid activation, wrong or same approver, stale proposal and malformed catalogue.

### MONEY-26 Targeted codes delivery and history

**Evidence.** `portal-rs/crates/store/src/codes.rs:450` writes a pending character/amount command, with no product binding. `rg -n 'code_game_commands' portal-rs/{crates,bin,migrations}` shows its schema, the insert and tests, but no reader, delivery route or receipt settlement. The configured staff browser only parses coins and premium days at `portal-rs/bin/oteryn-portal/src/code_routes.rs:269`; the Store README confirms item refusal at `portal-rs/crates/store/src/web_README.md:141`. Coin and premium redemption are implemented. The plan also calls for codes in player history, while Store history primarily projects Wallet entries at `web_history.rs:41`. [Plan T55](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L815) · [Plan history](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L320)

**Implementation.** Own versioned, immutable code product and target bindings in `portal-rs/crates/store/src/{codes,delivery,web_history}.rs`, browser authorization in `portal-rs/bin/oteryn-portal/src/code_routes.rs`, and new migrations. Verify current target ownership, issue one delivery per redemption against accepted Game capabilities, and surface pending/delivered/rejected history without exposing code plaintext. Cover concurrent redemption, wrong target, invalid code and lost Game acknowledgement.

### MONEY-27 Item and cosmetic browser catalogue

**Evidence.** `portal-rs/crates/store/src/catalog.rs:103` only marks purchasable all-Premium-Time offers available for browser purchase. `portal-rs/crates/store/src/web_backend.rs:193` also uses that predicate when deciding whether an external purchase needs a browser grant proof. The v1 Game service supports flagged ITEM and COSMETIC rows at `purchase_repository.rs:287`. Imported unpriced runtime offers remain in the artifact digest but are omitted from projections at `catalog_runtime.rs:83`. With browser wiring fixed, the filter will still withhold all other offer kinds.

**Implementation.** Own active catalogue visibility and eligibility in `portal-rs/crates/store/src/{catalog,web,web_backend}.rs`. Show qualified priced offers with delivery, binding and funding restrictions; keep unusable/unpriced offers visibly unavailable where appropriate. Require per-kind enablement, current ownership and correct proof, and exercise Game catalogue round trips, stale/invalid quotes and an actual qualified receipt.

### MONEY-28 Character service compensation after capture

**Evidence.** `portal-rs/crates/characters/src/services/README.md:78` describes the Wallet helper for authorized compensation. `portal-rs/crates/wallet/src/own_use.rs:53` restores by original capture, but `rg -n 'refund_own_use_in' portal-rs/{crates,bin}` finds the helper, tests and documentation, no service support action. This is distinct from existing release of held, uncaptured fees on a rejected command. The maturity amendment describes original allocation restoration on an authorized refund. [Maturity §3](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L27)

**Implementation.** Own a separately authorized, reasoned compensation path in `portal-rs/crates/characters/src/services/` and `portal-rs/crates/admin/src/commerce/`, calling the Wallet helper after verifying the exact capture and relevant service receipt. Define eligible reasons, approval and state projection, then verify partial/full compensation, reversed-source lots and retry of the same operation.

### MONEY-29 Player payment and receipt detail

**Evidence.** Scoped printable HTML exists at `portal-rs/crates/payments/src/account.rs:398`; it retrieves ID, creation time, minor amount, currency and current intent state. The account template at `portal-rs/crates/payments/templates/account/page.html:8` renders those fields. It has no localized major-unit amount, package/quantity or funding-method detail on the financial receipt, billing/tax document or refund/credit note. Existing Premium Time purchase receipts separately show the coin debit and days. `portal-rs/crates/payments/README.md:46` describes today's minimal invoices.

**Implementation.** Own versioned immutable receipt facts, display and owner-scoped download in `portal-rs/crates/payments/src/{account,storage,coin_store}.rs`, `templates/account/` and new migrations. Use currency exponent and settlement time, provider-safe references and order line details. Define tax/invoicing jurisdiction and refund document requirements with the owner, minimize stored billing data, and keep the original receipt immutable through reversals.

### MONEY-30 Player payment alerts and support

**Evidence.** `portal-rs/crates/payments/src/coin_store.rs:1489` writes an invoice and updates the order, and `portal-rs/bin/oteryn-portal/src/wallet_topup.rs:224` writes the credit audit. The player can inspect order or receipt through the panel, but those commit paths have no payment-result notification. `rg -n 'notify|email_outbox|refund.request' portal-rs/crates/payments/src portal-rs/bin/oteryn-portal/src/wallet_topup.rs` yields no production checkout-result mail or order-scoped player refund request; the current account payment routes at `account.rs:37` are reads.

**Implementation.** Own idempotent paid, failed, held and refund status notices through `portal-rs/crates/{payments,notify}/src/`. Add an owner-scoped order support action in `portal-rs/crates/{payments,support}/src/` with packaging of safe receipt context, eligibility terms and a visible case status. Keep refund approval and provider truth in their existing ownership boundaries. Cover privacy, repeated events and disabled mail.

### MONEY-31 Staff payment exception queue

**Evidence.** The current Commerce UI provides exact UUID/event lookup. `portal-rs/crates/admin/src/commerce/qualification.rs:79` joins local order, receipt, wallet and job facts, and `:160` looks up a signed webhook event. `reconcile.rs:45` lists only dead dispatch jobs. There is no provider-independent queue for missing/ambiguous capture binding, payments held after receipt, outstanding liabilities or unmatched provider events. Existing staff approval and hold-release actions operate on identified records.

**Implementation.** Own a bounded, indexed staff queue under `portal-rs/crates/admin/src/commerce/`, backed by typed exception projections in `portal-rs/crates/payments/src/`. Give permitted staff date/state/provider filters, assignment, safe evidence, and immutable resolution history linked to the original payment and Wallet/effect operation. Require audited permissions for review and refund and verify visibility and changed/stale evidence refusals.

### MONEY-32 Filtered player money history and export

**Evidence.** `portal-rs/crates/payments/src/account.rs:348` returns an offset page filtered only by owner; `portal-rs/crates/store/src/web_history.rs:41` enriches wallet entries with fulfilment details. The pages have independent paging and lack date, kind or status filters, cross-links from a wallet credit to its payment, and a self-serve money statement download. `rg -n 'csv|export|statement' portal-rs/crates/{wallet,store,payments}/src` finds no commerce statement route.

**Implementation.** Own stable cursor/filter semantics and authorized CSV export in `portal-rs/crates/{wallet,store,payments}/src/`, with readable order/receipt joins in the account templates. Limit range and rows, preserve all ledger entries, safely encode export cells and ensure pagination, malformed filters and account privacy are tested.

### MONEY-33 Provider and Game activation test gaps

**Evidence.** Local sandbox E2E already proves browser checkout and signed reversal evidence at `portal-rs/e2e/specs/gap-41.spec.mjs:17`, and `portal-rs/e2e/money/store.spec.mjs:74` drives the authenticated Store route with a synthetic Game peer. Wallet and Store also have PG coverage for lot maturity, replay, malformed input and receipt generation, including `portal-rs/crates/wallet/tests/postgres/maturity.rs:368` and `portal-rs/crates/store/src/delivery_tests.rs:617`. The rollout checklist still requires mixed-version native intent/consumer success and refusal, pending-funded chain, provider disputes and cross-ledger/PITR drills. `rg -n 'NO_SETTLEMENT|PLATFORM-PITR|asset.clearance|BLIK' portal-rs/e2e portal-rs/crates/{wallet,store,payments}/tests` supplies no integrated evidence for those cases. The only fresh Character Bazaar maturity activation test checks refusal at `portal-rs/crates/bazaar/src/game/runtime/mod.rs:907`. [Rollout checklist](../ops/COIN_MATURITY_ROLLOUT.md#L234) · [Maturity §8](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L140)

**Implementation.** Own Platform assertions and fixtures in `portal-rs/e2e/money/`, `portal-rs/e2e/specs/gap-41.spec.mjs`, the three crates' suites and `docs/contracts/fixtures/`. Run with real PostgreSQL, confirmed browser and Game entry points, and the selected provider sandbox. Prove success, policy refusal and malformed input for new paths, then check conservation under concurrency, delayed/lost responses, stale capabilities or proofs, expiry, disputes, restore and generation changes at both ends.

### MONEY-34 Reversal and debt history labels

**Evidence.** `portal-rs/crates/store/src/purchase_repository.rs:563` identifies a provider clawback only when a reversal's outcome is `debited`. A payer debit with a shortfall is recorded as `held` by `portal-rs/crates/payments/src/coin_store.rs:1623`, so that debit can project as `OPERATOR_ADJUSTMENT`. `portal-rs/crates/store/src/web_history.rs:101` renders top-ups, debt settlement and several reversal types under the generic operation label. The Game history test at `purchase_tests.rs:2042` covers a fully debited package reversal; it does not cover the partial Wallet recovery with debt.

**Implementation.** Own history classification in `portal-rs/crates/store/src/{purchase_repository,web_history}.rs` using the exact immutable payment, reversal and debt bindings. Preserve legacy wire enums and expose richer labels and references on browser/v2 projections. Add PG cases for zero, partial and full recovery and seller liability, including ordinary staff adjustments and malformed lookup inputs as controls.

### MONEY-35 Store restore and reversal contract drift

**Evidence.** The Store wire requires a restore amendment before activation at `docs/contracts/OTERYN_V2_STORE_WIRE_CONTRACT.md:483`, and the restore contract at `docs/contracts/OTERYN_V2_GAME_RESTORE_RECONCILIATION_CONTRACT.md:183` still describes character commands only. Platform already composes a Store adapter in `portal-rs/bin/oteryn-portal/src/game_routes.rs:403` and counts outstanding Store receipts in `portal-rs/crates/characters/src/restore/storage.rs:174`. The Store semantic contract's qualifier near `docs/contracts/OTERYN_V2_STORE_PURCHASE_DELIVERY_CONTRACT.md:262` still says Proposed despite the updated preproduction acceptance header. Its shortfall language also needs a scope note identifying where the later maturity amendment authorizes Wallet debt while exact-item reclaim remains constrained by S-3/S-4.

**Implementation.** Own the shared Store, restore and maturity documents in `docs/contracts/` and align Platform configuration docs in `portal-rs/docs/`. Record the actual Store participation, recovery-only eligibility and receipt counts, current accepted environments, and the separate product shortfall and Wallet debt semantics. Preserve existing golden bytes while coordinating the additive production and restore revisions.

### MONEY-36 Payment README drift

**Evidence.** `portal-rs/crates/payments/README.md:3` describes an API with no HTTP, and `:124` says no provider-event HTTP route. `portal-rs/bin/oteryn-portal/src/coin_purchases.rs:49` mounts the qualified sandbox provider webhook, with current and previous signing secret support at `portal-rs/crates/payments/src/provider_webhook.rs:55`. The README still describes all-or-nothing native reversal at `:96`, while the code can recover part of the Wallet balance and record debt. Its generic refund language at `:42` should also reflect the pre-credit browser reversal described by the same README at `:133`. Legacy test-bank 400, bad-signature and malformed signed body assertions already exist at `portal-rs/crates/store/src/web_payments_tests.rs:418`. The Wallet README at `portal-rs/crates/wallet/README.md:91` also needs to describe the maturity-aware v1 refusal boundary and parallel v2 wire.

**Implementation.** Own `portal-rs/crates/payments/{README.md,PAYMENT_PROVIDER_QUALIFICATION.md}`, `portal-rs/crates/wallet/README.md` and `portal-rs/docs/FLAG_BOUNDARY.md`. Reconcile route names, flags, scope and credential rotation with runtime, document the reversal split and debt/hold effects, and keep staff approval, refund dispatch, webhook proof and payout reconciliation terminology distinct.

### MONEY-37 Reversal migrations break clean install and upgrade

**Evidence.** `portal-rs/migrations/20261130060000_wallet_reversal_recovery_constraint.sql:8` removes `coin_purchase_reversals_debit_outcome_check` and creates `coin_purchase_reversals_recovery_check` at `:10`. The next migration, `portal-rs/migrations/20261130070000_bazaar_reversal_routing.sql:25`, unconditionally drops the already-removed name. PostgreSQL 18.6 fails with SQLSTATE 42704 when the original SQLx migration chain reaches version 20261130070000. This blocks installation from an empty database and upgrades that apply both changes in sequence, preventing affected PG fixtures from reaching the business assertions.

**Implementation.** Own the compatibility migration sequence in `portal-rs/migrations/` and the validation fixtures for `portal-rs/crates/{db,payments}/`. Preserve merged migrations. Arrange an additive compatibility step before the failing migration in ordered installations and explicitly qualify the recovery procedure for any deployment already at the preceding version. Keep original reversal validation intact. Prove clean migration and upgrade from both sides of the constraint change on PG 18.6, including a seller-liability reversal with zero or partial payer debit.

### MONEY-38 Browser transfer recovery guard

**Evidence.** The normal browser adapter at `portal-rs/crates/store/src/web_backend.rs:159` and `:174` reaches the same browser transfer ledger. Its `TransferBlockCheck` at `:333` checks D14 email trade eligibility. `portal-rs/crates/wallet/src/ledger.rs:199` calls the extended recovery guard only through a v2 wire context, which the browser lacks, and `:2876` returns early. The browser proof trigger at `portal-rs/migrations/20261130020000_integration_coin_op_auth.sql:77` invokes the SQL proof consumer at `:26`, which checks the proof, session and generation but does not apply the Wallet recovery/staff freeze guard. `portal-rs/crates/wallet/src/op_auth.rs:270` has the Rust recovery check, but the browser transfer bypasses that helper. Thus a newly confirmed browser transfer can pass the guards after a password reset or during a staff freeze if the older account/D14 policy allows it. The browser and v2 also lack one common calculation of the latest applicable refusal deadline. [Maturity §§6–7](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L84)

**Implementation.** Own the browser sender guard within the transfer transaction in `portal-rs/crates/wallet/src/{ledger,op_auth,outgoing}.rs` and map the typed combined refusal in `portal-rs/crates/store/src/web.rs`. Check the hold and staff freeze before the first debit, re-evaluate the step-up rule under the same locks, and preserve the original receipt on an authorized replay. Add configured browser PG tests with a newly verified proof during recovery/freeze, expiry plus maturity, existing and new recipients, and wrong-owner or malformed proof.

### MONEY-39 Browser held payment recovery

**Evidence.** `portal-rs/crates/payments/src/coin_http.rs:212` exposes local held-credit reconciliation to the native bearer flow. `:307` only handles pay/fail in the hosted page. `portal-rs/crates/payments/templates/coin/checkout.html:20` shows a review message with no recovery action. `portal-rs/crates/payments/src/account.rs:354` projects the payment intent state, so a verified capture can show succeeded without showing the order's held credit state. A browser test-bank job can also end in the dead-letter path at `portal-rs/bin/oteryn-portal/src/wallet_topup.rs:37`; the refund reconciler at `portal-rs/crates/admin/src/commerce/reconcile.rs:45` targets refund jobs exclusively.

**Implementation.** Own payer-scoped payment-to-order/Wallet status joins and a browser session/CSRF retry in `portal-rs/crates/payments/src/{account,coin_http,coin_store}.rs` and the checkout template. Add a permitted staff recovery operation for dead credits that verifies the capture, entitlement to credit, capacity and the original operation key before replaying the same job. Exercise success after a hold clears, refusal for an outstanding dispute or wrong payer, and malformed requests.

### MONEY-40 Premium grant product validation

**Evidence.** The Premium Time product is `oteryn.premium_time` version 1. `portal-rs/crates/store/src/catalog.rs:157` validates generic product syntax and allows any valid product and grant tuple with unit kind PREMIUM_TIME. The exact tuple is used at `:81` only to classify pending-coin funding. `portal-rs/crates/store/src/purchase_repository.rs:477` grants real Premium Time for every PREMIUM_TIME unit even when the DELIVER intent at `:451` claims another product/version. The service can therefore accept an incoherent price-list row with mature funds. [Premium snapshot §1](../../../docs/contracts/OTERYN_V2_PREMIUM_TIME_SNAPSHOT_CONTRACT.md#L14) · [November 18 decision](../../../docs/contracts/OTERYN_V2_PREMIUM_TIME_STORE_PURCHASE_AMENDMENT_2026-11-18.md#L3)

**Implementation.** Own typed product and revision checks in `portal-rs/crates/store/src/{catalog,purchase_repository}.rs`. Reject incoherent Premium Time bindings at import and again before any debit against old imported rows. Use the same verified tuple for grant issuance and funding classification. Add positive canonical, refusal for unsupported revision and malformed product fixtures, with PG assertions showing no debit or grant on refusal.

### MONEY-41 Premium renewal and provider-managed subscriptions

**Evidence.** `portal-rs/crates/payments/src/account.rs:37` exposes the Premium status and receipt reads. `portal-rs/crates/store/src/purchase_repository.rs:477` implements one-off Wallet debit and Premium Time grant. `rg -n -i 'recurring|subscription|auto.renew' portal-rs/crates/{payments,store}/src portal-rs/crates/payments/templates` finds no Premium subscription or renewal management flow. The existing Premium expiry/reminder feature is separate.

**Implementation.** If selected by the owner, own recurring billing in `portal-rs/crates/payments/src/{provider,account}.rs` and the Premium lifecycle mapping in `portal-rs/crates/store/src/premium/`. Use explicit opt-in and provider-hosted payment-method custody, expose next charge and cancellation, and grant only for the verified unique paid cycle. Prove decline and expiry, cancellation before renewal, duplicate events and chargeback policy.

### MONEY-42 Store maturity rollback classification and regression

**Evidence.** `portal-rs/crates/wallet/src/maturity.rs:48` keeps existing lots in the allocation decision when issuance is off, as the rollout requires. `portal-rs/crates/store/src/purchase_repository.rs:76` drops the own-use adjustment when the same flag is off, so `:310` and `:337` send even the canonical account-bound Premium Time tuple through the eligible-only adjustment in `portal-rs/crates/wallet/src/ledger.rs:355`. Value-out Store preflight is also conditional on the dropped adapter. Separately, `portal-rs/crates/payments/src/coin_store.rs:774` reports the full available amount as transferable when the flag is off, despite retained pending lots. The PostgreSQL classification test at `portal-rs/crates/store/src/purchase_tests.rs:2442` expects an ITEM purchase to be accepted with only 750 pending coins and those coins to remain pending. The diagnostic run reached `:2451` and returned `INSUFFICIENT_BALANCE`, preserving the existing lots. [Rollout rollback rules](../ops/COIN_MATURITY_ROLLOUT.md#L308) · [Maturity sink rules](../../../docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md#L22)

**Implementation.** Own rollback-safe Store selection and preflight in `portal-rs/crates/store/src/purchase_repository.rs`, authoritative Wallet reads in `portal-rs/crates/{store,payments}/src/` and admission/quarantine in the existing flag composition. Keep revision-qualified own use separate from value-out while any retained lots can affect the decision, and use the same split for balance reporting. Update the regression to assert the contract's refusal, zero new debit and conserved pending lots, and add a distinct flag-off success for an account-bound Premium Time grant consuming those lots normally.
