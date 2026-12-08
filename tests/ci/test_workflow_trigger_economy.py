#!/usr/bin/env python3
from __future__ import annotations

import re
import runpy
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW_ROOT = ROOT / ".github" / "workflows"

HEAVY_WORKFLOWS = (
    "edge-security-emulation.yml",
    "platform-db-outage-validation.yml",
    "phase7-production-like-validation.yml",
    "game-auth-ticket-concurrency.yml",
)

REQUIRED_IGNORES = (
    "'AGENTS.md'",
    "'docs/agents/PLATFORM_AGENT_BOOTSTRAP.md'",
    "'docs/agents/**'",
    "'.github/ISSUE_TEMPLATE/**'",
    "'.github/PULL_REQUEST_TEMPLATE.md'",
)

RETIRED_WORKFLOWS = (
    "account-security-format-diagnostics.yml",
    "account-security-static-diagnostics.yml",
    "deep-system-validation.yml",
    "native-auth-canary-cache-build.yml",
    "native-auth-ephemeral-cutover-rehearsal.yml",
    "portal-exhaustive-acceptance.yml",
    "portal-exhaustive-audit.yml",
    "portal-exhaustive-trigger-coupling.yml",
    # Laravel and Go gateway lanes retired when both moved to legacy/ and
    # were then removed (owner decision 2026-11-11).
    "acceptance-soak.yml",
    "acceptance-stability.yml",
    "acceptance-validation.yml",
    "announcements-acceptance.yml",
    "build-synology-staging-images.yml",
    "character-bazaar-staging-control.yml",
    "character-bazaar-staging-validation.yml",
    "community-data-acceptance.yml",
    "content-scale-acceptance.yml",
    "deploy-synology-staging.yml",
    "downloads-acceptance.yml",
    "editorial-media-acceptance.yml",
    "error-state-acceptance.yml",
    "events-acceptance.yml",
    "game-catalog-contract.yml",
    "game-gateway-ci.yml",
    "playwright-runtime-validation.yml",
    "portal-acceptance-contract.yml",
    "portal-e2e-audit.yml",
    "recover-synology-staging-schema.yml",
    "repair-synology-autostart.yml",
    "repair-synology-compose-orphans.yml",
    "support-legal-acceptance.yml",
    "support-moderation-acceptance.yml",
    "synology-container-hygiene.yml",
    "synology-production-target-preflight.yml",
    "synology-rollback-contract.yml",
    "wiki-reconciliation-acceptance.yml",
    # Synology host decommissioned; oracle-operations.yml operates oteryn-vps.
    "synology-diagnostics.yml",
)

# The Laravel app and Go gateway were removed: no workflow may set up PHP or Go or
# install Composer packages.
LEGACY_TOOLCHAIN_MARKERS = (
    "shivammathur/setup-php",
    "actions/setup-go",
    "composer install",
)

GLOBAL_PULL_REQUEST_WORKFLOWS = {
    "ci.yml",
    # platform-heavy-gate must report for every PR, including docs-only PRs.
    # The database and browser jobs are admitted by the heavy-tests label.
    "portal-rs-e2e.yml",
    # This housekeeping workflow has a tiny trusted PR observation job and a
    # separately trusted pull_request_target closeout job. It is intentionally
    # repository-wide and therefore cannot be path-admitted like a domain gate.
    "github-actions-storage-hygiene.yml",
}

GLOBAL_MAIN_PUSH_WORKFLOWS = {
    "ci.yml",
    # Required post-merge heavy qualification of every main SHA.
    "portal-rs-e2e.yml",
}

ACTIVE_TASK_TRIGGER = re.compile(
    r"docs/agents/tasks/active/[A-Za-z0-9._-]+\.md"
)


def trigger_prefix(text: str) -> str:
    return text.split("permissions:", 1)[0]


def event_block(trigger: str, event: str) -> str | None:
    lines = trigger.splitlines()
    header = f"  {event}:"
    try:
        start = lines.index(header)
    except ValueError:
        return None

    end = len(lines)
    for index in range(start + 1, len(lines)):
        line = lines[index]
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if not line.startswith(" "):
            end = index
            break
        if re.match(r"^  [A-Za-z0-9_-]+:\s*$", line):
            end = index
            break
    return "\n".join(lines[start:end]) + "\n"


