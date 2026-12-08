# Architecture Decision Records

ADRs record durable architecture decisions that should survive individual tasks and chat sessions. Architecture authority and precedence are defined by `../ARCHITECTURE_AUTHORITY.md` and ADR 0022.

## Lifecycle values

Every ADR must contain exactly one lifecycle declaration using one of the repository's established forms:

```text
- Status: Accepted
Status: Accepted
## Status

Accepted
```

The lifecycle token must begin with one of:

- `Proposed`
- `Accepted`
- `Superseded`
- `Rejected`

A declaration may add a bounded qualifier or date after the lifecycle token. Multiple lifecycle declarations in one ADR are rejected. A `Superseded` record must identify a resolvable replacement. Read the ADR itself for exact scope and activation limits.

## Allocation

Allocate a new ADR only after scanning every file in this directory and open architecture PRs. Use the next integer after the highest observed numeric prefix; do not reuse gaps.

Closed unmerged PR #1065 historically proposed ADR prefix `0038`, but that draft was superseded before acceptance and is intentionally not reused. Protected `main` contained accepted ADR 0040 before the 2026-08-15 cross-repository review reconciliation; no open architecture PR claimed `0041`, so the successor ecosystem decision is allocated as ADR 0041. Architecture Review Issue #1121 subsequently verified that `0042` was unclaimed before allocating the non-native reference-content boundary. On 2026-10-12 open PR #1558 claimed `0045`, so the Platform PostgreSQL decision is allocated as ADR 0046.

Existing duplicate identifiers are historical compatibility defects. Do not rename or renumber accepted records without a separate compatibility decision that preserves inbound references.

## Machine validation

Run:

```bash
python3 tools/validation/adr_registry.py
python3 tools/validation/test_adr_registry.py
```

The repository test suite executes both through `tools/validation/phpunit/AdrRegistryValidationTest.php`, registered in `phpunit.xml` without changing workflow files.

The validator fails closed for:

- invalid ADR filenames;
- missing or ambiguous lifecycle declarations;
- README inventory drift;
- a new duplicate numeric prefix;
- any change to the exact historical duplicate-path allowlist;
- a missing or ambiguous supersession target.

The historical exception is a closed exact-path allowlist, not permission to create more collisions. Existing paths remain the stable inbound-reference identity for this bounded compatibility repair.

## Inventory

Inventory reconciled on 2026-10-11. Duplicate prefixes are intentionally shown rather than hidden. Prefix `0038` remains intentionally absent because the only proposal using it was closed unmerged in PR #1065 and must not be resurrected merely to fill a numbering gap. ADR 0040 is retained with `Superseded` lifecycle; ADR 0041 is the current ecosystem-topology successor; ADR 0042 defines the non-native reference-content boundary. ADR 0043 is the current Proposed native GameCatalog persistence-composition decision under Issue #1460 and is non-authoritative until accepted. ADR 0044 is the Accepted preproduction-store native route publication fence (owner option a, 2026-10-11, Issue #1474). ADR 0046 is the Accepted decision that Platform persistence moves to PostgreSQL in its own instance (owner decision, 2026-10-12, Issue #1474). ADR 0045 is the Proposed native Gateway recovery and multichannel login decision under Issue #1559 and is non-authoritative until accepted.

