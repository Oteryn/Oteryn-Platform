---
task_id: OTERYN-20261201-rust-editorial-editions
governing_issue: 1481
required_reads: []
search_first: []
optional_reads: []
---

# Rust CMS editorial editions

## Goal

Prepare the four expanded bilingual editions from the October starter for
review and publication through the Rust CMS. Record qualification evidence
and the production and Game dependencies.

## Acceptance criteria

- [x] Prepare PL and EN copy for getting started, server information, support and bug reporting.
- [x] Qualify the draft, publication, audit and localized readback path in disposable PostgreSQL.
- [x] Inspect the rendered editions at desktop and mobile widths.
- [ ] Publish the approved revisions in production and verify public readback.
- [ ] Qualify a native Game catalogue snapshot under #330.

Base commit `462b799ae8259ad4636983494502c42656bf1d14`.

## Ownership

```yaml
owned_paths:
  - docs/content/portal-editorial/
  - portal-rs/crates/content/src/pages/tests.rs
  - portal-rs/crates/content/src/pages/tests/editorial_editions.rs
  - docs/agents/tasks/active/OTERYN-20261201-rust-editorial-editions.md
modules:
  - content
dependencies:
  - Existing Rust CMS editor and paired publication window
blockers:
  - Exact production publication requires operator approval.
cross_repository_tasks:
  - Game producer contract and canonical catalogue snapshot under #330
```

## Context checkpoint

```yaml
checkpoint_version: 1
updated_at: 2026-12-01T09:59:19Z
head: UNKNOWN
branch: codex/editorial
pr: none
status: waiting
context_routes: []
owned_paths:
  - docs/content/portal-editorial/
  - portal-rs/crates/content/src/pages/tests.rs
  - portal-rs/crates/content/src/pages/tests/editorial_editions.rs
  - docs/agents/tasks/active/OTERYN-20261201-rust-editorial-editions.md
proven:
  - The pinned Rust migrations already supply basic editions for the four slugs on fresh databases.
  - The new copy is held in Markdown files for the existing staff editor.
  - Local Chromium confirmed the published guides at 390px and 1280px.
  - Four paired publication transactions recorded the expected actor and publication start. All eight localized routes and both help aliases returned the published editions.
derived: []
unknown:
  - Actual production content, current editor revisions and approved publisher.
  - Coordinator Jira synchronization.
conflicts: []
first_failure:
  marker: db-free-lib-tests
  evidence: 23 existing tests require PORTAL_TEST_DATABASE_URL. PostgreSQL was supplied only to focused CMS tests.
rejected_hypotheses: []
changed_paths:
  - docs/content/portal-editorial/
  - portal-rs/crates/content/src/pages/tests.rs
  - portal-rs/crates/content/src/pages/tests/editorial_editions.rs
  - docs/agents/tasks/active/OTERYN-20261201-rust-editorial-editions.md
validation:
  - command: cargo fmt --all -- --check
    result: PASS
    evidence: Rust 1.97.0.
  - command: cargo clippy -p oteryn-content --all-targets -- -D warnings
    result: PASS
    evidence: Rust 1.97.0.
  - command: cargo test -p oteryn-content --lib
    result: FAIL
    evidence: DB-free invocation reported 37 passes and 23 existing failures requiring a database.
  - command: cargo test -p oteryn-content --lib editorial_drafts_render_localized_headings_and_next_steps
    result: PASS
    evidence: All eight files render headings and a locale-matched next step.
  - command: Named CMS library tests on disposable PostgreSQL 18
    result: PASS
    evidence: editorial_drafts_publish_as_audited_bilingual_pairs, paired_page_window_requires_current_editions_and_editor_permission, and postgres_pages_publication_and_legal_history.
  - command: Focused Chromium smoke against the local CMS router
    result: PASS
    evidence: Eight localized pages and two Help aliases at 390px and 1280px, localized headings and links, no horizontal overflow, and navigation between Help, the bug guide and the account recovery FAQ.
blockers:
  - Operator approval for production publication and live readback.
  - Game catalogue producer evidence under issue 330.
next_action: Operator reviews the exact editions and approves the publisher, target and cutover window before the production CMS changes.
```

## Source branch closeout

```yaml
source_branch_disposition: retain
source_branch_reason: Branch-only delivery for operator review.
source_branch_evidence: User-directed branch codex/editorial, with no pull request.
```
