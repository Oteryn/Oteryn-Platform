import json
from pathlib import Path
import sys

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts" / "ci"))
import deps_scan


@pytest.fixture
def cargo_workspace(tmp_path):
    (tmp_path / "Cargo.toml").write_text(
        """
[workspace.dependencies]
alias = { package = "actual-crate", version = "1.2" }
standalone = "2"
local = { path = "crates/local", version = "1" }

[dependencies]
root-crate = "3"
""",
        encoding="utf-8",
    )
    member = tmp_path / "crates" / "member"
    member.mkdir(parents=True)
    (member / "Cargo.toml").write_text(
        """
[dependencies]
alias = { workspace = true, features = ["extra"] }
local.workspace = true
remote = { git = "https://example.com/repo", version = "1" }
private = { registry = "private", version = "1" }

[dev-dependencies]
actual-crate = "1.3"
tester = { version = "4", default-features = false }

[build-dependencies]
builder = "5"

[target.'cfg(unix)'.dependencies]
unix-only = "6"
""",
        encoding="utf-8",
    )
    return tmp_path


def test_direct_dependencies(cargo_workspace):
    assert deps_scan.direct_dependencies(cargo_workspace) == [
        ("actual-crate", "1.2"),
        ("actual-crate", "1.3"),
        ("builder", "5"),
        ("root-crate", "3"),
        ("standalone", "2"),
        ("tester", "4"),
        ("unix-only", "6"),
    ]


@pytest.mark.parametrize(
    ("requirement", "latest", "expected"),
    [
        ("1.2", "1.2.0", "Up to date"),
        ("1.2", "1.9.3", "Semver-compatible"),
        ("1.2", "2.0.0", "Breaking"),
        ("0.2", "0.2.9", "Semver-compatible"),
        ("0.2.4", "0.3.0", "Breaking"),
        ("0.0.4", "0.0.5", "Breaking"),
        ("0.0", "0.0.5", "Semver-compatible"),
        ("^0", "0.8.0", "Semver-compatible"),
        ("~1.2.3", "1.3.0", "Breaking"),
        ("=1.2.3", "1.2.4", "Breaking"),
        ("1.2.*", "1.2.8", "Semver-compatible"),
        ("*", "2.0.0", "Semver-compatible"),
        (">=1.2, <2", "2.0.0", "Breaking"),
        (">=1.2, <2", "1.9.0", "Semver-compatible"),
        (">1.2", "1.2.9", "Breaking"),
        ("1.2.3-rc.1", "1.2.3", "Semver-compatible"),
        ("=1.2.3-rc.1", "1.2.3", "Breaking"),
        ("1", None, "No stable release"),
    ],
)
def test_classify(requirement, latest, expected):
    assert deps_scan.classify(requirement, latest) == expected


@pytest.fixture
def advisory_outputs(tmp_path):
    audit = tmp_path / "audit.json"
    audit.write_text(
        json.dumps({"vulnerabilities": {"count": 1}, "warnings": {"yanked": [{}]}}),
        encoding="utf-8",
    )
    deny = tmp_path / "deny.jsonl"
    deny.write_text(
        '{"type":"diagnostic","fields":{"code":"vulnerability"}}\n'
        '{"type":"summary","fields":{"advisories":{"errors":1,"warnings":2}}}\n',
        encoding="utf-8",
    )
    return audit, deny


def test_findings_are_reported(advisory_outputs):
    audit, deny = advisory_outputs
    assert deps_scan.audit_summary(audit, 1) == "1 vulnerabilities, 1 yanked warnings"
    assert deps_scan.deny_summary(deny, 1) == "1 errors, 2 warnings"


def test_tooling_errors_fail(advisory_outputs):
    audit, deny = advisory_outputs
    with pytest.raises(ValueError, match="cargo audit failed"):
        deps_scan.audit_summary(audit, 2)
    with deny.open("a", encoding="utf-8") as output:
        output.write('{"type":"diagnostic","fields":{"code":"index-failure"}}\n')
    with pytest.raises(ValueError, match="could not check the registry index"):
        deps_scan.deny_summary(deny, 1)