def has_path_filter(block: str | None) -> bool:
    if block is None:
        return False
    return "    paths:\n" in block or "    paths-ignore:\n" in block


def targets_main(block: str | None) -> bool:
    if block is None:
        return False
    return bool(re.search(r"(?m)^      - ['\"]?main['\"]?\s*$", block))


def has_superseded_run_cancellation(text: str) -> bool:
    match = re.search(r"(?m)^  cancel-in-progress:\s*(.+)$", text)
    if match is None:
        return False
    value = match.group(1).strip()
    if value == "true":
        return True
    # Workflows that also serve non-PR events may cancel only the replaceable
    # PR generation while preserving trusted/manual/scheduled executions.
    return "github.event_name == 'pull_request'" in value


def has_stable_pr_concurrency_identity(text: str) -> bool:
    match = re.search(r"(?m)^  group:\s*(.+)$", text)
    if match is None:
        return False
    value = match.group(1).strip()
    # A PR number is the strongest identity. github.ref is also stable for a
    # PR (refs/pull/<number>/merge). A bare SHA/run ID/fixed global mutex is
    # not sufficient because a new PR head would evade cancellation or an
    # unrelated PR could cancel another PR.
    if "github.event.pull_request.number" in value:
        return True
    return "github.ref" in value and "github.sha" not in value


for filename in HEAVY_WORKFLOWS:
    path = WORKFLOW_ROOT / filename
    text = path.read_text(encoding="utf-8")
    trigger = trigger_prefix(text)

    assert "pull_request:" in trigger, f"{filename}: missing pull_request trigger"
    assert "    paths-ignore:\n" in trigger, (
        f"{filename}: governance/checkpoint changes would still create a workflow run"
    )
    for ignored in REQUIRED_IGNORES:
        assert ignored in trigger, f"{filename}: missing trigger ignore {ignored}"

    assert has_superseded_run_cancellation(text), (
        f"{filename}: superseded same-PR runs are not cancelled"
    )
    assert has_stable_pr_concurrency_identity(text), (
        f"{filename}: pull-request concurrency identity is not stable per PR"
    )
    assert "scripts/ci/classify_changes.py" in text, (
        f"{filename}: internal fail-closed path classification was removed"
    )
    assert "actions: read" in text, (
        f"{filename}: reusable evidence lookup lost read-only Actions access"
    )
    assert "scripts/ci/heavy_evidence_reuse.py" in text, (
        f"{filename}: checkpoint successor evidence reuse resolver is missing"
    )
    assert "reuse_heavy: ${{ steps.reuse.outputs.reuse_heavy }}" in text, (
        f"{filename}: classifier does not expose reusable heavy evidence"
    )
    assert "needs.classify_changes.outputs.reuse_heavy != 'true'" in text, (
        f"{filename}: heavy job does not fail closed when reuse is unavailable"
    )

for filename in RETIRED_WORKFLOWS:
    assert not (WORKFLOW_ROOT / filename).exists(), (
        f"{filename}: retired task/diagnostic workflow was reintroduced"
    )

