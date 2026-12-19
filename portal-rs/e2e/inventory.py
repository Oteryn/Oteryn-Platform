"""Source inventory; locale/prefix aliases share one matrix row."""
import argparse
from pathlib import Path
import json
import re
import sys

from mutation.generate import (
    CONSTANT, DISCOVERY_STAFF, SUPPORT_PANEL, discovery_paths, registrations, section, support_bases,
)

ROOT = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
mode = parser.add_mutually_exclusive_group()
mode.add_argument('--check', action='store_true', help='fail if the inventory artifacts need regeneration')
mode.add_argument('--player-matrix', action='store_true', help='print the player matrix source inventory')
args = parser.parse_args()

def canonical(path):
    path = path.replace('{{', '{').replace('}}', '}')
    path = re.sub(r'^/(pl|en)(?=/|$)', '/{lang}', path)
    return path.replace('{locale}', '{lang}').replace('{language}', '{lang}').replace('{prefix}', '/{lang}')

METHODS = r'get|post|put|delete|patch'
RUST_DELIMITERS = re.compile(r'"(?:\\.|[^"\\])*"|//[^\n]*|/\*.*?\*/|[(){}\[\];]', re.S)


# Ignore delimiters inside Rust literals and comments when locating module bodies.
RUST_TRIVIA = re.compile(
    r'r(?P<hashes>\#*)"(?s:.*?)"(?P=hashes)|"(?:\\.|[^"\\])*"|'
    r"'(?:\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|.)|[^'\\\n])'|"
    r'//[^\n]*|/\*(?s:.*?)\*/'
)
TEST_MODULE = re.compile(
    r'(?:#\[[^\]]*\]\s*)*#\[\s*cfg\s*\(\s*test\s*\)\s*\]'
    r'(?:\s*#\[[^\]]*\])*\s*'
    r'(?:pub(?:\([^)]*\))?\s+)?mod\s+(?P<name>\w+)\s*(?P<end>[{;])'
)


def blank_source(match):
    return re.sub(r'[^\n]', ' ', match[0])


def without_test_modules(file, source):
    """Return line-preserving production source and test module file candidates."""
    code = RUST_TRIVIA.sub(blank_source, source)
    if re.search(r'\A\s*\#!\[\s*cfg\s*\(\s*test\s*\)\s*\]', code):
        return re.sub(r'[^\n]', ' ', source), set()

    parts = []
    test_files = set()
    cursor = 0
    for module in TEST_MODULE.finditer(code):
        if module.start() < cursor:
            continue
        end = module.end()
        if module['end'] == '{':
            depth = 1
            for brace in re.compile(r'[{}]').finditer(code, end):
                depth += 1 if brace[0] == '{' else -1
                if depth == 0:
                    end = brace.end()
                    break
        else:
            explicit = re.search(
                r'#\[\s*path\s*=\s*"([^"]+)"\s*\]', source[module.start():end],
            )
            if explicit:
                test_files.add((file.parent / explicit[1]).resolve())
            else:
                directory = file.parent if file.name in {'lib.rs', 'main.rs', 'mod.rs'} else file.with_suffix('')
                test_files.update((directory / name).resolve()
                                  for name in (module['name'] + '.rs', module['name'] + '/mod.rs'))
        parts.extend((source[cursor:module.start()], re.sub(r'[^\n]', ' ', source[module.start():end])))
        cursor = end
    parts.append(source[cursor:])
    return ''.join(parts), test_files


def binding_expression(source, name, before):
    declarations = list(re.finditer(rf'\blet\s+(?:mut\s+)?{name}\s*=\s*', source[:before]))
    for declaration in reversed(declarations):
        depth = 0
        end = None
        for token in RUST_DELIMITERS.finditer(source, declaration.end(), before):
            if token[0] in ('(', '{', '['):
                depth += 1
            elif token[0] in (')', '}', ']'):
                depth -= 1
            elif token[0] == ';' and depth == 0:
                end = token.start()
                break
        if end is None:
            continue
        # A later registration may be nested in a loop or conditional, but
        # cannot use a binding from a block that has already ended.
        scope = 0
        for token in RUST_DELIMITERS.finditer(source, end + 1, before):
            if token[0] == '{':
                scope += 1
            elif token[0] == '}':
                scope -= 1
                if scope < 0:
                    break
        if scope >= 0:
            return declaration.start(), source[declaration.end():end]
    return None


