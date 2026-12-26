---
task_id: OTERYN-20261226-roster-profile
governing_issue: 2317
required_reads:
  - docs/contracts/OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md
search_first: []
optional_reads: []
---

# OTERYN-20261226-roster-profile

## Goal

Governing GitHub Issue: #2317. Supply fresh character details to opted-in clients.

## Acceptance criteria

- [x] Preserve legacy responses and omit stale or mismatched profiles.
- [ ] Verify a live roster on test.oteryn.com only.

## Ownership

```yaml
owned_paths:
  - docs/contracts/OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md
  - portal-rs/crates/characters/src/lcfa/store.rs
  - portal-rs/crates/characters/src/overview/game.rs
  - portal-rs/crates/characters/src/overview/mod.rs
  - portal-rs/crates/player-api/src/client_fixtures_tests.rs
  - portal-rs/crates/player-api/src/lib.rs
  - docs/agents/tasks/active/OTERYN-20261226-roster-profile.md
modules:
  - characters, player-api
dependencies:
  - public-projections
blockers:
  - staging-queue
cross_repository_tasks:
  - Oteryn-Game
```

## Context checkpoint

```yaml
checkpoint_version: 1
updated_at: 2026-12-26T10:42:25Z
head: ead08b21e1c093b218f52a7262deea7a23d6c80a
branch: codex/roster-level-vocation
pr: none
status: waiting
context_routes:
  - docs/contracts/OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md
owned_paths:
  - docs/contracts/OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md
  - portal-rs/crates/characters/src/lcfa/store.rs
  - portal-rs/crates/characters/src/overview/game.rs
  - portal-rs/crates/characters/src/overview/mod.rs
  - portal-rs/crates/player-api/src/client_fixtures_tests.rs
  - portal-rs/crates/player-api/src/lib.rs
  - docs/agents/tasks/active/OTERYN-20261226-roster-profile.md
proven:
  - Legacy and opt-in roster responses tested on local PostgreSQL
derived: []
unknown:
  - Availability of fresh projections on staging
conflicts: []
first_failure:
  marker: none
  evidence: none
rejected_hypotheses: []
changed_paths:
  - docs/contracts/OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md
  - portal-rs/crates/characters/src/lcfa/store.rs
  - portal-rs/crates/characters/src/overview/game.rs
  - portal-rs/crates/characters/src/overview/mod.rs
  - portal-rs/crates/player-api/src/client_fixtures_tests.rs
  - portal-rs/crates/player-api/src/lib.rs
  - docs/agents/tasks/active/OTERYN-20261226-roster-profile.md
validation:
  - command: cargo test --locked -p oteryn-player-api --lib -- --test-threads=2
    result: PASS
    evidence: 20 passed on local PostgreSQL 18 with Rust 1.100.0
blockers:
  - Oracle staging runs 51644644000 and 51917288838 queued and pending
next_action: Check staging queue before dispatching tested candidate to avoid replacing pending deployment.
```

## Source branch closeout

```yaml
source_branch_disposition: pending
source_branch_reason: Awaiting staging validation
source_branch_evidence: pending
```
