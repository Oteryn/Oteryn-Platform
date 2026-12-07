# Review burst: parallel Codex Cloud review of one frozen head

Owner rule (2026-12-06, through the coordinator). It applies to every package
PR. `batch-review.md` still governs grading, verification and the stop rule.
Every run is a read-only Codex Cloud task at effort `high`, never `medium`.

## 0. Pick the shape

Count the PR: `gh api repos/Oteryn/Oteryn-Platform/pulls/N --jq '.additions,.deletions,.changed_files'`.

| PR | runs |
|---|---|
| more than 1500 changed lines or more than 40 files | area runs + 1 holistic + 1 astra |
| risk class (auth, money, admin panel, migrations, Game wire) | at least 1 holistic + 1 astra |
| anything else | 1 holistic |

## 1. Freeze

Record the head `H` and the merge base `B`
(`gh api repos/Oteryn/Oteryn-Platform/compare/main...H --jq .merge_base_commit.sha`).
Nobody pushes to the branch until the round's fixes land in one push.

## 2. Map the diff

List the changed files with their line counts, page by page:

```
gh api "repos/Oteryn/Oteryn-Platform/compare/B...H?per_page=100&page=P" \
  --jq '.files[]|"\(.additions+.deletions) \(.filename)"'
```

The compare API stops at 300 files. Past that, run `git diff --stat B H` in a checkout.

Sum the lines per directory, 2 to 4 levels deep (awk). The result is a table of `lines | files | directory`.

## 3. Cut the areas

- Make 4 to 6 areas, each one coherent module: one feature or subsystem with its routes, handlers, storage and tests together. Never split a feature.
- Keep each area at or below about 2000 hand-written lines. Split a big directory by its subdirectories, and ignore generated files.
- Put each migration in the area of the module that owns it.
- Give the shared core its own area: routing, auth middleware, config and common types.
- Put the test and harness changes in one area, with this question: does any test or fixture change hide a production defect?
- ADM packages: one area per lane, merged down to at most 6 or 7 areas.

## 4. Area prompt

Use one template for all areas. Only the AREA line differs.

> AREA review, part of a parallel burst (K area runs + 1 holistic + 1 astra,
> same frozen head). Repo Oteryn-Platform PR #N, frozen head H, branch X.
> Diff: `git diff B H -- <area paths>`. Review ONLY your area, but follow
> calls into other files when needed. Look for regressions against the base
> and for these defect classes: <the 13 classes of
> `adm-panel-review-checklist.md`, or the classes that apply to the area>.
> Already known, do not re-report: <earlier findings and the pre-existing list>.
> Build a table of EVERY instance in your area:
> `class | file:line | test | INTRODUCED/PRE-EXISTING | verdict`.
> Read-only; no database suites. A P0 or P1 needs input → caller → wrong result,
> each with file:line. Report everything in one pass. End with exactly one
> line: `VERDICT: APPROVE` or `VERDICT: REJECT`.
> AREA: <name>: <exact path list>.

## 5. Holistic prompt

The holistic run reviews the whole diff `B..H`. For each defect class it builds one table of every instance across ALL areas. It also checks cross-module interactions:

- an auth decision made in one module and trusted in another;
- a migration and its consumers;
- the wire schemas.

The grading is the same as for the area runs.

## 6. Astra prompt

The astra run uses the holistic text with `OTERYN_CODEX_MODEL=gpt-6.2-astra` at effort `high`. It finds more defects and more noise, so its P0 and P1 findings count only after you trace a REAL path.

## 7. Launch everything at once

- Submit the K+2 tasks back to back, without waiting between them, all on branch X at H. At most 10 tasks.
- Record the task ids and send them to the coordinator.
- A GitHub connector review may count as the holistic run only if it ran on H. It never replaces the area runs or the astra run.

## 8. Merge the findings

1. Wait until every run is done.
2. Make one list, deduplicated BY CLASS. A root cause found by three runs is one item with all its instances.
3. Verify every P0 and P1 yourself: trace the path, and grade it INTRODUCED or PRE-EXISTING against the base.
4. Send P2 findings to the backlog. Collect PRE-EXISTING items in one sweep issue.

## 9. One fix round

1. Run fix tasks in parallel, one per area, on disjoint files. Each task fixes EVERY instance of its classes, with a red-then-green test.
2. Run one holistic check of the combined result, plus your local checks.
3. Make ONE push. Its head is H2.

## 10. One delta review

Run one delta review over `H..H2`. It checks that each fix covers the whole class.

If the delta review finds a SIBLING of an earlier class, do not start another delta. Rerun steps 1–8 on H2. Never chain delta reviews.