def router_methods(source, expression, before):
    methods = {method.upper() for method in re.findall(
        rf'\b({METHODS})(?:::[^\(]*?)?\(', expression,
    )}
    methods.update(re.findall(rf'\bMethodFilter::({METHODS.upper()})\b', expression))
    receiver = re.match(r'^\s*([a-zA-Z_]\w*)\s*(?=\.\w+\(|,?\s*$)', expression)
    if receiver and receiver[1] not in {'if', 'match'}:
        binding = binding_expression(source, receiver[1], before)
        if binding:
            offset, initializer = binding
            methods.update(router_methods(source, initializer, offset))
        else:
            # A MethodRouter supplied by the caller can extend its inherited
            # methods. Keep the inventory's GET fallback for that base.
            methods.add('GET')
    return sorted(methods or {'GET'})


sources = {}
test_files = set()
for file in sorted((ROOT / 'crates').rglob('*.rs')):
    if 'tests' in file.parts or file.name == 'tests.rs' or re.search(r'(?:_tests?|_test_db)\.rs$', file.name):
        continue
    source, test_modules = without_test_modules(file, file.read_text())
    sources[file] = source
    test_files.update(test_modules)

# A source file can also be included by a production #[path] declaration
# (for example, the binary's browser adapters).
production_paths = set()
for file in [*sources, *(ROOT / 'bin').rglob('*.rs')]:
    source = sources[file] if file in sources else without_test_modules(file, file.read_text())[0]
    if file.resolve() in test_files:
        continue
    for path in re.findall(r'#\[\s*path\s*=\s*"([^"]+)"\s*\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*;', source):
        production_paths.add((file.parent / path).resolve())
test_files.difference_update(production_paths)

