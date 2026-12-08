# ADR 0048 — Generic entitlement identity and lifecycle

## Status

Accepted — 2026-12-08

Accepted 2026-12-08 for D26 and ENT-1. [Issue #1467](https://github.com/Oteryn/Oteryn-Platform/issues/1467)

## Identity and authority

ProductsEntitlements issues opaque RFC-variant UUIDv7 identifiers and binds each
right permanently to one product version and one account or character.
Character-target issuance records the beneficiary account as provenance. Current
Character Authority ownership and lifecycle evidence governs character use.
A delivery context can additionally bind an account, character, world and
channel when the product requires them.

Policy artifacts pin immutable semantics by ID, revision and SHA-256. Each
version defines the profile, target, issuance and interval rules, transfer and
closure policy, and exactly one post-delivery classification. Product versions
use canonical positive decimal strings over the full unsigned 64-bit range.
Profile B restricts versions and lifecycle revisions to int53. Activation is a
separate per-version decision. Store enrollment binds the canonical catalogue
revision, offer key, indexed unit and digest to the exact policy.

The source key is the kind, owning record UUID and zero-based unsigned 32-bit
unit ordinal. The closed kinds are order unit, voucher redemption, admin grant,
support grant, campaign reward, referral reward, season-pass claim and migration
import. An adapter resolves aliases to one owning economic unit. Store uses the
fulfilment-unit UUID. Historical Store IDs, delivery records and Premium remain
under their existing contracts.

Source and lifecycle requests use versioned, domain-tagged canonical tuples
with RFC UUID bytes, fixed-width big-endian integers, 32-bit length-prefixed
strings and octets, and one-byte presence flags. Requested times are signed UTC
epoch seconds. Persist and compare both bytes and SHA-256. Historical result
access comes before replay lookup, and exact replay precedes new-effect policy
and expected revision checks. A conflicting reuse rejects. Recovery after an
uncertain commit queries the same durable key on a fresh connection.

## Lifecycle and delivery

The head starts at revision 1 and advances with append-only full interval and
state snapshots. Intervals are second-aligned UTC and half-open. An open end
requires explicit policy. Revocation takes effect on commit with its historical
decision time taken from the database clock after waits. The recording time is
independent of the decision. B2 positions are allocated after the other locks
under the existing singleton counter and commit with the source or operation,
event and head. Exact replay and expiry generate zero hints.

Profile B has one persistent slot per account, product and version. A finite
repeat purchase extends an active or scheduled interval and restarts an expired
interval at the locked authority decision time. It retains the entitlement ID.
Revoked slots and open-ended repeat plans require an approved rule before
accepting a sale. Live checkout needs a joint commit or an approved fenced
commercial protocol. The frozen serializer validates endpoints and lease
timestamps. Its healthy poll, skew and lease maxima remain 10, 5 and 3600
seconds respectively. Refresh is two-thirds of the resulting lease rounded
down, and cutoff accounts for the appropriate commercial end.

Profile D binds the requested character, service and version, requesting account,
entitlement and reservation revision, and distinct delivery and Character
Authority operation IDs before dispatch. The owning outbox persists the intent
in the same transaction. Only one reservation can remain outstanding. A
timeout or ordinary absence leaves the operation in reconciliation under its
original correlation. An authoritative completion consumes that reservation
even after expiry, a security fence or revocation. Cancelled and revoked heads
retain their state and bounds when settlement is appended. Terminal no-effect
proof releases the right only when the pinned policy permits it and the
commercial state admits a release.

## Export, closure and activation

Account export uses repeatable-read projections ordered by entitlement ID and
revision, or reservation ID and settlement revision. The account sees its
account-held history, original character issuance for its historical beneficiary
account, and customer-safe operation facts under the requesting account.
Character IDs, current ownership, later owners' events, raw receipts and
internal request evidence are excluded. Live character disclosure requires a
qualified ownership fence.

Pending termination fences new effects under the account lock. Cancelling
termination permits later effects after fresh eligibility checks. Final
termination requires the Game proof in the existing boundary before applying a
pinned closure disposition. Transfer and closure for character rights use
current authoritative disposition. Confirmed delivered value follows the
pinned reversible, compensating, deny-future-use or manual-reconciliation rule
under the named effect owner. A durable unresolved handoff requires an accepted
policy and reconciliation owner. Security-only revocation invalidates security
evidence independently of commercial history and B1 state.

ENT-1 starts with the additive ledger and compile-time fixture issuance.
`PRODUCTS_ENTITLEMENTS_GENERIC_LEDGER_ENABLED` defaults off. Per-version
activation gates new fixture issuance. Live enrollment requires scoped role
grants, policy and catalogue approval, a qualified B1/B2 adapter, owning
dispatch and reconciliation, and Identity export and closure integration.
Rollback closes admission while preserving historical replay, authority fences
and outstanding settlements. A legacy reader can serve only if it honors those
durable records and fences. The Prey amendment remains proposed.
