#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

VALIDATOR="$ROOT/scripts/operations/oteryn-public-edge-validation.py"
SUMMARIZER="$ROOT/scripts/operations/oteryn-public-edge-result.py"
FIXTURE="$ROOT/tests/operations/oteryn-public-edge-validation/pass-fixture.json"
WORKFLOW="$ROOT/.github/workflows/oteryn-public-edge-validation.yml"
MARKER="$ROOT/ops/triggers/oteryn-public-edge-validation.md"

python3 -m py_compile "$VALIDATOR" "$SUMMARIZER"

OTERYN_PUBLIC_EDGE_FIXTURE="$FIXTURE" \
OTERYN_PUBLIC_EDGE_OUT="$TMP/pass" \
python3 "$VALIDATOR" >/dev/null

python3 - "$TMP/pass/evidence.json" <<'PY'
import json, sys
item=json.load(open(sys.argv[1]))
assert item["verdict"] == "PASS"
assert item["failed_required_checks"] == []
assert item["acceptance"]["tls_gateway"] is True
assert item["acceptance"]["gateway_invalid_login"] is True
assert item["mutation"] == "none"
PY

python3 - "$FIXTURE" "$TMP/fail.json" <<'PY'
import json, sys
item=json.load(open(sys.argv[1]))
item["requests"]["www_browser_root"]["http_code"] = 403
item["requests"]["www_browser_root"]["body"]["contains_cloudflare_interstitial"] = True
json.dump(item, open(sys.argv[2], "w"), indent=2)
PY

OTERYN_PUBLIC_EDGE_FIXTURE="$TMP/fail.json" \
OTERYN_PUBLIC_EDGE_OUT="$TMP/fail" \
python3 "$VALIDATOR" >/dev/null

python3 - "$TMP/fail/evidence.json" <<'PY'
import json, sys
item=json.load(open(sys.argv[1]))
assert item["verdict"] == "FAIL"
assert "www_browser_public" in item["failed_required_checks"]
PY

python3 - "$VALIDATOR" <<'PY'
import importlib.util, sys
spec=importlib.util.spec_from_file_location("validator", sys.argv[1])
module=importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
headers=module.parse_headers("HTTP/2 200\r\nSet-Cookie: secret=x\r\nCache-Control: private, no-store\r\nServer: cloudflare\r\n\r\n")
assert "set-cookie" not in headers
assert headers["cache-control"] == "private, no-store"
assert module.body_signals(b"<title>Just a moment...</title>")["contains_cloudflare_interstitial"] is True
assert module.body_signals(b'{"service":"oteryn-game-gateway"}')["contains_gateway_identity"] is True
PY

cat >"$TMP/edge.json" <<'JSON'
{
  "observed_at_utc": "2026-08-01T00:00:00+00:00",
  "mutation": "none",
  "certificate_packs": {
    "active_gateway_coverage": true,
    "active_legacy_gateway_coverage": false
  },
  "ruleset_details": [
    {"oteryn_candidate_rules": [{"action": "block"}]}
  ],
  "bot_management": {"settings": {"fight_mode": true, "enable_js": true}},
  "access_applications": {"oteryn_applications": []},
  "zone_settings": {
    "browser_check": {"value": "on"},
    "security_level": {"value": "high"},
    "always_use_https": {"value": "on"},
    "security_header": {"value": {"strict_transport_security": {"max_age": 0}}}
  }
}
JSON

python3 "$SUMMARIZER" "$TMP/edge.json" "$TMP/pass/evidence.json" >"$TMP/result.txt"
grep -Fx 'gateway_certificate_active=true' "$TMP/result.txt" >/dev/null
grep -Fx 'retired_gateway_certificate_active=false' "$TMP/result.txt" >/dev/null
grep -Fx 'waf_candidate_count=1' "$TMP/result.txt" >/dev/null
grep -Fx 'public_verdict=PASS' "$TMP/result.txt" >/dev/null
grep -Fx 'public_mutation=none' "$TMP/result.txt" >/dev/null

for path in "$VALIDATOR" "$SUMMARIZER"; do
  if grep -Eq 'Authorization:|Bearer |CLOUDFLARE_API_TOKEN|Set-Cookie' "$path"; then
    echo "Unexpected credential or cookie collector in $path" >&2
    exit 1
  fi
done