rows = {}
for file, source in sources.items():
    if file.resolve() in test_files:
        continue
    source_path = file.relative_to(ROOT).as_posix()
    crate = file.relative_to(ROOT).parts[1]
    if crate in {'gateway', 'internal-api'} or str(file.relative_to(ROOT)) in {'crates/admin/src/control/http.rs', 'crates/gameauth/src/health.rs', 'crates/store/src/purchase_http.rs', 'crates/store/src/delivery_http.rs', 'crates/gameauth/src/runtime.rs', 'crates/support/src/sanctions/enforcement.rs'}:
        continue
    flag_source = source
    related_files = [file.parent/'config.rs', file.parent/'mod.rs', file.parent.parent/(file.parent.name+'.rs')]
    if file.relative_to(ROOT) == Path('crates/identity/src/export_http.rs'):
        # The export adapter receives the flag through ExportConfig in its companion.
        related_files.append(file.with_name('export.rs'))
    for related in related_files:
        if related.is_file() and related != file and related.resolve() not in test_files:
            flag_source += related.read_text()
    flags = sorted(set(re.findall(r'"((?:OTERYN|PORTAL|PANEL)_[A-Z_]+(?:ENABLED|READ|MFA|LOGIN|PASSKEYS|TICKETS|CONSOLE|PANEL|CREDENTIALS|SESSIONS|RECOVERY_KEYS|EMAIL_CHANGE|PASSWORD_RESET|PAYMENTS|PRESENT|INGEST))"', flag_source)))
    localized_paths = dict(CONSTANT.findall(source))
    # The enforcement console is mounted only with a configured Game enforcement profile.
    if source_path == 'crates/admin/src/console/enforcement/mod.rs':
        flags = sorted(set(flags + ['PORTAL_GAME_ENFORCEMENT_ENABLED']))
    if source_path == SUPPORT_PANEL:
        bases = support_bases(source)
        ticket_flag = section(source, r'Area::Tickets => Some\("([^"]+)"\)')
        for position, expression, handler in registrations(source):
            if expression == "base(area)":
                selected = {"Tickets"} if "ticket_queue" in handler else bases.keys() - {"Tickets"}
                paths = [path for area, path in bases.items() if area in selected]
            elif expression == '&format!("{}/{{id}}", base(area))':
                paths = [path + "/{id}" for path in bases.values()]
            elif expression in localized_paths:
                paths = [localized_paths[expression]]
            else:
                paths = [json.loads(expression)]
            methods = ["GET", "POST"] if ".post(" in handler else ["GET"]
            for path in paths:
                rows[crate, path] = dict(
                    route=path, crate=crate, methods=methods,
                    flags=[ticket_flag] if path in {bases["Tickets"], bases["Tickets"] + "/{id}"} else [],
                    sources=[f"{source_path}:{source.count(chr(10), 0, position) + 1}"],
                )
        continue
    matches = list(re.finditer(r'\.route\(\s*(?:(?:&format!\()?"([^"\n]+)"|([A-Z][A-Z0-9_]*)\s*,)', source))
    # Routes whose path variable comes from a literal array in the same router.
    if re.search(r'\.route\(\s*(?:path|&format!\("\{path\}/data")', source):
        explicit_literals = {m.start(1) for m in matches}
        for m in re.finditer(r'"(/(?:admin|console)[^"\s]*)"', source):
            # The array contains literal paths, not Rust format templates.
            if '{' not in m[1] and m.start(1) not in explicit_literals and source[max(0,m.start()-250):m.start()].find('href=') < 0:
                matches.append(m)
    route_arguments = {offset: (expression, handler) for offset, expression, handler in registrations(source)}
    for m in matches:
        path = m[1] or localized_paths.get(m[2], '')
        if not path.startswith(('/', '{prefix}')) or path.startswith('/internal/'):
            continue
        expression, handler = route_arguments.get(m.start(), ('', ''))
        declared_path = path
        if expression.startswith('&format!('):
            # Rust format strings can capture path constants beside the locale prefix.
            declared_path = re.sub(
                r'(?<!\{)\{([A-Z][A-Z0-9_]*)\}(?!\})',
                lambda token: localized_paths.get(token[1], token[0]), path,
            )
        path = canonical(declared_path)
        if crate == 'gameauth' and path == '/health':
            continue
        if path in {'/{lang}/{path}', '/{lang}/{route}'}:
            continue
        methods = router_methods(source, handler, m.start())
        patterns = [declared_path]
        if declared_path.startswith('/{prefix}') and (fold := re.search(
            r'(\w+)\.iter\(\)\.fold\([^,]+,\s*\|(\w+),\s*prefix\|\s*\{\s*\2\s*$', source[:m.start()],
        )):
            prefixes = re.search(rf'\bconst {fold[1]}\s*:\s*&\[&str\]\s*=\s*&\[([^\]]+)\]', source)
            if prefixes:
                patterns = [declared_path.replace('{prefix}', prefix)
                            for prefix in re.findall(r'"([^"]+)"', prefixes[1])]
        elif source_path == DISCOVERY_STAFF:
            patterns = discovery_paths(source)
        elif file.name == 'web.rs' and file.parent.name == 'families' and path.endswith('/{}'):
            patterns = [declared_path.removesuffix('{}') + family
                        for family in ('achievements', 'equipment', 'outfit')]
        for pattern in patterns:
            path = canonical(pattern)
            row = rows.setdefault((crate, path), dict(route=path, crate=crate, flags=flags, methods=[], sources=[]))
            row['methods'] = sorted(set(row['methods'] + methods))
            row['sources'].append(f'{file.relative_to(ROOT)}:{source[:m.start()].count(chr(10))+1}')
            if '{prefix}' in pattern and 'for prefix in ["",' in source:
                alias = canonical(pattern.replace('{prefix}', ''))
                rows.setdefault((crate,alias),dict(route=alias,crate=crate,flags=flags,methods=methods,sources=[f'{file.relative_to(ROOT)}:prefix alias']))

