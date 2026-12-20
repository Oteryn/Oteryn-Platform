"""Resolve the permission guards for the staff confirmation routes."""
import re

CONFIRMATION = "crates/identity/src/staff_confirmation_http.rs"
RBAC = "crates/admin/src/rbac/catalog.rs"
ROLES = "/admin/roles/confirm"
ENFORCEMENT = "/admin/moderation/enforcement/confirm"
SANCTIONS = "/admin/console/sanctions/confirm"


def section(source, pattern):
    matches = re.findall(pattern, source, re.S)
    if len(matches) != 1:
        raise ValueError(f"expected one source binding for {pattern!r}, found {len(matches)}")
    return matches[0]


def permission_catalog(source):
    permission_source = source.split("impl BuiltInRole {", 1)[0]
    permissions = {
        name: direct or block
        for name, direct, block in re.findall(
            r'Self::(\w+)\s*=>\s*(?:"([^"]+)"|\{\s*"([^"]+)"\s*\})', permission_source
        )
    }
    required = section(permission_source, r"pub const ALL:.*?= &\[([^\]]*)\];")
    if set(re.findall(r"Self::(\w+)", required)) != permissions.keys():
        raise ValueError("Permission::ALL and as_str disagree")
    return permissions


def guard(files, path, permissions):
    if path == ROLES:
        composition = files["bin/oteryn-portal/src/main.rs"]
        grants = [section(
            composition,
            r"configured_guard\(\s*staff_confirmation,\s*db\.clone\(\),"
            r"\s*oteryn_admin::rbac::Permission::(\w+)",
        )]
    elif path == ENFORCEMENT:
        panel = files["crates/admin/src/web.rs"]
        policy = section(
            panel,
            r"const GAME_ENFORCEMENT_CONFIRMATION_PERMISSIONS:.*?= &\[([^\]]*)\]",
        )
        grants = re.findall(r"Permission::(\w+)", policy)
    elif path == SANCTIONS:
        grants = [section(
            files[CONFIRMATION],
            r"SANCTION_CONFIRMATION_PATH,.*?oteryn_admin::rbac::Permission::(\w+)",
        )]
    else:
        raise ValueError(f"unresolved staff confirmation route {path!r}")
    return {"kind": "staff", "all": [permissions[name] for name in ["Access", *grants]]}
