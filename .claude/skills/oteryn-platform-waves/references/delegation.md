# Delegating work and taking it back

A delegated agent knows only its packet. Most rework comes from packets
that leave out the base, the migration version or the definition of done,
and from returned diffs pushed without review.

## How much to delegate at once

WIP limit: finish the current wave (its parallel units) before starting
the next. Send no
more tasks than results you can review and land the same day.
Parked work stays on its branch with a line in the governing Issue, not as
an open PR.

## The packet

One self-contained text. Plan §10.1 is the base template; include, in this
order:

0. **Consumer map** (first, before any instruction): for each symbol,
   value, route or column the task changes, its callers and consumers with
   `file:line`, the invariants it touches, the scenario variants (success,
   refusal, flag off, empty, replay, concurrent), and the tests that assert
   each changed value. Build it with `rg` on the base SHA. Writes stay
   inside the allowed paths; targeted reads outside them are allowed. The
   coordinator builds the map before dispatch and resolves every hit
   outside the allowed paths (widen the paths, or pair the task with the
   owning one); a site the worker still finds out of scope is reported as
   `OUT OF SCOPE file:line`, never edited.
   Most P0/P1 findings in earlier lanes were a caller, invariant or
   scenario the packet did not name.
1. **Task:** plan id and name, governing Issue, one-sentence goal, plan
   sections to read (by number).
2. **Base:** the exact `main` SHA and the branch name
   (`codex/portal-rs-<ID>` for Codex, a task branch for a subagent). The
   worker's first step is to check that `HEAD` equals that SHA and to stop
   and report on a mismatch.
3. **Migration:** the exact file name assigned centrally, or "none".
4. **Allowed paths:** from the plan row; shared files only by adding a
   line. Everything else is read-only.
5. **Contract:** the contract file and fixture directory, the contract's
   status, and the flag the feature sits behind (default off). For a Game
   wire change: the Game S2 owner's verdict on the consumer map, or "hold"
   (no code until it arrives).
5a. **Design note** (risk classes only: identity, sessions or MFA; game tickets or admission grants; the `/internal/v1` wire with Oteryn-Game; wallet, store, bazaar or payments; migrations; authorization): a
   half-page plan (data flow, invariants, failure and replay handling, the
   tests that prove each) written and reviewed by the coordinator before
   any code. The worker implements the reviewed note; a needed deviation
   stops the work and is reported.
5b. **Effort:** high for the risk classes above and for any fix in them;
   medium otherwise. Self-review and Codex review always run at high.
6. **Success check:** the test that is red on the base and must be green,
   named exactly, plus from `portal-rs/`:
   `cargo fmt --all --check`, `cargo clippy --locked --all-targets -- -D warnings`,
   `cargo test --locked`. Tests cover success, refusal and bad input. A
   PostgreSQL check only when the packet gives a database route; otherwise
   the worker reports `PG: NOT_RUN (no route)` and the coordinator runs the
   module's PostgreSQL tests on a scratch PostgreSQL 18.6 before review.
   `PG: NOT_APPLICABLE` only when the change touches no SQL, repository or
   migration code, with that reason.
7. **Report:** at most 15 lines: result, head SHA, commands with pass/fail
   counts and any `SKIPPED` tests, the consumer map and the literal sweep
   (extra lines allowed for these two), open questions with options and a
   recommendation, what is not done.

A packet that delegates a review, or the fix of review findings, follows
`oteryn-platform-review/references/batch-review.md` §6 instead of items 6
and 7, and item 2 checks `HEAD` against the frozen PR head (a delta: the
new head, with the previous reviewed head as base), not against `main`:
- base and head SHA, the model and effort of each run (sol high, plus astra
  high where the batch-review §1 run table needs it) and, for a code diff above about 1500 code lines, the area runs;
- every finding, with no cap, and a sweep of each class across the diff;
- the failing CI log lines;
- no code edits in the review run.

A review packet returns the merged, verified finding list, whatever its
length; a fix packet returns one numbered status per finding (`FIXED
<test>`, `NOT REPRODUCED`, `BLOCKED <why>`, batch-review §4).

Keep the packet short and decided: name the files, types, functions,
values from the contract and the test for each step, and leave open only
what any competent engineer would choose the same way. Point at repository
files instead of pasting them. Repository subagents use the definitions in
`.claude/agents/`; their tier follows the route's *Tier* column in
`docs/agents/CONTEXT_ROUTING.md`, and the model for a tier comes only from
`docs/agents/META_AGENT_POLICY_BINDING.json`.

## Model tiers (owner rule 2026-12-01)

Set `model` explicitly on every subagent, workflow agent and child session;
never rely on the default.

