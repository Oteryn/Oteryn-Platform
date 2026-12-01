#!/usr/bin/env python3
import os
import re
import subprocess
import tempfile
from textwrap import dedent
from pathlib import Path

workflow = Path('.github/workflows/cloudflare-oteryn-endpoints.yml').read_text(encoding='utf-8')
marker = Path('ops/triggers/cloudflare-oteryn-endpoints.md').read_text(encoding='utf-8')

required = [
    'pull_request_target:',
    'issue_comment:',
    'ops/triggers/cloudflare-oteryn-endpoints.md',
    "github.event.pull_request.head.repo.full_name == github.repository",
    "github.event.pull_request.base.ref == 'main'",
    'ref: ${{ github.event.pull_request.base.sha }}',
    'changed_files="$(git diff --name-only "$BASE_SHA" "$HEAD_SHA")"',
    '[[ "$changed_files" == "ops/triggers/cloudflare-oteryn-endpoints.md" ]]',
    'marker="$(git show "$HEAD_SHA:ops/triggers/cloudflare-oteryn-endpoints.md")"',
    "/oteryn-cloudflare-endpoints audit",
    "/oteryn-cloudflare-endpoints apply APPLY-OTERYN-CLOUDFLARE",
    'pr_json="$(gh api "repos/$GITHUB_REPOSITORY/pulls/$PR_NUMBER")"',
    "[[ \"$base_ref\" == 'main' && \"$head_repo\" == \"$GITHUB_REPOSITORY\" ]]",
    "[[ \"$changed_files\" == 'ops/triggers/cloudflare-oteryn-endpoints.md' ]]",
    "requested_mode='audit'",
    "requested_mode='apply'",
    "export CLOUDFLARE_APPLY_CONFIRMATION='APPLY-OTERYN-CLOUDFLARE'",
    "mode: apply\\nconfirmation: APPLY-OTERYN-CLOUDFLARE",
    "grep -E '^(mode|tunnel_status|tunnel_contract|www_dns|gateway_dns|legacy_gateway_dns|gate_state|edge_version|other_origin_routes|closure_match|mutation)='",
    'gh api "repos/$GITHUB_REPOSITORY/issues/$TARGET_NUMBER/comments" -f body="$body"',
    'environment: production-cloudflare',
    'permissions:\n  contents: read',
    'issues: write',
    'pull-requests: read',
]

for invariant in required:
    if invariant not in workflow:
        raise SystemExit(f'missing trusted trigger/result invariant: {invariant}')

checkout_refs = re.findall(r'^\s*uses:\s*actions/checkout@([0-9a-fA-F]{40})(?:\s+#.*)?$', workflow, re.MULTILINE)
if not checkout_refs:
    raise SystemExit('trusted operation jobs do not pin checkout to an immutable full SHA')

if marker != '# Cloudflare Oteryn endpoint trigger\n\nmode: inert\nconfirmation:\n':
    raise SystemExit('committed endpoint marker is not inert')

if workflow.count("APPLY-OTERYN-CLOUDFLARE") < 6:
    raise SystemExit('apply confirmation is not independently enforced')

for forbidden in (
    'cat "$raw_output"',
    'body="$raw_output"',
    'body="$(cat "$raw_output")"',
    'tee endpoint-result.txt <"$raw_output"',
):
    if forbidden in workflow:
        raise SystemExit(f'raw Cloudflare output could reach PR comments: {forbidden}')

if workflow.count('endpoint-result.txt') < 4:
    raise SystemExit('sanitized result file is not used by both trusted trigger paths')

def test_maintenance_close_is_blocked_without_a_cutover_producer():
    classifier = workflow.split("      - name: Enforce production dispatch boundary\n", 1)[1]
    script = dedent(classifier.split("        run: |\n", 1)[1].split("\n  guard:", 1)[0])
    with tempfile.TemporaryDirectory() as tmp:
        output = Path(tmp) / "output"
        env = {
            **os.environ,
            "GITHUB_REF": "refs/heads/main",
            "GITHUB_OUTPUT": str(output),
            "TASK_ID": "OTERYN-20261201-fixture",
            "CLOSURE_RUN_ID": "",
            "EVIDENCE_RUN_ID": "",
        }
        result = subprocess.run(
            ["bash", "-c", script],
            env={**env, "REQUESTED_MODE": "maintenance-close", "CONFIRMATION": "CLOSE-OTERYN-EDGE"},
            capture_output=True, text=True,
        )
        assert result.returncode != 0, "maintenance-close reached the production job"
        assert not output.exists(), "a rejected close emitted a dispatch mode"
        subprocess.run(
            ["bash", "-c", script],
            env={
                **env, "REQUESTED_MODE": "maintenance-open", "CONFIRMATION": "OPEN-OTERYN-EDGE",
                "CLOSURE_RUN_ID": "123", "EVIDENCE_RUN_ID": "456",
            },
            check=True,
        )
        assert output.read_text() == "mode=maintenance-open\n"


def test_comment_gate_requires_the_configured_owner_account():
    comment_gate = workflow.split("\n  comment-classify:\n", 1)[1].split("\n    permissions:", 1)[0]
    for fragment in (
        "vars.CLOUDFLARE_ENDPOINTS_OWNER_ID != ''",
        "github.actor_id == vars.CLOUDFLARE_ENDPOINTS_OWNER_ID",
        "format('{0}', github.event.comment.user.id) == vars.CLOUDFLARE_ENDPOINTS_OWNER_ID",
        "github.triggering_actor == github.actor",
    ):
        assert fragment in comment_gate, f"missing owner account constraint: {fragment}"


test_maintenance_close_is_blocked_without_a_cutover_producer()
test_comment_gate_requires_the_configured_owner_account()

print('Trusted endpoint trigger and sanitized result boundary: PASS')
