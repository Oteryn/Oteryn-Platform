"""Resolve the two guarded callers of the localized staff confirmation router."""
import re


CONFIRMATION = "crates/identity/src/staff_confirmation_http.rs"
RBAC = "crates/admin/src/rbac/catalog.rs"


def section(source, pattern):
    matches = re.findall(pattern, source, re.S)
    if len(matches) != 1:
        raise ValueError(f"expected one source binding for {pattern!r}, found {len(matches)}")
    return matches[0]


def permission_catalog(source):
    source = source.split("impl BuiltInRole {", 1)[0]
    permissions = {
        name: direct or block
        for name, direct, block in re.findall(
            r'Self::(\w+)\s*=>\s*(?:"([^"]+)"|\{\s*"([^"]+)"\s*\})', source
        )
    }
    required = section(source, r"pub const ALL:.*?= &\[([^\]]*)\];")
    if set(re.findall(r"Self::(\w+)", required)) != permissions.keys():
        raise ValueError("Permission::ALL and as_str disagree")
    return permissions


def variants(files, expression):
    locale = re.fullmatch(r'&path\("(pl|en)"\)', expression)
    if not locale:
        raise ValueError(f"unresolved staff confirmation path {expression}")

    router = files[CONFIRMATION]
    credentials = files["crates/identity/src/credentials_http.rs"]
    admin = files["crates/admin/src/web.rs"]

    # Roles resolve through SudoReturn and the guard on the main router.
    target = section(
        router, r'fn roles\([^)]*\) -> Router \{\s*routes\(\s*pool,\s*'
        r'\|lang\| SudoReturn::(\w+)\.sudo_path\(lang\)',
    )
    navigation = files["crates/identity/src/navigation.rs"]
    roles_path = section(navigation, rf'if matches!\(self, Self::{target}\) \{{\s*return format!\("([^"]+)"\);')
    roles_builder = section(credentials, r'\broles as (\w+)')
    _, roles_guard = section(
        files["bin/oteryn-portal/src/main.rs"],
        rf'let (\w+) = credentials_http::{roles_builder}\(db\.clone\(\)\);\s*'
        r'let app = if \1\.has_routes\(\) \{\s*app\.merge\(oteryn_admin::web::configured_guard\('
        r'\s*\1,\s*db\.clone\(\),\s*oteryn_admin::rbac::Permission::(\w+)',
    )

    # Game sanction confirmation is composed by staff_host with its own all-of guard.
    path_function = section(router, r'fn game_sanctions\([^)]*\) -> Router \{\s*routes\(\s*pool,\s*(\w+),')
    support = files["crates/admin/src/support_web.rs"]
    game_path = section(support, rf'fn {path_function}\(lang: &str\) -> String \{{\s*format!\("([^"]+)"\)')
    game_builder = section(credentials, r'\bgame_sanctions as (\w+)')
    _, guard = section(
        files["bin/oteryn-portal/src/staff_host.rs"],
        rf'let (\w+) = crate::credentials_http::{game_builder}\(pool\.clone\(\)\);\s*'
        r'Ok\(\s*support\.merge\(oteryn_admin::web::(\w+)\(\s*\1,\s*pool,?\s*\)',
    )
    guard_body = section(admin, rf'pub fn {guard}\(.*?\{{(.*?)\n\}}')
    required = section(
        guard_body, r'guarded_with_authorizer\([^&]*&\[\s*'
        r'((?:Permission::\w+\s*,\s*)*Permission::\w+\s*,?)\s*\]',
    )
    game_grants = re.findall(r'Permission::(\w+)', required)

    for path in (roles_path, game_path):
        if not re.fullmatch(r'/\{lang\}/[^{}]+', path):
            raise ValueError(f"unresolved localized staff confirmation template {path}")
    lang = locale[1]
    return [
        (roles_path.format(lang=lang), ["Access", roles_guard]),
        (game_path.format(lang=lang), ["Access", *game_grants]),
    ]


def staff_guard(required, permissions):
    return {"kind": "staff", "all": [permissions[name] for name in required]}