inventory_findings: list[str] = []
for path in sorted([*WORKFLOW_ROOT.glob("*.yml"), *WORKFLOW_ROOT.glob("*.yaml")]):
    text = path.read_text(encoding="utf-8")
    trigger = trigger_prefix(text)
    pull_request = event_block(trigger, "pull_request")
    push = event_block(trigger, "push")

    for marker in LEGACY_TOOLCHAIN_MARKERS:
        if marker in text:
            inventory_findings.append(
                f"{path.name}: builds the frozen legacy/ tree ({marker})"
            )

    for active_task_ref in sorted(set(ACTIVE_TASK_TRIGGER.findall(trigger))):
        if not (ROOT / active_task_ref).is_file():
            inventory_findings.append(
                f"{path.name}: trigger references missing active task {active_task_ref}"
            )

    for retired in RETIRED_WORKFLOWS:
        marker = f".github/workflows/{retired}"
        if marker in trigger:
            inventory_findings.append(
                f"{path.name}: trigger still references retired workflow {retired}"
            )

    if pull_request is not None:
        if (
            path.name not in GLOBAL_PULL_REQUEST_WORKFLOWS
            and not has_path_filter(pull_request)
        ):
            inventory_findings.append(
                f"{path.name}: pull_request must use paths/paths-ignore or be an "
                "explicit repository-wide control-plane workflow"
            )
        if not has_superseded_run_cancellation(text):
            inventory_findings.append(
                f"{path.name}: supersedable pull_request workflow lacks "
                "cancel-in-progress"
            )
        if not has_stable_pr_concurrency_identity(text):
            inventory_findings.append(
                f"{path.name}: pull_request concurrency group is not stable and "
                "isolated per PR"
            )

    if (
        push is not None
        and targets_main(push)
        and path.name not in GLOBAL_MAIN_PUSH_WORKFLOWS
        and not has_path_filter(push)
    ):
        inventory_findings.append(
            f"{path.name}: push to main must use paths/paths-ignore or be an "
            "explicit repository-wide control-plane workflow"
        )

if inventory_findings:
    raise AssertionError(
        "workflow trigger economy findings:\n- " + "\n- ".join(inventory_findings)
    )

agent_governance = (WORKFLOW_ROOT / "agent-governance.yml").read_text(encoding="utf-8")
assert (
    "group: agent-governance-${{ github.event.pull_request.number || github.ref }}"
    in agent_governance
)
assert has_superseded_run_cancellation(agent_governance)
assert has_stable_pr_concurrency_identity(agent_governance)

portal_heavy = (WORKFLOW_ROOT / "portal-rs-e2e.yml").read_text(encoding="utf-8")
portal_triggers = trigger_prefix(portal_heavy)
assert targets_main(event_block(portal_triggers, "pull_request"))
assert targets_main(event_block(portal_triggers, "push"))
assert "types: [opened, reopened, synchronize, ready_for_review, labeled]" in portal_triggers
scope = portal_heavy.split("\n  scope:\n", 1)[1].split("\n  rust_heavy:\n", 1)[0]
assert "!github.event.pull_request.draft" in scope
assert "contains(github.event.pull_request.labels.*.name, 'heavy-tests')" in scope
assert "(github.event.action != 'labeled' || github.event.label.name == 'heavy-tests')" in scope
assert "needs: [scope, rust_heavy, build, e2e]" in portal_heavy
for job in ("rust_heavy", "build"):
    assert f"\n  {job}:\n" in portal_heavy
    assert "needs: scope" in portal_heavy.split(f"\n  {job}:\n", 1)[1].split("\n\n", 1)[0]

portal_rust_heavy = (WORKFLOW_ROOT / "portal-rs-ci.yml").read_text(encoding="utf-8")
assert "needs: [build-tests, test, browser]" in portal_rust_heavy
assert "workflow_call:" in trigger_prefix(portal_rust_heavy)
assert "pull_request:" not in trigger_prefix(portal_rust_heavy)
assert "cargo nextest archive --workspace --locked" in portal_rust_heavy
assert "cargo test --doc --workspace --locked" in portal_rust_heavy
portal_rust_shards = portal_rust_heavy.split("\n  test:\n", 1)[1].split("\n  browser:\n", 1)[0]
assert "needs: build-tests" in portal_rust_shards
assert "shard: [1, 2, 3, 4, 5, 6, 7, 8, 9]" in portal_rust_shards
assert 'cargo nextest run --archive-file "$RUNNER_TEMP/portal-tests.tar.zst"' in portal_rust_shards
assert '--partition "hash:$SHARD/9"' in portal_rust_shards

