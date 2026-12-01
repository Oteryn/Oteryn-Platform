# Bazaar gap audit

| ID | Gap | Severity | Effort | Needs | Evidence |
| --- | --- | --- | --- | --- | --- |
| [BAZAAR-01](#bazaar-01) | Production admission and peer qualification | blocker-for-launch | L | Game + owner | `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:1` |
| [BAZAAR-02](#bazaar-02) | Independent shutdown and drain controls | blocker-for-launch | L | Game + owner | `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:374` |
| [BAZAAR-03](#bazaar-03) | Maturity v2 character funding, asset clearance and onward ownership fence | blocker-for-launch | L | Game + owner | `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:48` |
| [BAZAAR-04](#bazaar-04) | Fresh funding on open legacy character auctions after maturity activation | blocker-for-launch | M | Game + owner | `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:54` |
| [BAZAAR-05](#bazaar-05) | Cumulative and partial provider reversals | blocker-for-launch | L | Owner (provider qualification) | `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:60` |
| [BAZAAR-06](#bazaar-06) | Fixed-price item sales and negotiated offers | blocker-for-launch | L | Game | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:354` |
| [BAZAAR-07](#bazaar-07) | Wanted listings and seller response deposits | blocker-for-launch | L | Game | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:356` |
| [BAZAAR-08](#bazaar-08) | Buy now before the first accepted bid | important | L | Game + owner (standalone character fixed price) | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:354` |
| [BAZAAR-09](#bazaar-09) | Ad renewal and retirement of dead item paths | important | M | Owner | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:355` |
| [BAZAAR-10](#bazaar-10) | Auction duration begins in draft and elapsed auctions can appear active | important | M | No | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:354` |
| [BAZAAR-11](#bazaar-11) | Gold bid feedback and destination | important | M | Game (reason mapping) | `portal-rs/crates/bazaar/src/game/runtime/mod.rs:487` |
| [BAZAAR-12](#bazaar-12) | Deposit quote and seller receipt | important | M | No | `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:50` |
| [BAZAAR-13](#bazaar-13) | Deposit treatment on never-published Game-refused drafts | important | M | Owner | `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:50` |
| [BAZAAR-14](#bazaar-14) | Payment and annulment self-service | important | M | No | `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:57` |
| [BAZAAR-15](#bazaar-15) | Seller proceeds and commission breakdown | important | M | No | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:379` |
| [BAZAAR-16](#bazaar-16) | Custody reconciliation work queue and escalation | blocker-for-launch | L | Game + owner | `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:351` |
| [BAZAAR-17](#bazaar-17) | Unused internal fallback and stale integration documentation | important | S | Owner (retirement) | `portal-rs/crates/internal-api/src/bazaar.rs:1` |
| [BAZAAR-18](#bazaar-18) | Receipt rate and ingress conformance | important | M | Game | `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:86` |
| [BAZAAR-19](#bazaar-19) | Snapshot retention and independent revocation lifecycle | blocker-for-launch | L | Game + owner | `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:364` |
| [BAZAAR-20](#bazaar-20) | Populated optional Character snapshot sections are unsupported | important | M | Game (populated signed fixtures) | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:406` |
| [BAZAAR-21](#bazaar-21) | Player-facing asset and destination selection | important | L | Game (item selection provenance) | `portal-rs/crates/bazaar/src/game/runtime/browser.rs:47` |
| [BAZAAR-22](#bazaar-22) | Character cards and item details lack useful presentation | important | M | Game (catalogue metadata) | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:403` |
| [BAZAAR-23](#bazaar-23) | Misleading controls and opaque refusal states | important | M | No | `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:362` |
| [BAZAAR-24](#bazaar-24) | My bids, private proxy position and receipts | important | M | No | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:400` |
| [BAZAAR-25](#bazaar-25) | Discovery facets, tabs and search capacity | important | L | Game (missing facets) + owner (rare-name policy) | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:388` |
| [BAZAAR-26](#bazaar-26) | Completed auctions and market statistics | important | L | Owner (public publication policy) | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:400` |
| [BAZAAR-27](#bazaar-27) | Unit price and market deviation warnings | important | M | No | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:360` |
| [BAZAAR-28](#bazaar-28) | Seller profiles and listing reports use unavailable adapters | important | M | Owner (public seller identity choice) | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:418` |
| [BAZAAR-29](#bazaar-29) | Paid promotion has no configured ledger or catalogue placement | nice-to-have | M | Owner | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:440` |
| [BAZAAR-30](#bazaar-30) | Staff catalogue and reversible item policy | important | M | No | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:242` |
| [BAZAAR-31](#bazaar-31) | Staff cannot lift a reversible hold or decline invalidation | important | M | Owner (permission policy) | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:242` |
| [BAZAAR-32](#bazaar-32) | Payment and annulment notice worker is unregistered | important | M | No | `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:57` |
| [BAZAAR-33](#bazaar-33) | Auction and offer notification delivery channels | important | L | Game (native client) + owner (preferences) | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:432` |
| [BAZAAR-34](#bazaar-34) | Bazaar sales never populate character statistics | important | M | No | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:456` |
| [BAZAAR-35](#bazaar-35) | Hireling loot and bound minigame reward tradeability coverage | important | M | Game | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:566` |
| [BAZAAR-36](#bazaar-36) | Historical · Reversal migrations cannot be applied together on clean PostgreSQL | blocker-for-launch | M | Owner (merged migration remediation) | [portal-rs/migrations/20261130060000_wallet_reversal_recovery_constraint.sql:3](https://github.com/Oteryn/Oteryn-Platform/blob/c55771ec0968cb8965cdd9b7716745838993a65f/portal-rs/migrations/20261130060000_wallet_reversal_recovery_constraint.sql#L3)  · [Current folded migration](../../migrations/20261129190000_integration_wallet_maturity_fixes.sql#L9) |
| [BAZAAR-37](#bazaar-37) | Browser create and owner resume qualification | important | M | No | `portal-rs/crates/bazaar/src/game/runtime/browser.rs:936` |
| [BAZAAR-38](#bazaar-38) | Mounted scoped bidding and winner payment qualification | important | M | No | `portal-rs/crates/bazaar/src/game/runtime/browser.rs:979` |
| [BAZAAR-39](#bazaar-39) | Qualified maturity and restore evidence | blocker-for-launch | L | Game + owner | `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:94` |
| [BAZAAR-40](#bazaar-40) | Bid timeline and actionable bid preview | nice-to-have | M | Owner (public history policy) | `portal-rs/crates/bazaar/src/game/runtime/browser.rs:47` |
| [BAZAAR-41](#bazaar-41) | Seller draft preview, edit, duplicate and relist | nice-to-have | M | Owner (edit policy) | `portal-rs/crates/bazaar/src/game/runtime/browser.rs:47` |
| [BAZAAR-42](#bazaar-42) | Focused alerts and watch controls from listing detail | nice-to-have | M | No | `portal-rs/crates/bazaar/src/game/runtime/browser.rs:47` |
| [BAZAAR-43](#bazaar-43) | Participant support, reconciliation receipts and export | nice-to-have | M | Owner (retention and export fields) | `portal-rs/crates/bazaar/src/history/mod.rs:24` |
| [BAZAAR-44](#bazaar-44) | Scoped bid proof does not check the submitting browser session | blocker-for-launch | M | No | DONE 8692e4a65123e0abc971649dbab8241d841beced · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:1196` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:442` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:527` · `portal-rs/crates/bazaar/src/game/coin_ports.rs:71` · `portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs:1533` · `portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs:1545` · `portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs:1565` · `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:84` |
| [BAZAAR-45](#bazaar-45) | Authoritative seller selection before fresh listing debit and issuance | important | M | Game (item preflight) | `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:353` |
| [BAZAAR-46](#bazaar-46) | Unsold expiry and cancellation share the terminal label | important | S | No | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:383` |
| [BAZAAR-47](#bazaar-47) | Global command capacity can impede independent progress | important | M | Owner (capacity policy) | `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:90` |
| [BAZAAR-48](#bazaar-48) | Stored scoped authorization can be bypassed by changing the rollout flag | important | M | No | `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:55` |
| [BAZAAR-49](#bazaar-49) | Buyer delivery destination cannot be corrected before item handoff | nice-to-have | M | Game + owner | `portal-rs/crates/bazaar/src/game/runtime/mod.rs:500` |
| [BAZAAR-50](#bazaar-50) | Four maturity funding tests fail before their assertions | important | M | No for focused coverage, Game for production v2 | `portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs:399` |

## Details

Audited Platform at `c55771ec0968cb8965cdd9b7716745838993a65f`. Severity assumes the Bazaar scope in plan §5.6 and decisions D13–D15, as amended by the accepted coin maturity rules. S is a localized change, M spans a flow or adapter, and L spans a state machine, compatibility boundary or multiple components. Game dependencies describe missing Platform-side integration or evidence required from Oteryn-Game. The Platform-owned contract, fixture and producer-simulator evidence defines the Game boundary for this audit.

The read-through started at the portal README and plan, then followed the binary's enabled and fallback routers, Wallet and Gold transaction paths, worker and ingress, SQL state transitions, staff and public projections, and test callers. The default-off deployment, Game escrow, signed basic snapshots, legacy character transfer, proxy bids, anti-sniping, both commissions, paid/waived deposits, automatic and manual pay windows, forfeit/refund, and four-eyes invalidation have actual implementations. The legacy MariaDB contract is historical (docs/contracts/CHARACTER_TRANSFER_CONTRACT.md:176). The current authority profile preserves Game transfer before coin capture (docs/contracts/OTERYN_V2_CHARACTER_AUTHORITY_COMMAND_CONTRACT.md:413–449).

### BAZAAR-01

**Production admission and peer qualification.** The accepted G-7 contract covers testing, preproduction and staging and requires separate production approval and compatible advertised Game capability. Serve and worker configure Bazaar with no environment or production qualification input. Local configuration sets acceptance claims to true. Peer identity and fresh evidence are real gates, but neither proves compatible producer revision or production authorization. Pinned fixtures and the simulator establish consumer behavior.

**Evidence** `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:1,69,376` · `portal-rs/crates/bazaar/src/game/runtime/config.rs:112–161,185–199` · `portal-rs/bin/oteryn-portal/src/main.rs:251–257` · `portal-rs/bin/oteryn-portal/src/worker.rs:590–596` · `portal-rs/crates/bazaar/src/game/PLAT3.md:3–9,76–89`

**Implementation** Keep production admission closed until the owner approves exact Platform and Game heads and scope. Gate fresh execution on Game-advertised capability scoped to authenticated peer, world and recovery generation. Qualify cross-repository commands, status, receipts and audited outcomes. Own portal-rs/crates/bazaar/src/game/runtime/config.rs, portal-rs/crates/bazaar/src/game/runtime/mod.rs, portal-rs/crates/bazaar/src/game/authority_http.rs, portal-rs/bin/oteryn-portal/src/game_ingress.rs, portal-rs/bin/oteryn-portal/src/worker.rs and Game compatibility fixtures.

### BAZAAR-02

**Independent shutdown and drain controls.** One runtime switch gates auction, item, Gold, public and recovery surfaces. Turning it off selects browser fallback, omits Bazaar ingress and skips the worker. The accepted contract requires separately controlled capabilities and an authorized way to stop new obligations while draining existing ones.

**Evidence** `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:374–378` · `portal-rs/crates/bazaar/src/game/runtime/config.rs:113–116` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:110–113,252–256` · `portal-rs/bin/oteryn-portal/src/main.rs:360–365` · `portal-rs/bin/oteryn-portal/src/worker.rs:590–596`

**Implementation** Gate new listing, bid, asset and payout admission independently of authenticated same-version receipt, reconcile and safe release/return for admitted work. Test drain and full shutdown through the binary and worker. Own portal-rs/crates/bazaar/src/game/runtime/config.rs, portal-rs/crates/bazaar/src/game/runtime/mod.rs, portal-rs/crates/bazaar/src/game/authority_http.rs, portal-rs/bin/oteryn-portal/src/main.rs, portal-rs/bin/oteryn-portal/src/worker.rs and portal-rs/docs/FLAG_BOUNDARY.md.

### BAZAAR-03

**Maturity v2 character funding, asset clearance and onward ownership fence.** Fresh coin character creation deliberately refuses under maturity before custody or debit. Fresh maturity transfer Bind also refuses. Mature-only allocation and payout provenance code exists, but several full-schema maturity tests fail during setup (BAZAAR-50). The legacy funding tuple has no signed asset coverage, maturity clearance or committed onward fence.

**Evidence** `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:48–69,101,105–107` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:313–321,392–400,907` · `portal-rs/crates/bazaar/src/game/runtime/worker.rs:733–749,1193–1199` · `portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs:973–1027`

**Implementation** Negotiate maturity v2 by peer/world. Verify signed complete asset coverage on listing and bind immutable funding sources and latest maturity to the exact sale, transfer intent and receipt. Allow pending funding only with positive clearance and enforce the disposition fence across ordinary transfer, reconnect, world relocation and restore. Preserve original legacy bytes. Own portal-rs/crates/bazaar/src/game/runtime/mod.rs, portal-rs/crates/bazaar/src/game/runtime/worker.rs, portal-rs/crates/bazaar/src/game/authority_wire.rs, portal-rs/crates/bazaar/src/game/game_snapshot.rs, portal-rs/crates/bazaar/src/game/coin_ports.rs, Wallet and Oteryn-Game.

### BAZAAR-04

**Fresh funding on open legacy character auctions after maturity activation.** A fresh bid on an already active unmarked coin character auction still reaches the legacy reserve path after global maturity turns on. Without prior lot tracking, lot_funding treats its character listing ID as legacy and a newly increased hold uses aggregate available balance. This occurs outside the exact replay branch.

**Evidence** `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:54–58,103–107` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:447–467,479–499,550–554` · `portal-rs/crates/bazaar/src/game/coin_ports.rs:226–259,289–334`

**Implementation** Define how existing auction terms drain across activation. Preserve secured amounts and exact replay, and fence new or increased reserves unless qualified. Test a pending-only fresh bidder, an existing bidder's increase and an unchanged original replay across the flag change. Own portal-rs/crates/bazaar/src/game/runtime/mod.rs, portal-rs/crates/bazaar/src/repository.rs, portal-rs/crates/bazaar/src/game/coin_ports.rs and portal-rs/docs/ops/COIN_MATURITY_ROLLOUT.md.

### BAZAAR-05

**Cumulative and partial provider reversals.** Seller liability, payer residual debit, commission recovery, debt and replay exist for verified full-order reversals. The configured checkout provider is sandbox and recovery expects an exact full-order event. This does not qualify cumulative partial refund and chargeback quantities under the accepted allocation and rounding rule.

**Evidence** `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:60,70–78,140–144` · `portal-rs/bin/oteryn-portal/src/coin_purchases.rs:29–55` · `portal-rs/crates/payments/src/bazaar_chargeback.rs:173–177,429–445,884–1105`

**Implementation** Implement verified live provider evidence and calculate only the newly reversed units under the existing routing locks. Allocate each gross slice deterministically and reverse its seller net and fee. Test refund then chargeback, partial/full overlap, unspent and spent proceeds, downstream exclusion and ambiguous handoff. Own portal-rs/bin/oteryn-portal/src/coin_purchases.rs, portal-rs/crates/payments/src/bazaar_chargeback.rs, portal-rs/crates/payments/src/coin_store.rs and portal-rs/crates/wallet/src/bazaar_funding.rs.

### BAZAAR-06

**Fixed-price item sales and negotiated offers.** The deployed composition creates auctions only. The generic item service has offers and accept/reject logic, but the binary chooses the unavailable item fallback or the Game auction router, so players cannot publish a fixed or negotiable ad, submit a funded offer with a message, or accept and settle it.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:354–364,379,820` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:355–363` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:225–237` · `portal-rs/crates/bazaar/src/items/service.rs:302–486` · `portal-rs/crates/bazaar/src/items/web.rs:69–111,210–252` · `portal-rs/bin/oteryn-portal/src/main.rs:414–417`

**Implementation** Wire fixed and negotiable ads through authoritative custody, quote and funds admission, seller decision, pending-offer limits and competing reserve release. Exercise expiry, return and matched delivery in both currencies with replay and invalid/refused inputs. Own portal-rs/crates/bazaar/src/game/runtime/mod.rs, portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/game/runtime/worker.rs, portal-rs/crates/bazaar/src/items/service.rs, portal-rs/templates/bazaar and portal-rs/e2e/bazaar/.

### BAZAAR-07

**Wanted listings and seller response deposits.** Generic acceptance reverses buyer/seller roles. The authoritative adapter refuses WantToBuy offer evidence and no live route issues an independent response deposit bound to the buyer's ad and exact offer.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:356–358,820` · `portal-rs/crates/bazaar/src/items/service.rs:302–336,379–443` · `portal-rs/crates/bazaar/src/game/authority_items.rs:108–120` · `portal-rs/crates/bazaar/src/game/PLAT3.md:91–93`

**Implementation** Build independently scoped response escrow, verify world, definition, quantity and seller on that offer, and secure buyer funds on acceptance. Return unselected deposits and reconcile the exact offer/asset pair through deliver or return. Own portal-rs/crates/bazaar/src/items/service.rs, portal-rs/crates/bazaar/src/game/authority_items.rs, portal-rs/crates/bazaar/src/game/runtime/worker.rs, portal-rs/crates/bazaar/src/game/runtime/browser.rs and Game custody fixtures.

### BAZAAR-08

**Buy now before the first accepted bid.** The dormant item implementation has buy-now logic. Live auction create accepts neither a buy-now price nor a direct purchase for either asset kind. The maturity amendment also references full funding for fixed-price character buys, while the plan specifies optional buy now on character auctions.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:354–357,920` · `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:54–56` · `portal-rs/crates/bazaar/src/items/service.rs:489–549` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:355–363,578–596` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:225–237`

**Implementation** Resolve standalone fixed-price character scope. Lock purchase against the first accepted bid and competing purchases. Require fully eligible funds and bind destination, receipt and outgoing authorization to the exact quote. Own portal-rs/crates/bazaar/src/game/runtime/mod.rs, portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/repository.rs, portal-rs/crates/bazaar/src/game/runtime/worker.rs and portal-rs/templates/bazaar.

### BAZAAR-09

**Ad renewal and retirement of dead item paths.** Renewal has a generic service and form but no live route. Ten legacy item POST paths are fallback refusals or unavailable in Game composition. Existing E2E explicitly verifies this fallback and replacement behavior.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:355,920` · `portal-rs/bin/oteryn-portal/src/main.rs:360–365,414–417` · `portal-rs/crates/bazaar/src/items/web.rs:69–111,248–252` · `portal-rs/crates/bazaar/src/items/service.rs:631–669` · `portal-rs/e2e/bazaar/README.md:5–41`

**Implementation** Implement idempotent renewal against policy, consent and custody, with a separate relist flow after verified return. Decide retirement or compatibility for each old URL before updating browser route inventory and tests. Own portal-rs/crates/bazaar/src/items/web.rs, portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/game/runtime/worker.rs, portal-rs/templates/bazaar and portal-rs/e2e/bazaar/.

### BAZAAR-10

**Auction duration begins in draft and elapsed auctions can appear active.** The chosen duration starts before Game custody is ready. The worker can activate after the deadline or publish a shorter auction than selected. The main catalogue/detail path checks state and custody without checking elapsed time. Discovery independently excludes elapsed rows.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:354,371,920` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:348–363` · `portal-rs/crates/bazaar/src/game/runtime/worker.rs:403–463` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:311–319,617–621,1135–1153`

**Implementation** Set initial close from verified activation, or explicitly expire delayed drafts under the accepted time rule. Unify public active/closed eligibility and preserve deadlines and anti-sniping extensions on already published auctions. Own portal-rs/crates/bazaar/src/game/runtime/mod.rs, portal-rs/crates/bazaar/src/game/runtime/worker.rs, portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/lifecycle.rs and additive schema.

### BAZAAR-11

**Gold bid feedback and destination.** Gold submission commits a Hold intent and redirects like a synchronous coin bid. The worker later marks pending, releasing, accepted or refused. The buyer sees no per-request result or Game refusal reason after redirect, including on a hold arriving too late to win.

**Evidence** `portal-rs/crates/bazaar/src/game/runtime/mod.rs:487–494` · `portal-rs/crates/bazaar/src/game/runtime/gold_worker.rs:45–87,128–172,237–279` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:979–1003,1135–1153`

**Implementation** Expose latest own Gold attempt, accepted maximum, pending release and mapped refusal reason. Show an eligible same-world funding character selector without replacing Game receipt checks. Test pending, accepted, refused, bad input and receipt racing close. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/game/runtime/gold_worker.rs, portal-rs/crates/bazaar/src/game/authority_wire.rs and portal-rs/e2e/specs/bazaar.spec.mjs.

### BAZAAR-12

**Deposit quote and seller receipt.** The configurable deposit, first listing waiver and lot-restoring refund exist. The seller sees neither the applicable charge before submission nor the charged, waived, retained or refunded amount afterwards. A concurrent first listing can change which submission incurs the fee.

**Evidence** `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:50–52,58,91` · `portal-rs/crates/bazaar/src/game/runtime/config.rs:224–236` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:366–386` · `portal-rs/crates/bazaar/src/game/listing_deposit.rs:15–42,45–119` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:47,936–946,1128–1153`

**Implementation** Quote the exact deposit and cancellation terms and bind seller confirmation to the quote or return a requote before debiting. Show the recorded disposition in the seller view. Test concurrent first listings, changed quotes and insufficient funds through mounted forms. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/game/runtime/mod.rs, portal-rs/crates/bazaar/src/game/listing_deposit.rs and portal-rs/templates/bazaar.

### BAZAAR-13

**Deposit treatment on never-published Game-refused drafts.** A paid draft can fail Game eligibility before ever being public. Recovery closes a definitively rejected or safely unlocked draft as cancelled and the unsold terminal path consumes refund capacity. The first-free check counts any recorded character draft. The amendment specifies sold and unpaid-annulment refunds but leaves this case undeclared.

**Evidence** `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:50–52` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:366–407` · `portal-rs/crates/bazaar/src/game/runtime/worker.rs:309–324,1037–1064,1176–1183` · `portal-rs/crates/bazaar/src/game/listing_deposit.rs:15–24,45–83`

**Implementation** Decide whether a definitively refused never-published draft loses a deposit or first-free entitlement. If refundable, distinguish it from voluntary cancellation and run the existing lot refund after the no-effect/return proof. Test paid and waived drafts in both currencies. Own portal-rs/crates/bazaar/src/game/runtime/worker.rs, portal-rs/crates/bazaar/src/lifecycle.rs, portal-rs/crates/bazaar/src/game/listing_deposit.rs and portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs.

### BAZAAR-14

**Payment and annulment self-service.** The winner sees applied reserve, excess release, deadline, amount due and Wallet payment. The page has no top-up return path, private forfeiture/refund receipt, failure reason or annulment return/unlock progress. The read model reduces funding failure and reversal to a boolean. A failed window can hide the buyer's details, and a failed close before window creation has no buyer in the account page query.

**Evidence** `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:57–60,91,101` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:289–302,320–327,383–400,1135–1151` · `portal-rs/crates/bazaar/src/game/runtime/funding.rs:423–449,488–505` · `portal-rs/templates/bazaar/auction_payment.html:1–22`

**Implementation** Provide a Wallet/top-up return path with explicit pay confirmation. Read the durable failure/annulment reason and project party-specific dates, forfeit, release, refund and return/unlock progress. Distinguish a failed sale from buyer nonpayment. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/game/runtime/funding.rs, portal-rs/templates/bazaar/auction_payment.html and portal-rs/e2e/bazaar/funding.spec.mjs.

### BAZAAR-15

**Seller proceeds and commission breakdown.** Coin rounding and Gold round-up payout are already implemented. Seller auction/history shows gross and broad state without a receipt for commission, net, pending custody, transferable proceeds or inherited maturity dates. The staff fee form suggests editing rates which the service fixes to accepted values and does not display the configured deposit.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:379–384` · `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:91,101` · `portal-rs/crates/bazaar/src/repository.rs:672–693` · `portal-rs/crates/bazaar/src/game/runtime/gold_worker.rs:354–366,445–455` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:283–302,371–400,1135–1151` · `portal-rs/crates/admin/src/bazaar.rs:287,486–494`

**Implementation** Project exact settlement and seller lot state onto a private receipt and show the matching prelisting estimate. Label approved fixed rates and effective deposit terms accurately. Preserve historical booked fee and liability under current rounding. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/history/, portal-rs/crates/wallet/src/bazaar_funding.rs, portal-rs/crates/admin/src/bazaar.rs and portal-rs/templates/bazaar.

### BAZAAR-16

**Custody reconciliation work queue and escalation.** Recovery batches and compensation already preserve exact evidence. The worker suppresses individual non-database failures and the staff page lists moderation records without operation reasons or ages. No per-case 300 s alarm/900 s escalation or audited operational workflow covers unresolved transfer, staged binding, contradictory evidence and payout.

**Evidence** `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:351–362` · `portal-rs/crates/bazaar/src/game/runtime/worker.rs:16–24,56–79,1037–1064,1309–1339` · `portal-rs/crates/bazaar/src/game/runtime/characters.rs:680–746` · `portal-rs/crates/admin/src/bazaar.rs:459–472`

**Implementation** Show bounded age/status telemetry and an audited RBAC work queue with last proven state and safe same-operation reconcile actions. Retire or supersede only with authoritative no-effect evidence. Qualify lost response, expired stage, sequence interleaving, recovery drift and payout ambiguity across both sides. Own portal-rs/crates/bazaar/src/game/runtime/worker.rs, portal-rs/crates/bazaar/src/game/runtime/characters.rs, portal-rs/crates/bazaar/src/game/authority_exchange.rs, portal-rs/crates/admin/src/bazaar.rs and portal-rs/docs/ops/.

### BAZAAR-17

**Unused internal fallback and stale integration documentation.** The internal-api Bazaar router always gives 503 and only has a refusal test. The binary instead mounts the PLAT3 routes. The PLAT3 note also claims an intervening source revision prevents old transfer publication, whereas the worker now retains the original bytes for pending-list resync subject to its barrier. The T57/T59/T60 lower-level docs describe another composition.

**Evidence** `portal-rs/crates/internal-api/src/bazaar.rs:1–31,38–59` · `portal-rs/crates/bazaar/src/game/authority_http.rs:30–63` · `portal-rs/bin/oteryn-portal/src/game_ingress.rs:71–81,190–199` · `portal-rs/crates/bazaar/src/game/PLAT3.md:91–98` · `portal-rs/crates/bazaar/src/game/runtime/worker.rs:1323–1362`

**Implementation** Consolidate current enabled and fallback routes, worker, flags and recovery behavior in one maintained map, retire or label the unused 503-only surface, and update ledger references to the actual binary. Own portal-rs/crates/internal-api/src/bazaar.rs, portal-rs/crates/bazaar/README.md, portal-rs/crates/bazaar/src/characters/README.md, portal-rs/crates/bazaar/src/items/README.md, portal-rs/crates/bazaar/src/game/PLAT3.md and portal-rs/e2e/bazaar/README.md.

### BAZAAR-18

**Receipt rate and ingress conformance.** The Bazaar router and receipt selector already limit authenticated traffic before decoding. The outer shared ingress with a peer admitted for both closure and Bazaar reads and examines the bounded receipt body before either handler's limiter runs. The composed dual-purpose path needs qualification against the accepted status ordering.

**Evidence** `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:86–90,119–146,478–503` · `portal-rs/crates/bazaar/src/game/authority_http.rs:30–103,237–291` · `portal-rs/bin/oteryn-portal/src/game_ingress.rs:153–175` · `portal-rs/crates/bazaar/src/game/runtime/transport.rs:25–69`

**Implementation** Apply a shared admission budget before the dual-purpose body selection or dispatch from separately authenticated purposes. Preserve supported v1 receipt behavior. Test success, wrong peer, malformed body, throttling and oversized receipt precedence through the composed ingress. Own portal-rs/bin/oteryn-portal/src/game_ingress.rs, portal-rs/crates/bazaar/src/game/authority_http.rs, portal-rs/crates/bazaar/src/game/runtime/transport.rs and exact Game exchange fixtures.

### BAZAAR-19

**Snapshot retention and independent revocation lifecycle.** Financial retention days are parsed as an operational minimum. There is no Bazaar evidence deletion lifecycle or independent owner publication revocation. Current custody checks already suppress stale and terminal public detail. The accepted contract conditions production on separating immutable replay evidence from serving copies that can be expired or erased.

**Evidence** `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:364–378,511` · `portal-rs/crates/bazaar/src/game/runtime/config.rs:43,238–239` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:390–391` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:277–319` · `portal-rs/crates/bazaar/src/game/PLAT3.md:67–72`

**Implementation** Approve deletion, legal holds and backup policy on both sides. Separate serving projections from immutable financial evidence, enforce revocation/expiry in reads, search and notices, and preserve minimal tombstones that prevent duplicate execution. Own portal-rs/crates/bazaar/src/game/authority_evidence.rs, portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/notify.rs, portal-rs/crates/bazaar/src/history/, worker registration and additive schema.

### BAZAAR-20

**Populated optional Character snapshot sections are unsupported.** The snapshot verifier refuses non-null appearance, items, store grants, outfits, mounts, achievements and quests. The live DTO also initializes these supported sections to None. The live HTML conditional sections cannot appear through this producer path. The simulator signs null items and the old item-search form is in a different router.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:406–415` · `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:268–313` · `portal-rs/crates/bazaar/src/game/game_snapshot.rs:160–172` · `portal-rs/crates/bazaar/src/game/runtime/characters.rs:420–500` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:47` · `portal-rs/e2e/bazaar/README.md:43–52`

**Implementation** Qualify a compatible populated snapshot codec, validate signed optional values and transform them into bounded approved projections preserving unsupported versus empty. Add keyboard-friendly section navigation and item search/category. Verify populated and empty signed fixtures, tamper refusal and malformed values. Own portal-rs/crates/bazaar/src/game/runtime/characters.rs, portal-rs/crates/bazaar/src/characters/model.rs, portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/templates/bazaar/characters.html and portal-rs/e2e/support/bazaar-game.mjs.

### BAZAAR-21

**Player-facing asset and destination selection.** The live form asks players to type UUIDs and asset revision/definition keys. The bid form also asks for a character UUID even for a coin character sale delivered to the buyer account. An advisory owned-character selector exists, but the live handler never calls it. The journal link goes only to catalogue.

**Evidence** `portal-rs/crates/bazaar/src/game/runtime/browser.rs:47,936–998` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:500–524,578–628` · `portal-rs/crates/bazaar/src/game/runtime/characters.rs:408–418` · `portal-rs/crates/playerdata/src/items/store.rs:487` · `portal-rs/templates/playerdata/items.html:55`

**Implementation** Use an owned-character selector, eligible item/stack picker with current authoritative facts, and same-world destination selection only where required. Carry scoped selection from the item journal without accepting its potentially stale read as custody. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/game/runtime/mod.rs, portal-rs/crates/bazaar/src/game/runtime/characters.rs, portal-rs/crates/playerdata/src/items/web.rs and portal-rs/templates/bazaar.

### BAZAAR-22

**Character cards and item details lack useful presentation.** Cards display name, broad kind, price and deadline. Character detail prints world UUID and vocation code, and cards omit outfit art, featured items, skills bars, progress and automatic tags. Item detail has approved attributes and quantity but uses the production key as name and omits description, Wiki, seller, item price history and a safe share preview.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:403–426` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:47,329–398` · `portal-rs/crates/bazaar/src/game/runtime/characters.rs:465–499` · `portal-rs/crates/bazaar/src/game/authority_items.rs:60–86`

**Implementation** Resolve approved identifiers through pinned localized metadata, add informative card and detail layouts, and generate Open Graph with permitted public facts. Keep unknown metadata explicit and use shared portal components. Verify mobile width, keyboard use and labels. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/game/runtime/characters.rs, portal-rs/crates/bazaar/src/game/authority_items.rs, portal-rs/templates/bazaar and wiki/catalogue adapters.

### BAZAAR-23

**Misleading controls and opaque refusal states.** Detail displays Resume and Cancel on most noncompleted seller states including bid auctions where cancellation is refused. Resume only replaces a session hash. Anonymous visitors get a bid form on active detail. Many inputs, policy refusals and Game blockers map to the same generic label, with draft, compensation and stale evidence often presented alike.

**Evidence** `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:362,366` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:47,176–210,277–282,383–398,913–934` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:670–745` · `portal-rs/crates/bazaar/src/game/runtime/worker.rs:281–335`

**Implementation** Project action eligibility from the same rules as mutations, offer sign-in or step-up guidance and render localized, safe refusal codes and next actions. Distinguish market state from custody and use neutral private/public copy as applicable. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/game/runtime/mod.rs, portal-rs/crates/bazaar/src/game/runtime/worker.rs and runtime Fluent catalogs.

### BAZAAR-24

**My bids, private proxy position and receipts.** The runtime stores accepted bids and destinations, but My Bazaar selects seller/payment-window parties and private history reads completed sales. Losing bids, bidder's own maximum and current reserve, and Gold or full-maximum wins in progress have no dedicated account view.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:400–401` · `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:366` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:887–912,1135–1153` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:550–575` · `portal-rs/crates/bazaar/src/repository.rs:238–249,303–316` · `portal-rs/crates/bazaar/src/history/sales.sql:6–14`

**Implementation** Build paged private My Bids with current, winning, outbid, pending Gold, payment and terminal states. Derive each amount from the viewer's own bid/hold and show a private receipt reference with no other bidder maximum. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/repository.rs, portal-rs/crates/bazaar/src/game/runtime/gold_worker.rs, portal-rs/crates/bazaar/src/history/ and portal-rs/templates/bazaar.

### BAZAAR-25

**Discovery facets, tabs and search capacity.** Mounted discovery supports current/watched, saved searches and basic filters. It rejects skill sort, hardcodes auction, sets only character world and leaves skills, achievements, rare names and actor/ended fields unpopulated. It refuses the whole result above its unfiltered candidate limit. The item alias uses the unfiltered catalogue handler.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:388–401,821` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:459–515,616–628,633–689` · `portal-rs/crates/bazaar/src/search.rs:332–401` · `portal-rs/templates/bazaar/discovery.html:1`

**Implementation** Build a bounded indexed eligible read model for character world/PvP/region/vocation/skills/equipment/store/progress and item type/category/attributes/world/direction. Connect planned sorts and tabs, map saved filters and consistently apply privacy/current custody. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/search.rs, portal-rs/templates/bazaar/discovery.html and additive read-model SQL.

### BAZAAR-26

**Completed auctions and market statistics.** History already provides private settled sales, opt-in public item rows, comparisons of sale rows and form/currency medians. These medians pool definitions and quantities. Generic BazaarStats has no applied production source for turnover, success rate, vocation split, records, similar-character valuation or current character comparison. Playerdata's narrow Gold per-item valuation already works.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:400–401,435–439,823` · `portal-rs/crates/bazaar/src/history/prices.sql:1–9` · `portal-rs/crates/bazaar/src/history/sales.sql:1–14` · `portal-rs/crates/bazaar/src/stats.rs:169–181,301–419` · `portal-rs/migrations/20261124130004_gap44_bazaar_history.sql:34–65` · `portal-rs/crates/playerdata/src/hunt_prices.rs:181–205`

**Implementation** Build privacy-qualified unit-price series by definition, world and currency and publish bounded completed-auction and character statistics. Reuse the stats engine for estimates and eligible current comparisons under matching windows and sample thresholds. Own portal-rs/crates/bazaar/src/stats.rs, portal-rs/crates/bazaar/src/history/, portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/templates/bazaar/history.html and additive projections.

### BAZAAR-27

**Unit price and market deviation warnings.** Live auction data stores total clearing price and quantity. The UI displays the two separately and does not show the unit rate or apply the existing generic ±25% warning against a matching per-definition market price.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:360–364,445,920` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:355–362,403–404` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:47,351–356,392–398` · `portal-rs/crates/bazaar/src/stats.rs:184–201` · `portal-rs/crates/bazaar/src/history/prices.sql:1–9`

**Implementation** Define total-to-unit normalization and rounding, show total and unit at quote, bid and detail, and share sufficiently sampled medians without substituting unrelated price buckets. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/stats.rs, portal-rs/crates/bazaar/src/history/ and portal-rs/templates/bazaar.

### BAZAAR-28

**Seller profiles and listing reports use unavailable adapters.** The configured player router uses PendingIntegration as all three adapters even with flags on. Report GET renders a form but submission lacks account/visibility authority, which E2E currently asserts. Seller profiles lack a selected public character provider and their lower-level completion count reads coin sales only. Staff review of stored reports works.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:418–428,824` · `portal-rs/bin/oteryn-portal/src/main.rs:500–503` · `portal-rs/crates/bazaar/src/moderation_web.rs:61–94,179–190,212–232` · `portal-rs/crates/bazaar/src/moderation.rs:64–86,131–198` · `portal-rs/e2e/specs/game-sim-bazaar.spec.mjs:85–98`

**Implementation** Compose session/account and current publication adapters, require chosen public character identity, count eligible Coin and Gold transactions and link profile/report from detail. Test real reporter-to-staff review, ownership/visibility refusal and malformed category/text. Own portal-rs/crates/bazaar/src/moderation.rs, portal-rs/crates/bazaar/src/moderation_web.rs, portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/bin/oteryn-portal/src/main.rs and portal-rs/e2e/specs/gm-bazaar.spec.mjs.

### BAZAAR-29

**Paid promotion has no configured ledger or catalogue placement.** Promotion is an explicit later feature. With the flags enabled the configured adapter still denies. Staff can store the quote revision, but players cannot buy a featured placement and discovery has no placement query.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:440,824` · `portal-rs/crates/bazaar/src/moderation_web.rs:61–94,185–209,233–257` · `portal-rs/crates/bazaar/src/moderation.rs:82–86,225–291` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:616–622,1135–1153`

**Implementation** Approve price/funding/placement/duration. Compose the existing quote with an authorized scoped Wallet debit and stable listing binding under lock, and render clearly labeled placement subject to current consent and custody. Own portal-rs/crates/bazaar/src/moderation.rs, portal-rs/crates/bazaar/src/moderation_web.rs, portal-rs/crates/bazaar/src/game/runtime/browser.rs and portal-rs/templates/bazaar.

### BAZAAR-30

**Staff catalogue and reversible item policy.** Staff can append restrictions and active trading checks enforce them. The browser always marks a new restriction denied, with no minimum-only or restore choice, free-text keys and a permanent catalogue-unavailable label. A fresh draft can reach Game escrow before the Platform restriction first blocks activation.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:242,360–364,824` · `portal-rs/crates/admin/src/bazaar.rs:265–273,287–289,471–504` · `portal-rs/crates/bazaar/src/moderation.rs:620–645` · `portal-rs/migrations/20261115214000_fix_a3-04-bazaar_reconciliation.sql:24–29,37–49` · `portal-rs/crates/bazaar/src/game/runtime/worker.rs:131–173`

**Implementation** Show authenticated per-world transferability revisions and effective restrictive policy. Provide audited deny/minimum/restore and recheck before fresh escrow and publication. Preserve safe returns under a mid-flight policy change. Own portal-rs/crates/admin/src/bazaar.rs, portal-rs/crates/bazaar/src/moderation.rs, portal-rs/crates/bazaar/src/game/runtime/worker.rs and additive policy tests/SQL.

### BAZAAR-31

**Staff cannot lift a reversible hold or decline invalidation.** Staff can suspend and separately request/approve four-eyes invalidation. The control surface has no resume, invalidation decline/withdraw or reason/age in the hold list. Current removal is part of other worker/invalidation transitions.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:242,246,442` · `portal-rs/crates/admin/src/bazaar.rs:227–275,459–506` · `portal-rs/crates/bazaar/src/moderation.rs:488–580` · `portal-rs/crates/bazaar/src/game/runtime/invalidation.rs:181`

**Implementation** Add audited resume and decline/withdraw bound to the existing hold revision and custody fence. Show actor, reason, age and linked listing. Test stale revision, competing approval and sold asset refusal. Own portal-rs/crates/admin/src/bazaar.rs, portal-rs/crates/bazaar/src/moderation.rs, portal-rs/crates/bazaar/src/game/runtime/invalidation.rs and the staff tests.

### BAZAAR-32

**Payment and annulment notice worker is unregistered.** The notify crate already builds portal/email due, reminder, forfeit and deposit refund notices. Its README requires periodic scheduling. The binary registers PortalNotices and Bazaar reconciliation but never schedules money_events::Worker. Turning on the documented flag cannot start the scanner. Search used rg -n 'money_events::Worker|notify.money-events|money_events::' portal-rs.

**Evidence** `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:57,91` · `portal-rs/docs/FLAG_BOUNDARY.md:90` · `portal-rs/crates/notify/src/money_events.rs:1–46` · `portal-rs/crates/notify/src/money_events.sql:4–30` · `portal-rs/crates/notify/README.md:57–73` · `portal-rs/bin/oteryn-portal/src/worker.rs:590–596`

**Implementation** Register the scanner with the shared queue and test the enabled and disabled worker using a real stored payment window and refund. Exclude advancement failures or reversals from live due reminders, and verify notices expire or suppress after payment. Own portal-rs/bin/oteryn-portal/src/worker.rs, portal-rs/crates/notify/src/money_events.sql, portal-rs/crates/notify/src/money_events_tests.rs and the flag inventory.

### BAZAAR-33

**Auction and offer notification delivery channels.** Outbid, watched deadline, matching search and verified settled-win portal inbox delivery are wired. The auction worker selects only PortalInbox and explicitly denies NewOffer. It does not deliver ordinary auction/search events by email or native client and has no completion, new offer or custody-problem event for sellers.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:432–437,822` · `portal-rs/crates/bazaar/src/notify.rs:25–49,499–557,817–839` · `portal-rs/bin/oteryn-portal/src/worker.rs:590–596` · `portal-rs/migrations/20261128124400_gap_store_9_bazaar_portal_notices.sql:41–53`

**Implementation** Extend stable transaction events and verified recipients to seller completion and negotiated offers. Route each planned optional channel through preferences and eligibility, with suppression on revoked publication, stale deadline and pending custody. Own portal-rs/crates/bazaar/src/notify.rs, portal-rs/crates/bazaar/src/history/, portal-rs/bin/oteryn-portal/src/worker.rs, portal-rs/crates/notify/src/ and the Game client delivery contract where needed.

### BAZAAR-34

**Bazaar sales never populate character statistics.** Character statistics and rankings read bazaar_sale events, and tests seed them via source_event. The production worker uses that function for deaths. Bazaar updates the sale and listing without sending a sale event in either currency. Search used rg -n 'source_event\\(|bazaar_sale' portal-rs/crates/stats portal-rs/crates/bazaar portal-rs/bin.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:456–466,825` · `portal-rs/crates/stats/src/store.rs:171–195` · `portal-rs/crates/stats/src/worker.rs:250–276` · `portal-rs/crates/stats/src/rankings.rs:283` · `portal-rs/crates/bazaar/src/game/runtime/worker.rs:572–580` · `portal-rs/crates/bazaar/src/game/runtime/gold_worker.rs:473–488`

**Implementation** Emit one privacy-filtered character sale event per verified settlement at the agreed unlock boundary. Reuse the stats ingest and privacy readers and cover both currencies, replay and withdrawn visibility. Own portal-rs/crates/bazaar/src/lifecycle.rs, portal-rs/crates/bazaar/src/game/runtime/worker.rs, portal-rs/crates/bazaar/src/game/runtime/gold_worker.rs and portal-rs/crates/stats/src/worker.rs.

### BAZAAR-35

**Hireling loot and bound minigame reward tradeability coverage.** Bazaar uses Game's verified policy and actual escrow, with no direct hireling or minigame sale path. The plan distinguishes normal hireling loot from nontradeable minigame currency, cards, badges and rewards. No Platform Bazaar fixture proves this cross-feature behavior. Search used rg -ni 'bazaar|tradeab|transferab|loot' portal-rs/crates/hirelings portal-rs/crates/minigames portal-rs/crates/bazaar/tests portal-rs/e2e.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:566,861,868` · `portal-rs/crates/bazaar/src/game/runtime/worker.rs:131–173` · `portal-rs/crates/bazaar/src/game/authority_items.rs:26–46` · `portal-rs/crates/hirelings/src/commands.rs:1` · `portal-rs/crates/minigames/src/pass/README.md:1`

**Implementation** Qualify ordinary eligible hireling loot and explicit refusal of bound or unknown reward instances with Game policy, custody and receipts. Include transferable reward claims and bound unlocks in maturity coverage. Own portal-rs/crates/bazaar/src/game/authority_tests.rs, exact Game fixtures and Game reward/custody producers.

### BAZAAR-36

The migration fold resolved this fresh database failure. [Current folded migration](../../migrations/20261129190000_integration_wallet_maturity_fixes.sql#L9).

**Reversal migrations cannot be applied together on clean PostgreSQL.** The earlier Wallet migration drops coin_purchase_reversals_debit_outcome_check and adds coin_purchase_reversals_recovery_check. The later Bazaar migration unconditionally drops the former name again. On PostgreSQL 18.6 the unmodified migration chain returned SQLSTATE 42704 at 20261130070000. It prevents fresh Portal migration and the full-schema Bazaar fixtures from reaching their assertions.

**Evidence** [portal-rs/migrations/20261130060000_wallet_reversal_recovery_constraint.sql:3–10](https://github.com/Oteryn/Oteryn-Platform/blob/c55771ec0968cb8965cdd9b7716745838993a65f/portal-rs/migrations/20261130060000_wallet_reversal_recovery_constraint.sql#L3-L10) · [portal-rs/migrations/20261130070000_bazaar_reversal_routing.sql:23–30](https://github.com/Oteryn/Oteryn-Platform/blob/c55771ec0968cb8965cdd9b7716745838993a65f/portal-rs/migrations/20261130070000_bazaar_reversal_routing.sql#L23-L30) · `portal-rs/crates/bazaar/src/game/authority_tests.rs:2284–2312`

**Implementation** Approve a forward-only repair that works before the failing migration and accounts for any tracked databases that already applied one or either migration. Preserve the stricter recovery conservation rule and event identity history. Qualify from empty and staged schema states without altering either merged migration. Own a new compatibility migration, DB migration tests, the reversal test fixture and rollout runbook.

### BAZAAR-37

**Browser create and owner resume qualification.** Simulator E2E proves auction publication and Game refusal and exercises cancellation bad input and wrong owner. Creation's mounted form lacks a focused malformed or missing-data case and a seller verified/MFA/sudo refusal sequence with zero draft/deposit/outbox writes. Resume has no browser success, unauthorized and malformed/replay matrix.

**Evidence** `portal-rs/crates/bazaar/src/game/runtime/browser.rs:936–967,1076–1098` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:282–321,599–627,704–715` · `portal-rs/e2e/specs/bazaar.spec.mjs:51–91` · `portal-rs/e2e/bazaar/legacy.spec.mjs:111–137`

**Implementation** Add that input/refusal matrix around the mounted paths, with database assertions on draft, funds and outbox and explicit Resume success after a session reauthorization followed by Game activation. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs tests, portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs and portal-rs/e2e/bazaar/.

### BAZAAR-38

**Mounted scoped bidding and winner payment qualification.** Rust tests cover funding races and scoped authorization, base simulator tests cover malformed zero bid, and the browser funding scenarios cover successful pay and annulment. There is no composed browser matrix crossing both auction authorization and final mutation for rejected or malformed proof, changed request after step-up, a nonwinner paying, or a losing deadline race.

**Evidence** `portal-rs/crates/bazaar/src/game/runtime/browser.rs:979–1003,1076–1098` · `portal-rs/crates/store/src/web.rs:1017–1120` · `portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs:618–686,1414` · `portal-rs/e2e/bazaar/funding.spec.mjs:145–276` · `portal-rs/e2e/specs/game-sim-bazaar.spec.mjs:30`

**Implementation** Run the actual flow with operation authorization enabled, using both MFA and verified email where permitted. Check exact success and replay, wrong member or malformed proof and binding changes alongside final Wallet, deadline and custody evidence. Own portal-rs/e2e/bazaar/funding.spec.mjs, portal-rs/e2e/bazaar/funding.config.mjs and the Store/Bazaar HTTP integration tests.

### BAZAAR-39

**Qualified maturity and restore evidence.** The included producer is synthetic. Existing tests check local escrow, signed snapshots, restore fences and payment. Four maturity-specific cases cannot reach bid, payout-provenance or forfeit assertions (BAZAAR-50). The release is missing exact-head bilateral proof of funded v2 handoff, downstream onward fence, restored finance conservation, cumulative provider reversal, and malformed/unsupported peers across legacy and v2.

**Evidence** `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:94–109,134–144` · `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:478–503` · `portal-rs/crates/bazaar/src/game/PLAT3.md:76–89,194–206` · `portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs:973–1027,1267–1392`

**Implementation** Run full PostgreSQL and browser qualification with the approved Game producer and both authority versions. Verify unknown/cross-version refusal before debit, receipt mismatch and dual restore, plus happy path, compensation and denial on current exact releases. Own portal-rs/e2e/bazaar/, portal-rs/crates/bazaar/src/game/authority_tests.rs, Wallet/payment PG suites, Game fixtures and portal-rs/docs/ops/COIN_MATURITY_ROLLOUT.md.

### BAZAAR-40

**Bid timeline and actionable bid preview.** A bidder sees price/deadline and enters a maximum with the HTML minimum set to one. There is no clearing-price change history, bid count, current server-computed minimum, incremental reserve preview or anti-sniping extension indicator. Private maximum handling already belongs to the domain and should stay private.

**Evidence** `portal-rs/crates/bazaar/src/game/runtime/browser.rs:47,371–400,970–998` · `portal-rs/crates/bazaar/src/domain.rs:50–77` · `portal-rs/crates/bazaar/src/repository.rs:238–249. Absent in the live browser route/form sweep rg -ni 'bid.history|bid.timeline|minimum.next|reserve.preview' portal-rs/crates/bazaar/src/game/runtime portal-rs/templates/bazaar.`

**Implementation** Add a nonbinding preview using the live pricing, funding and extension calculation. Show sanitized clearing-price transitions and count only under an approved public disclosure policy, render own movement and holds separately, and revalidate all mutable amounts on submit. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/domain.rs and portal-rs/templates/bazaar.

### BAZAAR-41

**Seller draft preview, edit, duplicate and relist.** Live selling submits a complete auction and begins custody immediately. Seller actions are Resume, Cancel and the separate buyer pay action. A player cannot preview the approved public sale presentation, correct prepublication terms or reuse a terminal listing as a fresh draft.

**Evidence** `portal-rs/crates/bazaar/src/game/runtime/browser.rs:47,231–237,936–967` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:670–745. Absent outside old item renewal in rg -ni 'relist|duplicate.listing|edit.listing|draft.preview' portal-rs/crates/bazaar/src portal-rs/templates/bazaar.`

**Implementation** Add a pre-issuance preview and local editable draft, plus copy-to-draft using current eligibility and terms. Make public edits explicit and forbid changes affecting any accepted bidder. Get new consent, deposit quote and custody binding on relist. Own portal-rs/crates/bazaar/src/game/runtime/mod.rs, portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/lifecycle.rs and portal-rs/templates/bazaar/.

### BAZAAR-42

**Focused alerts and watch controls from listing detail.** Users can watch from discovery and save searches or read history alerts on the history page. They cannot watch from detail or specify a per-item target price and get a channel-delivered alert for matching new supply. The two watch/search experiences are separate.

**Evidence** `portal-rs/crates/bazaar/src/game/runtime/browser.rs:47,741–800,849–883` · `portal-rs/crates/bazaar/src/history/store.rs:162–185` · `portal-rs/templates/bazaar/discovery.html:1. Absent in the live UI under rg -ni 'price.alert|target.price|watch.*detail' portal-rs/crates/bazaar/src/game/runtime portal-rs/templates/bazaar.`

**Implementation** Expose the existing scoped watch action on detail and saved-search management in the account page. Add optional explicit price-target subscriptions atop eligible discovery and dispatch preference rules, with no duplicate notices on relist or reprice. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/search.rs, portal-rs/crates/bazaar/src/notify.rs and portal-rs/templates/bazaar.

### BAZAAR-43

**Participant support, reconciliation receipts and export.** Buyer/seller history and staff listing reports exist. Players lack a private transaction receipt download, filtered trade export and a support case link carrying the exact sale and custody context. Staff has no participant case view joining dispute, ledger and evidence with redaction.

**Evidence** `portal-rs/crates/bazaar/src/history/mod.rs:24–38,303–350` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:913–934` · `portal-rs/crates/admin/src/bazaar.rs:441–472. Absent in rg -ni 'dispute|export|receipt.download|support.ticket' portal-rs/crates/bazaar/src portal-rs/templates/bazaar portal-rs/crates/admin/src/bazaar.rs.`

**Implementation** Add authenticated private receipts and a privacy-reviewed export, then prefill a support case with stable reference and authorized party role. Show staff redacted case context under scoped access, with an audit trail and a visible participant resolution. Own portal-rs/crates/bazaar/src/history/, portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/admin/src/bazaar.rs and portal-rs/crates/admin/src/support/.

### BAZAAR-44

**Scoped bid proof does not check the submitting browser session.** The funded bid handler passes account identity without the actual browser session hash. The coin adapter reads the stored authorization's hash and supplies that to the consume function as its session check. This verifies the saved binding against itself instead of the active submitting session. The payment path already passes its actual session hash.

**Evidence** `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:84` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:979–998` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:411–425,532–548` · `portal-rs/crates/bazaar/src/game/coin_ports.rs:71–101` · `portal-rs/crates/wallet/src/op_auth.rs:268–290` · `portal-rs/crates/bazaar/src/game/runtime/funding.rs:290–301`

**Implementation** Thread the authenticated browser session identity to fresh bid consumption, preserving authorized exact replay separately. Add a same-account distinct-session refusal and a same-session positive case, asserting no reserve on denied consumption. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/game/runtime/mod.rs, portal-rs/crates/bazaar/src/game/coin_ports.rs and portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs.

### BAZAAR-45

**Authoritative seller selection before fresh listing debit and issuance.** The live create flow validates format, local account, world and uniqueness then persists/debits and issues from the supplied asset IDs and revision. The lower-level owned-character query is unused here. Item preflight checks definition and quantity. Consequently the first definitive subject check can be a Game refusal after the seller deposit. A correctly typed asset reference does not establish that the submitting account controls it.

**Evidence** `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:353–355` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:282–334,366–407,599–627` · `portal-rs/crates/bazaar/src/game/runtime/characters.rs:408–418` · `portal-rs/crates/bazaar/src/game/runtime/worker.rs:81–173` · `portal-rs/crates/bazaar/src/game/game_store.rs:47–85`

**Implementation** Require a current owned-character and world binding before issue, with a suitable authoritative read for item instances where available. Keep the authoritative Game lock/escrow recheck and return typed stale/foreign outcomes. Verify foreign/stale selection leaves no draft, deposit or outbox. Own portal-rs/crates/bazaar/src/game/runtime/mod.rs, portal-rs/crates/bazaar/src/game/runtime/characters.rs, portal-rs/crates/bazaar/src/game/runtime/worker.rs and Game preflight/fixtures.

### BAZAAR-46

**Unsold expiry and cancellation share the terminal label.** The runtime handles safe return for unsold expiry and explicit owner cancel, but both coin close branches call return_unsold and eventually write Cancelled. The Gold path similarly calls the same return workflow. Account UI cannot distinguish a natural no-bid close from voluntary cancellation or identify an unsold auction for a success-rate calculation.

**Evidence** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:383–384` · `portal-rs/crates/bazaar/src/game/runtime/worker.rs:465–469,978–995,1165–1183` · `portal-rs/crates/bazaar/src/game/runtime/gold_worker.rs:320–333` · `portal-rs/crates/bazaar/src/game/runtime/browser.rs:47,383–400`

**Implementation** Record and display the initiating close reason while keeping proof-based return and deposit dispositions. Classify historical states conservatively and test natural expiry, voluntary cancel and Game refusal separately in both currencies. Own portal-rs/crates/bazaar/src/game/runtime/worker.rs, portal-rs/crates/bazaar/src/game/runtime/gold_worker.rs, portal-rs/crates/bazaar/src/lifecycle.rs, portal-rs/crates/bazaar/src/game/runtime/browser.rs and an additive reason field if needed.

### BAZAAR-47

**Global command capacity can impede independent progress.** The outbox gates every new command against the same 24 unaudited operations across the issuer, including cleanup. Independent world operations and safe return/release can be paused by one backlog, while the browser uses its own per-account listing bound. This is a capacity and drain gap even though both existing caps are deliberately bounded and receipt-aware.

**Evidence** `docs/contracts/OTERYN_V2_BAZAAR_CONTRACT_PROPOSAL.md:90` · `portal-rs/crates/bazaar/src/game/game_store.rs:107–127` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:127–140,266–271,634–643` · `portal-rs/crates/bazaar/src/game/runtime/worker.rs:1213–1242`

**Implementation** Qualify limits and per-purpose capacity with operations and Game. Reserve bounded capacity for safe recovery, use fair world/participant scheduling, and verify under backpressure that new obligations can be disabled while older ones still drain. Own portal-rs/crates/bazaar/src/game/game_store.rs, portal-rs/crates/bazaar/src/game/runtime/worker.rs, portal-rs/crates/bazaar/src/game/runtime/config.rs and portal-rs/docs/ops/.

### BAZAAR-48

**Stored scoped authorization can be bypassed by changing the rollout flag.** The bid request records its scoped authorization. Automatic top-up consults that proof and its generation only while the process flag is on, and fresh manual pay selects the legacy branch from the same mutable flag. A rollout rollback can therefore choose different authorization for an already enrolled bid; the existing outgoing guard independently covers some security changes.

**Evidence** `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:55–57,84–86,103–107` · `portal-rs/crates/bazaar/src/game/runtime/funding.rs:60–86,154–176,203–211,266–302` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:555–561`

**Implementation** Persist the minimum authorization profile with the obligation and enforce it for fresh additional funding across configuration changes, including a stale generation. Preserve exact already committed replay. Test on-to-off with an open window and automatic close, and refuse ambiguous proof state before the funding effect. Own portal-rs/crates/bazaar/src/game/runtime/funding.rs, portal-rs/crates/bazaar/src/game/runtime/mod.rs, Wallet operation authorization tests and rollout documentation.

### BAZAAR-49

**Buyer delivery destination cannot be corrected before item handoff.** An item winner's destination comes from the accepted winning bid. The exposed controls cannot update it if that character subsequently becomes ineligible. Once issued, the exact delivery intent owns disposition; a definite delivery refusal may drive compensation instead.

**Evidence** `portal-rs/crates/bazaar/src/game/runtime/mod.rs:500–524,571–573,670–685` · `portal-rs/crates/bazaar/src/game/runtime/worker.rs:538–570,586–595` · `portal-rs/crates/bazaar/src/game/runtime/gold_worker.rs:391–426. Absent in rg -ni 'change.destination|redeliver|destination.update' portal-rs/crates/bazaar/src portal-rs/templates/bazaar.`

**Implementation** Allow a tightly scoped, audited destination correction only before issuance or after proven terminal no effect and explicit same-sale rebinding. Revalidate current ownership/world and keep the original operation immutable. Own portal-rs/crates/bazaar/src/game/runtime/browser.rs, portal-rs/crates/bazaar/src/game/runtime/mod.rs, portal-rs/crates/bazaar/src/game/runtime/worker.rs, portal-rs/crates/bazaar/src/game/runtime/gold_worker.rs and Game contract fixtures.

### BAZAAR-50

**Four maturity funding tests fail before their assertions.** After bypassing only the migration setup blocker in a disposable PostgreSQL database, four tests panicked at fixture line 411 with Unavailable. The shared fixture enables coin maturity then invokes fresh Coin character create, which correctly refuses before a supported Game v2 negotiation exists. The pending-only bid, mature-only close and seller-lot allocation, manual pay/forfeit allocation and trusted zero-hold bid assertions never execute in those cases.

**Evidence** `portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs:399–413,973–1023,1267–1301` · `portal-rs/crates/bazaar/src/game/runtime/mod.rs:313–321,907`

**Implementation** Preserve the separate fresh-create refusal test. Build explicit prior-obligation fixtures for supported legacy replay and exercise maturity allocation through the Wallet/settlement boundary. When the v2 Game path exists, add negotiated end-to-end fixtures that enter the real protocol. Keep every amount and conservation assertion. Own portal-rs/crates/bazaar/src/game/listing_deposit_tests.rs, portal-rs/crates/bazaar/src/game/runtime/mod.rs tests and maturity integration fixtures.

## Validation

The exact base was built with Rust 1.97.0. PostgreSQL 18.6 was available to the focused Bazaar suite via `PORTAL_TEST_DATABASE_URL`. The unmodified full migration chain failed with SQLSTATE `42704` at migration `20261130070000` (BAZAAR-36). A separate disposable database diagnostic restored the missing constraint name immediately before the failing DROP using a redundant copy of the existing recovery check. The diagnostic exercised PostgreSQL cases past migration setup and leaves the exact-base migration failure in place. Browser specs and harness files were inspected as source evidence.

- Exact base, focused domain and core repository suites on PostgreSQL 18.6 where applicable. 3 domain and 19 PostgreSQL tests passed. The core fixtures apply a subset of the migrations.
- Exact base, full-schema Bazaar suite. Clean migration failed before full-schema assertions (BAZAAR-36).
- Separate PostgreSQL diagnostic, listing-deposit and auction-funding group. 30 passed and 4 failed during fixture creation (BAZAAR-50). The diagnostic constraint exists only in the disposable database. No repository migration, test or assertion was changed.