# Literal-array routers and a nested admin control surface.
extra = {
 'content': ['/{lang}/rules', '/{lang}/server-information', '/{lang}/legal/terms', '/{lang}/legal/privacy', '/{lang}/legal/cookies', '/{lang}/support/report-a-bug', '/{lang}/help', '/{lang}/support'],
 'gameauth': ['/api/v1/game-auth/device-sessions', '/api/v1/game-auth/device-sessions/native-characters', '/api/v1/game-auth/device-sessions/tickets', '/api/v1/game-auth/device-sessions/revoke', '/api/v1/game-auth/device-sessions/{*rest}'],
 'admin': ['/admin/analytics', '/admin/analytics/creatures', '/admin/analytics/activity', '/admin/analytics/levels', '/admin/analytics/health', '/admin/analytics/economy'],
}
for crate, paths in extra.items():
    for path in paths:
        rows.setdefault((crate,path),dict(route=path,crate=crate,flags=[],methods=['GET'],sources=['literal-array router']))
        if path.startswith('/admin/analytics'):
            rows.setdefault((crate,path+'/data'),dict(route=path+'/data',crate=crate,flags=['OTERYN_ADMIN_ANALYTICS_PRESENT'],methods=['GET'],sources=['crates/admin/src/analytics/web.rs']))
def navigation_entries(source):
    literal = r'"([^"\n]+)"'
    for call in re.finditer(r'registry\.section\((.*?)\);', source, re.S):
        args = call[1]
        tail = re.search(r'Group::(\w+),\s*(true|false),?\s*$', args)
        group, footer = tail.groups()
        footer = footer == 'true'
        if re.fullmatch(r'enabled, section, label, path', args[:tail.start()].strip().rstrip(',')):
            # Use the registration's literal tuple array. A conditional label
            # uses the else arm for the default registry (no pending closure).
            loop = re.search(
                r'for \(enabled, section, label, path\) in \[(.*?)\]\s*\{\s*$',
                source[:call.start()], re.S,
            )
            label = rf'(?:{literal}|if [^{{]+\{{[^{{}}]+\}}\s*else\s*\{{\s*{literal}\s*\}})'
            entries = re.finditer(
                rf'{literal}\s*,\s*{label}\s*,\s*{literal}\s*,?\s*\),', loop[1],
            )
            for section, plain, default, path in (entry.groups() for entry in entries):
                yield section, plain or default, path, group, footer
            continue

        if re.search(r',\s*path,\s*$', args[:tail.start()]):
            # An optional path comes from the same helper as the registry.
            binding = re.search(r'if let Some\(path\) = (\w+)\(\) \{\s*$', source[:call.start()])
            helper = re.search(rf'fn {binding[1]}\(\)[^{{]*\{{([^}}]+)\}}', source)
            path = re.search(rf'\.then_some\({literal}\)', helper[1])[1]
            section, label = re.findall(literal, args)[-2:]
        else:
            section, label, path = re.findall(literal, args)[-3:]
        yield section, label, path, group, footer


sections = []
for file in sorted((ROOT / 'crates').glob('*/src/navigation.rs')):
    for section, label, path, group, footer in navigation_entries(file.read_text()):
        sections.append(dict(section=section, label=label, path=canonical(path),
                             crate=file.parts[-3], group=group, footer=footer,
                             source=str(file.relative_to(ROOT))))
order = re.findall(r'oteryn_(\w+)::navigation::register', (ROOT/'bin/oteryn-portal/src/main.rs').read_text())
sections.sort(key=lambda row: order.index(row['crate']) if row['crate'] in order else len(order))
for row in rows.values():
    if row['crate']=='gameauth' and 'device-sessions' in row['route'] or row['route']=='/__test/payments/webhook':
        row['methods']=['POST']