ci = (WORKFLOW_ROOT / "ci.yml").read_text(encoding="utf-8")
ci_trigger = trigger_prefix(ci)
portal_fast = ci.split("\n  portal_rs:\n", 1)[1].split("\n  platform_gate:\n", 1)[0]
assert re.search(r"(?m)^          cargo test --locked --lib(?:\n          -p oteryn-[a-z-]+)+\n", portal_fast)
assert "--workspace" not in portal_fast
assert "PORTAL_TEST_DATABASE_URL" not in portal_fast
assert "cargo clippy --locked --all-targets -- -D warnings" in portal_fast
assert "portal-rs-ci.yml" not in portal_fast
assert (
    "group: ci-${{ github.workflow }}-${{ github.event.pull_request.number || github.sha }}"
    in ci
), "ci.yml: CI generations are not isolated by PR identity or push commit SHA"
assert "cancel-in-progress: ${{ github.event_name == 'pull_request' }}" in ci, (
    "ci.yml: main-push generations may still be cancelled by a later main push"
)
assert "group: ci-${{ github.workflow }}-${{ github.ref }}" not in ci, (
    "ci.yml: shared main ref concurrency can preempt required runtime validation"
)
assert "scripts/ci/classify_changes.py" in ci
assert "scripts/ci/classify_push_changes.py" in ci
assert (
    "ref: ${{ github.event.merge_group.head_sha || github.event.pull_request.head.sha || github.sha }}"
    in ci
), "ci.yml: classification checkout must bind the exact merge-group candidate"
assert (
    "github.event.merge_group.base_sha || github.event.pull_request.base.sha || github.event.before || ''"
    in ci
), "ci.yml: merge-group classification must use its protected base SHA"
assert (
    "github.event.merge_group.head_sha || github.event.pull_request.head.sha || github.sha"
    in ci
), "ci.yml: merge-group classification must use its synthetic head SHA"
assert event_block(ci_trigger, "merge_group").strip() == (
    "merge_group:\n"
    "    types:\n"
    "      - checks_requested"
), "ci.yml: Merge Queue must request the aggregate gate for each integration candidate"
assert (
    'if [[ "$EVENT_NAME" == "pull_request" || "$EVENT_NAME" == "merge_group" ]]; then'
    in ci
), "ci.yml: merge-group candidates must use exact diff-range classification"
assert "python tests/ci/test_push_change_routing.py" in ci
assert "python tests/ci/test_heavy_evidence_reuse.py" in ci
assert "actions: read" in ci
assert "scripts/ci/heavy_evidence_reuse.py" in ci
assert "reuse_heavy: ${{ steps.reuse.outputs.reuse_heavy }}" in ci
assert (
    "needs.classify_changes.outputs.reuse_heavy != 'true'" in ci
), "ci.yml: runtime-tests must run unless exact reusable evidence is proven"
assert "paths_json: ${{ steps.classify.outputs.paths_json }}" in ci
assert "contains(needs.classify_changes.outputs.paths_json, '.github/workflows/ci.yml')" in ci
assert "contains(needs.classify_changes.outputs.classes, 'workflow')" not in ci

coverage_job = ci.split("\n  php_coverage:\n", 1)[1].split("\n  test:\n", 1)[0]
assert "(github.event_name == 'push' || github.event_name == 'merge_group')" in coverage_job, (
    "ci.yml: PHP coverage must protect relevant Merge Queue candidates and main pushes"
)
assert "github.event_name == 'pull_request'" not in coverage_job, (
    "ci.yml: expensive PHP coverage must not run on ordinary pull requests"
)
for forbidden in ("services:", "uses:", "phpunit", "composer"):
    assert forbidden not in coverage_job, (
        f"ci.yml: retired PHP coverage job must stay a report-only stub ({forbidden})"
    )
postgres_job = ci.split("\n  platform_postgres:\n", 1)[1].split("\n  platform_postgres_not_required:\n", 1)[0]
postgres_stub = ci.split("\n  platform_postgres_not_required:\n", 1)[1].split("\n  php_coverage:\n", 1)[0]
POSTGRES_NAME = "    name: platform-postgres (${{ matrix.postgres }})\n"
POSTGRES_MATRIX = "      matrix:\n        postgres: ['17', '16']\n"
assert POSTGRES_NAME in postgres_job and POSTGRES_NAME in postgres_stub, (
    "ci.yml: both PostgreSQL jobs must report the required platform-postgres (N) check names"
)
assert POSTGRES_MATRIX in postgres_job and POSTGRES_MATRIX in postgres_stub, (
    "ci.yml: the not-required PostgreSQL job must report exactly the real job's matrix names"
)
assert (
    "    if: ${{ needs.classify_changes.result == 'success' && needs.classify_changes.outputs.ci == 'true' }}\n"
    in postgres_job
), "ci.yml: PostgreSQL suite must run for every CI-relevant change, without reuse"
assert "reuse_heavy" not in postgres_job, "ci.yml: PostgreSQL suite must not honour runtime-tests reuse"
for forbidden in ("services:", "uses:", "phpunit", "composer"):
    assert forbidden not in postgres_job, (
        f"ci.yml: retired Laravel PostgreSQL job must stay a report-only stub ({forbidden})"
    )