- haiku: mechanical work (lookups, listings, renames, log and check-run
  reads, regenerating files).
- sonnet: the default, including security and integrity audits, which run
  as read-only Claude subagents and never in Codex Cloud.
- opus: only risk-class design or contracts, a root cause sonnet did not
  settle, a logic conflict, a final P0/P1 verdict, or a deep audit.

Escalate one tier only after a concrete miss.

## Codex Cloud (owner rules 2026-12-01)

**Light checks only.** Paste this line into every Codex Cloud packet:

> Codex Cloud runs light checks only: `cargo fmt`, `cargo check`, Clippy of
> the changed crate and the named unit tests of the changed crate. No full
> workspace build, no full nextest, no PostgreSQL tests, no node boot, no
> heavy suite; those run only in GitHub CI.

For a Codex Cloud packet this replaces the PostgreSQL step of the limits
below: the worker reports `PG: NOT_RUN (Codex Cloud)` and names the PG tests
that cover the change, and those tests run in GitHub CI.

**Watch every Codex Cloud task every 5 minutes** with `poll <thread>` and the
age of the branch head on GitHub (`git ls-remote`).

- Real progress for an implementation task is a new commit or a new diff,
  never `IN_PROGRESS` or a step count. A read-only review task cannot
  commit: its progress is a growing step count in `poll`.
- No progress for 30 minutes, or 0 steps after 15 minutes, means stalled:
  report it and relaunch from the same packet.
- Read a finished task at once.
- An `IN_PROGRESS` turn has no verdict, even when the prompt text contains
  "APPROVE".

## Limits to paste into every packet

The receiving agent cannot see this skill, so paste these lines verbatim:

- No changes outside the allowed paths; no `.github/workflows` unless the packet owns them; no new
  third-party crate unless the packet names it.
- No `unwrap`, `expect` or `panic` outside tests; every game- or
  money-touching feature behind a flag, off by default.
- Never weaken, skip or delete a test; never edit a fixture under
  `docs/contracts/fixtures/` to match the code; never edit a merged
  migration.
- Never read credentials, tokens or `.env` files; never print a database URL.
- Do not read or change Oteryn-Game or any other repository.
- Do not commit notes, logs, scratch output or working files.
- Push only the packet's own branch and only when the packet says so; never
  merge, label or enqueue.
- Before the push: run the touched module's own PostgreSQL tests with
  `PORTAL_TEST_DATABASE_URL` set and show they reached their assertions
  (no `SKIPPED`, test names listed); `rg` every changed literal, version and
  count across `portal-rs/`, `docs/contracts/` and `docs/` and update every
  test, fixture-reader, contract and doc that carries it in the same
  commit; after any merge of `main`, rebuild and rerun the full tests of
  each changed crate; self-review the diff against
  `oteryn-platform-review` §3 at high effort.
- Tests derive expected values from the data, goldens or the constant
  under test; no new hard-coded counts or versions.
- Prove the whole flow (`oteryn-platform-coding`, *Whole flow, flags and
  both locales*): a test through the real caller to the durable result;
  flag off (not linked, not reachable, nothing else broken) and on; pl and
  en; separate worker, restart, restore, retry and replay; existing older
  rows; every list, detail, export, panel and link that reads the changed
  state. List each in the final report as covered with a test name or
  `NOT_APPLICABLE` with the reason.

## Taking the result back

Before a returned diff goes onto a branch:

0. Check the report carries the consumer map, the literal sweep and either
   the PostgreSQL test names that reached assertions or `PG: NOT_RUN (no
   route)` / `PG: NOT_RUN (Codex Cloud)` / `PG: NOT_APPLICABLE` with a
   reason; a report without them goes back to the worker. On `NOT_RUN (no
   route)` the coordinator runs the PG tests itself; on `NOT_RUN (Codex
   Cloud)` the named PG tests run in GitHub CI; neither is bounced back.
1. Check it applies on the packet's base, then against current `main` with
   `git merge-tree --write-tree origin/main HEAD`; merge only on a conflict.
2. Read the full diff. Reject or trim: files outside the allowed paths,
   stray notes, weakened assertions, `#[ignore]`, edited fixtures, renamed
   migrations, unrelated refactors, a flag defaulting on.
3. Check the migration version is still free on `main` and in open PRs.
4. Run the success check yourself, including the PostgreSQL tests with a
   database; the agent's report is a claim (`oteryn-platform-verify`).
5. Review it (`oteryn-platform-review`), push one commit, then open or
   update the PR from the template.

A task that died without a result is restarted from the same packet, not
silently dropped. Track every delegated task until its result is merged,
rejected or explicitly parked.