for row in rows.values():
    if re.search(r'/(admin|console)(/|$)', row['route']):
        row['flags']=sorted(set(row['flags']+['OTERYN_ADMIN_PANEL']))
    if '/admin/analytics' in row['route']:
        row['flags']=sorted(set(row['flags']+['OTERYN_ADMIN_ANALYTICS_PRESENT']))
    if row['route'] in ('/admin/entitlements','/{lang}/shop/entitlements'):
        row['flags']=sorted(set(row['flags']+['PRODUCTS_ENTITLEMENTS_GENERIC_LEDGER_ENABLED']))
    if row['crate']=='identity':
        if row['route']=='/{lang}/account/profile':
            row['flags']=sorted(set(row['flags']+['OTERYN_ACCOUNT_LOGIN']))
        if row['route'].endswith('/mfa/native-devices'):
            row['flags']=sorted(set(row['flags']+['OTERYN_PANEL_NATIVE_DEVICES_ENABLED']))
        if row['route']=='/{lang}/admin/moderation/enforcement/confirm':
            row['flags']=sorted(set(row['flags']+['PORTAL_GAME_ENFORCEMENT_ENABLED']))
for row in rows.values():
    if row['crate']=='bazaar' and row['route'].startswith('/{lang}/bazaar/stats'):
        row['flags']=['OTERYN_BAZAAR_ENABLED']
    if row['crate']=='bazaar' and row['route']=='/{lang}/bazaar/items/{id}/{action}':
        row['notApplicable']='Compatibility item action adapter is not mounted when the qualified Bazaar runtime is selected; current actions use account/bazaar listing bids and control endpoints (bazaar.spec.mjs). The absence is asserted as 404.'
result=dict(routes=list(rows.values()),sections=sections)
if args.player_matrix:
    # These module registrations feed the shared player and related staff views.
    sources = {
        'crates/atlas/src/bestiary/web.rs', 'crates/atlas/src/spawns.rs', 'crates/atlas/src/web.rs',
        'crates/bazaar/src/moderation_web.rs', 'crates/playerdata/src/dashboard/web.rs',
        'crates/playerdata/src/hunts_web.rs', 'crates/playerdata/src/items/web.rs',
        'crates/playerdata/src/places/http.rs', 'crates/playerdata/src/progress/web.rs',
        'crates/playerdata/src/reminders/push.rs', 'crates/playerdata/src/reports/http.rs',
        'crates/wiki/src/places/mod.rs', 'crates/wiki/src/web.rs', 'crates/world/src/admin.rs',
    }
    print(json.dumps(dict(
        routes=[row for row in rows.values()
                if any(source.rsplit(':', 1)[0] in sources for source in row['sources'])],
        sections=[row for row in sections if row['crate'] in {'atlas', 'playerdata', 'wiki'}],
    )))
    sys.exit()

lines=['# Portal coverage inventory','','Source scan: `python3 e2e/inventory.py`. `{lang}` expands to pl and en in all four projects. Unprefixed aliases are retained separately. Source locations identify the owning router; route methods are retained in inventory.json. This inventory is provisional until the executed matrix is reconciled.','','| Route | Module crate | Enabling flags | Actor | Spec + case | Result |','| --- | --- | --- | --- | --- | --- |']
for row in result['routes']:
    actor='staff' if re.search(r'/(admin|console)(/|$)',row['route']) else 'owner' if re.search(r'/(account|panel|support/(?:appeals|tickets|reports))(/|$)',row['route']) else 'anonymous/player'
    lines.append(f"| `{row['route']}` | {row['crate']} | {', '.join(row['flags']) or 'always mounted'} | {actor} | pending | NOT_RUN |")
lines+=['','## Registry sections','','| Section | Route | Group | Module | Footer | Result |','| --- | --- | --- | --- | --- | --- |']
for row in sections:
    lines.append(f"| {row['section']} | `{row['path']}` | {row['group']} | {row['crate']} | {row['footer']} | NOT_RUN |")
outputs = {
    'inventory.json': json.dumps(result, indent=2) + '\n',
    'COVERAGE.md': '\n'.join(lines) + '\n',
}
stale = []
for name, content in outputs.items():
    path = ROOT / 'e2e' / name
    data = content.encode('utf-8')
    if args.check:
        if not path.is_file() or path.read_bytes() != data:
            stale.append(name)
    else:
        path.write_bytes(data)
if stale:
    parser.exit(1, f"Regenerate {', '.join(stale)} with python3 -B inventory.py in portal-rs/e2e.\n")
print(f"{len(rows)} route rows; {len(sections)} registry sections")