assert (
    "    if: ${{ needs.classify_changes.result == 'success' && needs.classify_changes.outputs.ci == 'false' }}\n"
    in postgres_stub
), "ci.yml: not-required PostgreSQL checks may report only when classification proves ci == 'false'"
assert 'test "$CI_REQUIRED" = false\n' in postgres_stub
for forbidden in ("services:", "uses:", "phpunit", "continue-on-error"):
    assert forbidden not in postgres_stub, (
        f"ci.yml: not-required PostgreSQL job must stay a report-only stub ({forbidden})"
    )
platform_gate = ci.split("\n  platform_gate:\n", 1)[1]
assert "      - platform_postgres\n" in platform_gate
assert 'test "$PLATFORM_POSTGRES_RESULT" = success -o "$PLATFORM_POSTGRES_RESULT" = skipped' in platform_gate
assert "      - php_coverage\n" in platform_gate, (
    "ci.yml: platform-gate must depend on PHP coverage"
)
assert "PHP_COVERAGE_RESULT: ${{ needs.php_coverage.result }}" in platform_gate
assert 'test "$PHP_COVERAGE_RESULT" = success -o "$PHP_COVERAGE_RESULT" = skipped' in platform_gate

storage = (
    WORKFLOW_ROOT / "github-actions-storage-hygiene.yml"
).read_text(encoding="utf-8")
storage_trigger = trigger_prefix(storage)
assert event_block(storage_trigger, "pull_request") is not None
assert event_block(storage_trigger, "pull_request_target") is not None
assert "      - closed\n" in storage_trigger
assert event_block(storage_trigger, "schedule") is not None
assert "    - cron: '23 3,15 * * *'\n" in storage_trigger
assert event_block(storage_trigger, "workflow_dispatch") is not None
assert event_block(storage_trigger, "push") is None
assert "'docs/agents/tasks/**'" not in storage_trigger
assert "'build-synology-staging-images.yml'" not in storage_trigger
assert (
    "startsWith(github.event.head_commit.message, "
    "'chore(ci): clean GitHub Actions storage safely (#980)')"
    not in storage
)
assert (
    "group: actions-storage-hygiene-${{ github.event_name }}-${{ github.event.pull_request.number || github.ref }}"
    in storage
)
assert "cancel-in-progress: ${{ github.event_name == 'pull_request' }}" in storage
assert (
    "if: ${{ github.event_name == 'pull_request_target' && github.event.action == 'closed' }}"
    in storage
)
assert "if: ${{ github.event_name == 'schedule' || github.event_name == 'workflow_dispatch' }}" in storage
assert "ref: refs/heads/main" in storage
assert "persist-credentials: false" in storage
assert "actions: write" in storage
assert "--mode closed-pr" in storage
assert "--mode '${{ steps.mode.outputs.mode }}'" in storage
assert "CLEAN_ACTIONS_STORAGE" in storage
assert "if: ${{ always() }}" in storage

runpy.run_path(
    str(ROOT / "tests" / "ci" / "test_github_actions_storage_hygiene.py"),
    run_name="__main__",
)

print("workflow trigger economy contract: PASS")

portal = ROOT / "portal-rs"
subprocess.run([sys.executable, "-B", "e2e/mutation/generate.py", "--check"], cwd=portal, check=True)
subprocess.run([sys.executable, "-B", "e2e/ledger/forms.py", "--check"], cwd=portal, check=True)
subprocess.run(
    [sys.executable, "-B", "-m", "unittest", "discover", "-s", "e2e/mutation", "-p", "test_*.py"],
    cwd=portal, check=True,
)
