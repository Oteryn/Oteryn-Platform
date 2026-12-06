#!/usr/bin/env python3
"""Report registry updates for Cargo requirements and summarize advisory scans."""

import argparse
import json
import os
from pathlib import Path
import re
import time
import tomllib
from urllib.parse import quote
from urllib.request import Request, urlopen


DEPENDENCY_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")
COMPARATOR = re.compile(
    r"(>=|<=|>|<|=|~|\^)?\s*"
    r"(\d+|[xX*])(?:\.(\d+|[xX*]))?(?:\.(\d+|[xX*]))?"
    r"(-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?"
)


def read_toml(path):
    return tomllib.loads(path.read_text(encoding="utf-8"))


def direct_dependencies(root):
    """Deduplicate (registry package, requirement) across manifests and aliases."""
    workspace = read_toml(root / "Cargo.toml").get("workspace", {}).get("dependencies", {})
    tables = [workspace]
    for directory, children, files in os.walk(root):
        children[:] = [child for child in children if child not in {".git", "target"}]
        if "Cargo.toml" not in files:
            continue
        manifest = read_toml(Path(directory) / "Cargo.toml")
        for section in [manifest, *manifest.get("target", {}).values()]:
            tables.extend(section.get(key, {}) for key in DEPENDENCY_TABLES)

    dependencies = set()
    for table in tables:
        for name, spec in table.items():
            if isinstance(spec, dict) and spec.get("workspace"):
                spec = workspace[name]
            if isinstance(spec, str):
                dependencies.add((name, spec))
            elif "version" in spec and not {"path", "git", "registry"} & spec.keys():
                dependencies.add((spec.get("package", name), spec["version"]))
    return sorted(dependencies)


def stable_version(version):
    match = re.fullmatch(r"(\d+)\.(\d+)\.(\d+)(?:\+[0-9A-Za-z.-]+)?", version)
    if match is None:
        raise ValueError(f"Expected a stable version, got {version!r}")
    return tuple(map(int, match.groups()))


def compare(latest, operator, version, prerelease):
    """Check a Cargo comparator against a stable release."""
    prefix = latest[:len(version)]
    # At the same numeric version, a stable release sorts after a prerelease.
    equal = prefix == version and not prerelease
    above = prefix > version or (prefix == version and bool(prerelease))
    if operator == ">":
        return above
    if operator == ">=":
        return above or equal
    if operator == "<":
        return prefix < version
    if operator == "<=":
        return prefix < version or equal
    if operator == "=":
        return equal
    if operator == "~":
        return latest[:min(2, len(version))] == version[:2] and prefix >= version

    # Caret preserves the first nonzero component (or every specified zero).
    width = next((i + 1 for i, number in enumerate(version) if number), len(version))
    return latest[:width] == version[:width] and prefix >= version


def classify(requirement, version):
    if version is None:
        return "No stable release"
    latest = stable_version(version)
    matches = []
    anchors = []
    for part in requirement.split(","):
        match = COMPARATOR.fullmatch(part.strip())
        if match is None:
            raise ValueError(f"Unsupported Cargo version requirement {requirement!r}")
        operator, major, minor, patch, prerelease = match.groups()
        components = (major, minor, patch)
        numbers = tuple(int(component) for component in components if component and component.isdigit())
        wildcard = any(component in {"*", "x", "X"} for component in components)
        operator = operator or ("=" if wildcard else "^")
        matches.append(compare(latest, operator, numbers, prerelease))
        if operator in {"^", "~", "=", ">", ">="} and numbers and not prerelease:
            anchors.append(numbers + (0,) * (3 - len(numbers)))
    if not all(matches):
        return "Breaking"
    if anchors and latest == max(anchors):
        return "Up to date"
    return "Semver-compatible"


def fetch(url):
    request = Request(url, headers={"User-Agent": "oteryn-deps-scan"})
    with urlopen(request, timeout=15) as response:
        return response.read()


def registry_versions(names):
    next_request = 0
    for name in names:
        time.sleep(max(0, next_request - time.monotonic()))
        next_request = time.monotonic() + 1
        data = json.loads(fetch(f"https://crates.io/api/v1/crates/{quote(name, safe='')}"))
        yield name, data["crate"]["max_stable_version"]


def audit_summary(path, status):
    if status not in {0, 1}:
        raise ValueError(f"cargo audit failed with exit status {status}")
    report = json.loads(path.read_text(encoding="utf-8"))
    vulnerabilities = report["vulnerabilities"]
    findings = [f'{vulnerabilities["count"]} vulnerabilities']
    for kind, warnings in sorted((report.get("warnings") or {}).items()):
        findings.append(f"{len(warnings)} {kind} warnings")
    return ", ".join(findings)


def deny_summary(path, status):
    records = [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line]
    for record in records:
        fields = record["fields"]
        if fields.get("code") in {"index-failure", "index-cache-load-failure"}:
            raise ValueError(f'cargo deny could not check the registry index ({fields["code"]})')
    summaries = [record["fields"]["advisories"] for record in records if record["type"] == "summary"]
    if len(summaries) != 1 or status != int(summaries[0]["errors"] > 0):
        raise ValueError(f"cargo deny failed to complete the advisories check (exit status {status})")
    stats = summaries[0]
    return f'{stats["errors"]} errors, {stats["warnings"]} warnings'


def report(args):
    audit = audit_summary(args.audit, args.audit_status) if args.audit else "Skipped"
    deny = deny_summary(args.deny, args.deny_status) if args.deny else "Skipped"
    dependencies = direct_dependencies(args.root)
    names = sorted({name for name, _ in dependencies})
    versions = dict(registry_versions(names[:args.limit]))
    stable_manifest = tomllib.loads(fetch("https://static.rust-lang.org/dist/channel-rust-stable.toml").decode())
    stable = stable_manifest["pkg"]["rust"]["version"].split()[0]
    configured = read_toml(args.root / "rust-toolchain.toml")["toolchain"]["channel"]
    if configured == "stable":
        rust_status = "Tracks stable"
    else:
        pinned_version, stable_release = stable_version(configured), stable_version(stable)
        if pinned_version < stable_release:
            rust_status = "Update available"
        elif pinned_version > stable_release:
            rust_status = "Ahead of stable"
        else:
            rust_status = "Up to date"

    lines = [
        "## Rust toolchain", "",
        "| Configured | Current stable | Status |",
        "| --- | --- | --- |",
        f"| `{configured}` | `{stable}` | {rust_status} |",
        "", "## Crates.io requirements", "",
        f"Checked {len(versions)} of {len(names)} direct registry crates.",
        "Compatibility is based on manifest requirements. Advisory scans use the resolved dependency graph.",
        "", "| Crate | Requirement | Latest stable | Status |",
        "| --- | --- | --- | --- |",
    ]
    for name, requirement in dependencies:
        if name in versions:
            latest = versions[name]
            status = classify(requirement, latest)
            lines.append(f"| `{name}` | `{requirement}` | {latest or '—'} | {status} |")
    lines.extend(["", "## Advisory checks", "", f"- `cargo audit` — {audit}",
                  f"- `cargo deny check advisories` — {deny}"])
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path("portal-rs"))
    parser.add_argument("--limit", type=int, help="Maximum number of registry crates to query")
    for tool in ("audit", "deny"):
        parser.add_argument(f"--{tool}", type=Path, help="Captured JSON output")
        parser.add_argument(f"--{tool}-status", type=int, default=0)
    args = parser.parse_args()
    if args.limit is not None and args.limit < 0:
        parser.error("--limit must be nonnegative")
    print(report(args))


if __name__ == "__main__":
    main()