python3 - "$WORKFLOW" "$MARKER" <<'PY'
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
from textwrap import dedent
workflow=Path(sys.argv[1]).read_text(encoding="utf-8")
marker=Path(sys.argv[2]).read_text(encoding="utf-8")
required=[
    "pull_request:",
    "push:",
    "branches:\n      - main",
    "ops/triggers/oteryn-public-edge-validation.md",
    "if: github.event_name == 'push'",
    "environment: production-cloudflare",
    "CLOUDFLARE_API_TOKEN: ${{ secrets.CLOUDFLARE_EDGE_AUDIT_TOKEN }}",
    "CLOUDFLARE_ACCESS_API_TOKEN: ${{ secrets.CLOUDFLARE_API_TOKEN }}",
    "ref: ${{ github.sha }}",
    "marker=\"$(cat ops/triggers/oteryn-public-edge-validation.md)\"",
    "mode: audit",
    "audit_marker=$'# Oteryn public edge validation trigger\\n\\nmode: audit'",
    "if [[ \"$marker\" == \"$audit_marker\" ]]; then",
    "[[ \"$changed_files\" == 'ops/triggers/oteryn-public-edge-validation.md' ]]",
    "An operational public edge audit PR may change only its marker.",
    "python3 scripts/operations/cloudflare-oteryn-edge-audit.py",
    "python3 scripts/operations/oteryn-public-edge-validation.py",
    "python3 scripts/operations/oteryn-public-edge-result.py",
    "issues: write",
    "ISSUE_NUMBER: '91'",
    "Only bounded status fields are published.",
    "Propagate collector execution failure",
]
for item in required:
    if item not in workflow:
        raise SystemExit(f"missing workflow invariant: {item}")
allowed_markers = {
    "# Oteryn public edge validation trigger\n\nmode: inert\n",
    "# Oteryn public edge validation trigger\n\nmode: audit\n",
}
if marker not in allowed_markers:
    raise SystemExit("committed public edge marker is not exact inert or audit")
for forbidden in (
    "cat cloudflare-edge-audit/evidence.json",
    "cat public-edge-validation/evidence.json",
    "body=\"$(cat cloudflare-edge-audit/evidence.json)\"",
    "body=\"$(cat public-edge-validation/evidence.json)\"",
):
    if forbidden in workflow:
        raise SystemExit(f"raw evidence could reach issue comment: {forbidden}")


def test_main_accepts_inert_marker_without_enabling_observation():
    main = workflow.split("      - name: Enforce exact trusted-main audit marker\n", 1)[1]
    script = dedent(main.split("        run: |\n", 1)[1].split("\n  observe:", 1)[0].split("\n      - name:", 1)[0])
    with tempfile.TemporaryDirectory() as tmp:
        marker_path = Path(tmp) / "ops/triggers/oteryn-public-edge-validation.md"
        marker_path.parent.mkdir(parents=True)
        output = Path(tmp) / "output"
        for mode in ("inert", "audit", "invalid"):
            marker_path.write_text(f"# Oteryn public edge validation trigger\n\nmode: {mode}\n")
            result = subprocess.run(
                ["bash", "-c", script], cwd=tmp,
                env={**os.environ, "GITHUB_REF": "refs/heads/main", "GITHUB_OUTPUT": str(output)},
                capture_output=True, text=True,
            )
            if mode == "invalid":
                assert result.returncode != 0 and not output.exists()
            else:
                assert result.returncode == 0, (mode, result.stderr)
                assert output.read_text() == f"mode={mode}\n"
                output.unlink()

    observe = workflow.split("\n  observe:\n", 1)[1].split("\n    steps:", 1)[0]
    assert "needs: classify" in observe
    assert "if: needs.classify.outputs.mode == 'audit'" in observe


def test_public_edge_upload_allows_only_sanitized_evidence():
    paths = re.search(r"(?m)^          path: \|\n((?: {12}\S+\n)+)", workflow)[1]
    assert paths.split() == [
        "cloudflare-edge-audit/evidence.json",
        "cloudflare-edge-audit/summary.md",
        "public-edge-validation/evidence.json",
        "public-edge-validation/summary.md",
        "public-edge-result.txt",
    ]


test_main_accepts_inert_marker_without_enabling_observation()
test_public_edge_upload_allows_only_sanitized_evidence()
PY

echo "Oteryn bounded public edge validation tests passed."