- `0001-laravel-modular-monolith.md`
- `0003-defer-payments-module.md`
- `0004-authoritative-platform-account-ownership.md`
- `0005-character-creation-product-policy.md`
- `0006-admin-rbac-and-audit-policy.md`
- `0007-phase7-engineering-and-production-go-live-gate.md`
- `0008-oteryn-frontend-information-and-shell-architecture.md`
- `0008-risk-based-continuous-e2e-validation.md`
- `0009-oteryn-game-authentication-architecture.md`
- `0010-native-gameplay-protocol-selection.md`
- `0010-wiki-module-and-persistence-foundation.md`
- `0011-safe-editorial-media-boundary.md`
- `0011-single-native-protocol-version.md`
- `0012-public-wiki-read-search.md`
- `0013-wiki-administration.md`
- `0014-wiki-editorial-media-integration.md`
- `0015-machine-enforced-portal-acceptance-ledger.md`
- `0015-wiki-launch-content-provisioning.md`
- `0016-character-bazaar-wallet-and-escrow.md`
- `0016-versioned-game-catalog-snapshots.md`
- `0017-account-security-lifecycle.md`
- `0017-platform-support-moderation-boundary.md`
- `0018-game-catalog-unknown-verified-boundary.md`
- `0018-read-only-community-data-boundary.md`
- `0019-game-catalog-runtime-loot-thresholds.md`
- `0020-use-single-level-gateway-public-hostname.md`
- `0021-provider-neutral-payment-security-core.md`
- `0022-architecture-authority-index-and-focused-canonical-documents.md`
- `0023-machine-readable-architecture-decision-backlog.md`
- `0024-merged-source-branch-lifecycle-policy.md`
- `0025-player-companion-and-portal-tools-boundary.md`
- `0026-proprietary-repository-licensing-policy.md`
- `0027-confidential-vulnerability-disclosure-policy.md`
- `0028-platform-accountid-cross-boundary-identity.md`
- `0029-platform-world-channel-identity-and-topology.md`
- `0030-native-character-portfolio-account-center-v2.md`
- `0031-native-oteryn-v2-integration-boundary.md`
- `0032-portal-composition-tracking-and-server-system-ownership.md`
- `0033-federated-content-search-and-discoverability.md`
- `0034-native-game-catalog-content-ownership.md`
- `0035-first-party-client-distribution-and-updater-trust-boundary.md`
- `0036-platform-api-activation-and-first-surface-policy.md`
- `0037-terminal-source-branch-lifecycle.md`
- `0039-historical-work-canonicalization-and-managed-recovery.md`
- `0040-oteryn-ecosystem-repository-topology-and-atlas-extraction.md`
- `0041-ecosystem-repository-authority-contracts-and-atlas-integration.md`
- `0042-non-native-reference-content-boundary.md`
- `0043-native-game-catalog-persistence-composition.md`
- `0044-preproduction-store-native-route-publication.md`
- `0045-native-gateway-recovery-and-multichannel-login.md`
- `0046-platform-persistence-moves-to-postgresql.md`
- `0047-admin-control-plane-channel.md`
- `0048-generic-entitlement-identity-and-lifecycle.md`

## Preserved legacy duplicate paths

The validator permits exactly these historical sets:

- `0008`: `0008-oteryn-frontend-information-and-shell-architecture.md`, `0008-risk-based-continuous-e2e-validation.md`
- `0010`: `0010-native-gameplay-protocol-selection.md`, `0010-wiki-module-and-persistence-foundation.md`
- `0011`: `0011-safe-editorial-media-boundary.md`, `0011-single-native-protocol-version.md`
- `0015`: `0015-machine-enforced-portal-acceptance-ledger.md`, `0015-wiki-launch-content-provisioning.md`
- `0016`: `0016-character-bazaar-wallet-and-escrow.md`, `0016-versioned-game-catalog-snapshots.md`
- `0017`: `0017-account-security-lifecycle.md`, `0017-platform-support-moderation-boundary.md`
- `0018`: `0018-game-catalog-unknown-verified-boundary.md`, `0018-read-only-community-data-boundary.md`

Changing one of these exact sets requires an explicit compatibility review. Every other duplicate prefix is rejected.

When a decision changes, add a new ADR and mark the old one `Superseded` rather than rewriting history silently.

## Retired decisions

ADR 0002 (separate Platform and legacy game-server repositories) and the legacy ADR 0021 (game-server-owned character deletion lifecycle) were retired on 2026-10-11 as part of the native-only decision recorded in the owner decision index. Their files are deleted; Git history keeps them. Prefix `0021` is no longer a duplicate: the single remaining ADR is `0021-provider-neutral-payment-security-core.md`. Current boundaries are owned by ADR 0031, ADR 0041 and the Oteryn-Game contracts.
