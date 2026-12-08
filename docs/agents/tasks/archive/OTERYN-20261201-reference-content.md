---
task_id: OTERYN-20261201-reference-content
governing_issue: 1115
required_reads:
  - docs/architecture/adr/0042-non-native-reference-content-boundary.md
  - docs/contracts/NON_NATIVE_REFERENCE_CONTENT_CONTRACT.md
search_first: []
optional_reads: []
---

# OTERYN-20261201-reference-content

## Goal

Deliver the first offline SOURCE-PIPELINE slice of issue #1115 as an
independent Rust ReferenceContent crate. The allocated branch is
`codex/ref-content`, based on `462b799ae8259ad4636983494502c42656bf1d14`.

## Acceptance criteria

- [x] Require opt-in and verify the pinned local archive before parsing.
- [x] Apply bounded static extraction to explicit numeric item fields, with
  separate profile identities and an allowlisted shared XML source.
- [x] Emit stable source-local identities and a digest-bound
  `NON_AUTHORITATIVE_REFERENCE` snapshot with unverified publication rights.
- [x] Exercise deterministic output and fail-closed input handling with
  generated fixtures and run focused Rust checks.

## Ownership

```yaml
owned_paths:
  - portal-rs/crates/reference-content/**
  - portal-rs/Cargo.toml
  - portal-rs/Cargo.lock
  - docs/agents/tasks/active/OTERYN-20261201-reference-content.md
modules:
  - reference-content
dependencies:
  - ADR 0042
  - Non-native Reference Content Contract
blockers: []
cross_repository_tasks: []
```

## Context checkpoint

```yaml
checkpoint_version: 1
updated_at: 2026-12-08T16:05:58Z
head: UNKNOWN
branch: codex/ref-content
pr: none
status: completed
context_routes: []
owned_paths:
  - portal-rs/crates/reference-content/**
  - portal-rs/Cargo.toml
  - portal-rs/Cargo.lock
  - docs/agents/tasks/active/OTERYN-20261201-reference-content.md
proven:
  - Delivery merged into Platform main in PR #2076 at 98c48ce3f7c66a98c86bb9407eb397960ffd7786. This packet releases ownership while governing issue #1115 remains open.
  - Synthetic fixtures validate numeric field normalization, artifact pinning, archive and XML bounds, and profile-specific snapshot identity.
  - The extractor emits private JSON without a GameCatalog activation or public consumer path.
derived: []
unknown:
  - Extraction against the pinned owner archive. Its bytes were unavailable in this workspace.
  - Publication rights for any third-party-derived fields in downstream consumer slices.
conflicts: []
first_failure:
  marker: none
  evidence: none
rejected_hypotheses: []
changed_paths:
  - portal-rs/crates/reference-content/
  - portal-rs/Cargo.toml
  - portal-rs/Cargo.lock
  - docs/agents/tasks/active/OTERYN-20261201-reference-content.md
validation:
  - command: cargo fmt --all -- --check
    result: PASS
    evidence: Rust 1.97.0 workspace format check.
  - command: cargo clippy -p oteryn-reference-content --all-targets -- -D warnings
    result: PASS
    evidence: Library, test and CLI targets.
  - command: cargo test -p oteryn-reference-content --lib
    result: PASS
    evidence: 11 tests.
  - command: cargo build --locked -p oteryn-reference-content --bin reference-content-extract
    result: PASS
    evidence: CLI smoke verified missing opt-in, invalid profile and mismatched pin refusals.
  - command: DB and browser E2E
    result: NOT_APPLICABLE
    evidence: The tool reads a local archive and writes a JSON document to stdout with no DB or portal path.
blockers: []
next_action: none, delivered by PR #2076 and archived
```

## Source branch closeout

```yaml
source_branch_disposition: retain
source_branch_reason: Platform owner blakinio retains the original delivery ref for audit provenance until the owner reviews it for branch cleanup.
source_branch_evidence: Origin refs/heads/codex/ref-content resolves to 3d57713885f90e1f772b75dffd26f01a632a743b. PR #2076 integrated the delivery at 98c48ce3f7c66a98c86bb9407eb397960ffd7786.
```

## Notes

Further extractors and Wiki or PlayerCompanion consumption are separate slices.
The release owner must verify the rights holder, applicable terms,
distribution compatibility and required notices for the exact material before
any public use. Current deterministic Oteryn gameplay claims require
independent authoritative GameCatalog or ruleset evidence.
