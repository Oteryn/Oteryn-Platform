"""Source inventory; locale/prefix aliases share one matrix row."""
from pathlib import Path
import json
import re
import sys

ROOT = Path(__file__).resolve().parents[1]

def canonical(path):
    path = path.replace('{{', '{').replace('}}', '}')
    path = re.sub(r'^/(pl|en)(?=/|$)', '/{lang}', path)
    return path.replace('{locale}', '{lang}').replace('{language}', '{lang}').replace('{prefix}', '/{lang}')

rows = {}
for file in sorted((ROOT / 'crates').rglob('*.rs')):
    if 'tests' in file.parts or file.name == 'tests.rs' or re.search(r'(?:_tests?|_test_db)\.rs$', file.name):
        continue
    # Top-level test modules can precede production adapters in the same file.
    source = re.sub(
        r'^#\[cfg\(test\)\]\n(?:#\[[^\]\n]*\]\n)*mod \w+\s*\{.*?^\}',
        lambda match: re.sub(r'[^\n]', ' ', match[0]),
        file.read_text(), flags=re.M | re.S,
    )
    crate = file.relative_to(ROOT).parts[1]
    if crate in {'gateway', 'internal-api'} or str(file.relative_to(ROOT)) in {'crates/admin/src/control/http.rs', 'crates/gameauth/src/health.rs', 'crates/store/src/purchase_http.rs', 'crates/store/src/delivery_http.rs', 'crates/gameauth/src/runtime.rs', 'crates/support/src/sanctions/enforcement.rs'}:
        continue
    flag_source = source
    related_files = [file.parent/'config.rs', file.parent/'mod.rs', file.parent.parent/(file.parent.name+'.rs')]
    if file.relative_to(ROOT) == Path('crates/identity/src/export_http.rs'):
        # The export adapter receives the flag through ExportConfig in its companion.
        related_files.append(file.with_name('export.rs'))
    for related in related_files:
        if related.is_file() and related != file:
            flag_source += related.read_text()
    flags = sorted(set(re.findall(r'"((?:OTERYN|PORTAL|PANEL)_[A-Z_]+(?:ENABLED|READ|MFA|LOGIN|PASSKEYS|TICKETS|CONSOLE|PANEL|CREDENTIALS|SESSIONS|RECOVERY_KEYS|EMAIL_CHANGE|PASSWORD_RESET|PAYMENTS|PRESENT|INGEST))"', flag_source)))
    constants = dict(re.findall(r'const (\w+): &str = "(/[^"\n]*)";', source))
    matches = list(re.finditer(
        r'\.route\(\s*(?:&format!\()?"([^"\n]+)"|\.route\(\s*(?P<constant>[A-Z][A-Z_]+)\s*,',
        source,
    ))
    # Admin analytics and console access mount arrays of literal paths.
    if re.search(r'\.route\(\s*path\s*,', source):
        for loop in re.finditer(r'for (?:path|\(path,[^)]+\)) in \[(.*?)\] \{', source, re.S):
            matches.extend(re.compile(r'"(/(?:admin|console)[^"\s]*)"').finditer(source, loop.start(1), loop.end(1)))
    for m in matches:
        literal = m[1] or constants.get(m.groupdict().get('constant'))
        if literal is None:
            continue
        for constant, value in constants.items():
            literal = literal.replace('{' + constant + '}', value)
        path = literal
        if not path.startswith(('/', '{prefix}')) or path.startswith('/internal/'):
            continue
        path = canonical(path)
        if crate == 'gameauth' and path == '/health':
            continue
        if path in {'/{lang}/{path}', '/{lang}/{route}'}:
            continue
        tail = ''
        if source[m.start():].startswith('.route('):
            opening = source.index('(', m.start())
            depth, quoted, escaped = 0, False, False
            for end in range(opening, len(source)):
                char = source[end]
                if quoted:
                    if escaped:
                        escaped = False
                    elif char == '\\':
                        escaped = True
                    elif char == '"':
                        quoted = False
                elif char == '"':
                    quoted = True
                elif char == '(':
                    depth += 1
                elif char == ')':
                    depth -= 1
                    if depth == 0:
                        tail = source[m.end():end]
                        break
        methods = sorted(set(x.upper() for x in re.findall(r'\b(get|post|put|delete|patch)(?:::\s*<[^>]+>)?\(', tail))) or ['GET']
        # Positional format substitutions in these two loops are literal
        # route segments returned by the corresponding enum match.
        variants = {
            '/{lang}/account/characters/{name}/{}': ('achievements', 'equipment', 'outfit'),
            '/admin/discovery/{}/{id}': ('pages', 'news', 'events', 'announcements'),
        }
        for segment in variants.get(path, ('',)):
            resolved = path.replace('{}', segment)
            key = (crate, resolved)
            row = rows.setdefault(key, dict(route=resolved, crate=crate, flags=flags, methods=[], sources=[]))
            row['methods'] = sorted(set(row['methods'] + methods))
            row['sources'].append(f'{file.relative_to(ROOT)}:{source[:m.start()].count(chr(10))+1}')
            if '{prefix}' in literal and 'for prefix in ["",' in source:
                alias = resolved.removeprefix('/{lang}')
                rows.setdefault((crate, alias), dict(
                    route=alias, crate=crate, flags=flags, methods=methods,
                    sources=[f'{file.relative_to(ROOT)}:prefix alias'],
                ))

# Literal-array routers and a nested admin control surface.
extra = {
 'content': ['/{lang}/rules', '/{lang}/server-information', '/{lang}/legal/terms', '/{lang}/legal/privacy', '/{lang}/legal/cookies', '/{lang}/support/report-a-bug', '/{lang}/help', '/{lang}/support'],
 'gameauth': ['/api/v1/game-auth/device-sessions', '/api/v1/game-auth/device-sessions/native-characters', '/api/v1/game-auth/device-sessions/tickets', '/api/v1/game-auth/device-sessions/revoke', '/api/v1/game-auth/device-sessions/{*rest}'],
 'admin': ['/admin/moderation/reports', '/admin/moderation/reports/{id}', '/admin/moderation/enforcement', '/admin/moderation/enforcement/{id}', '/admin/analytics', '/admin/analytics/creatures', '/admin/analytics/activity', '/admin/analytics/levels', '/admin/analytics/health', '/admin/analytics/economy'],
}
for crate, paths in extra.items():
    if not (ROOT / 'crates' / crate).is_dir():
        continue
    for path in paths:
        rows.setdefault((crate,path),dict(route=path,crate=crate,flags=[],methods=['GET'],sources=['literal-array router']))
        if path.startswith('/admin/analytics'):
            rows.setdefault((crate,path+'/data'),dict(route=path+'/data',crate=crate,flags=['OTERYN_ADMIN_ANALYTICS_PRESENT'],methods=['GET'],sources=['crates/admin/src/analytics/web.rs']))
def split_arguments(expression):
    """Split the Rust tuples/calls used here, preserving nested expressions."""
    arguments, start, depth = [], 0, 0
    tokens = r'"(?:[^"\\]|\\.)*"|[()\[\]{},]'
    for token in re.finditer(tokens, expression):
        if token[0] in ('(', '[', '{'):
            depth += 1
        elif token[0] in (')', ']', '}'):
            depth -= 1
        elif token[0] == ',' and depth == 0:
            arguments.append(expression[start:token.start()].strip())
            start = token.end()
    if expression[start:].strip():
        arguments.append(expression[start:].strip())
    return arguments


sections = []
for file in sorted((ROOT/'crates').glob('*/src/navigation.rs')):
    source = file.read_text().split('#[cfg(test)]', 1)[0]
    for match in re.finditer(r'registry\.section\((.*?)\);', source, re.S):
        location = f'{file.relative_to(ROOT)}:{source[:match.start()].count(chr(10)) + 1}'
        _, section, label, path, group, footer = split_arguments(match[1])
        registrations = [(section, label, path)]
        if (section, label, path) == ('section', 'label', 'path'):
            loop = re.search(
                r'for \(enabled, section, label, path\) in \[(.*?)\]\s*\{\s*$',
                source[:match.start()], re.S,
            )
            if not loop:
                raise ValueError(f'{location}: cannot resolve registry section loop')
            registrations = [split_arguments(row[1:-1])[1:] for row in split_arguments(loop[1])]
        elif path == 'path':
            binding = re.search(r'if let Some\(path\) = (\w+)\(\) \{\s*$', source[:match.start()])
            value = binding and re.search(
                rf'fn {binding[1]}\(\)[^{{]+\{{[^}}]*?\.then_some\(("[^"]+")\)',
                source,
            )
            if not value:
                raise ValueError(f'{location}: cannot resolve registered path')
            registrations = [(section, label, value[1])]
        for section, label, path in registrations:
            # The startup registry uses the false pending_closure branch.
            closure_label = re.fullmatch(
                r'if pending_closure \{\s*"[^"]+"\s*\} else \{\s*("[^"]+")\s*\}',
                label, re.S,
            )
            sections.append(dict(
                section=json.loads(section),
                label=json.loads(closure_label[1] if closure_label else label),
                path=canonical(json.loads(path)),
                crate=file.parts[-3],
                group=re.fullmatch(r'Group::(\w+)', group)[1],
                footer={'true': True, 'false': False}[footer],
                source=location,
            ))
order = re.findall(r'oteryn_(\w+)::navigation::register', (ROOT/'bin/oteryn-portal/src/main.rs').read_text())
sections.sort(key=lambda row: order.index(row['crate']) if row['crate'] in order else len(order))
for row in rows.values():
    if row['crate']=='gameauth' and 'device-sessions' in row['route'] or row['route']=='/__test/payments/webhook':
        row['methods']=['POST']
for row in rows.values():
    if re.search(r'/(admin|console)(/|$)', row['route']):
        row['flags']=sorted(set(row['flags']+['OTERYN_ADMIN_PANEL']))
    if row['route'] == '/admin/console/players' and row['crate'] == 'admin':
        row['methods'] = ['GET', 'POST']
    if '/admin/analytics' in row['route']:
        row['flags']=sorted(set(row['flags']+['OTERYN_ADMIN_ANALYTICS_PRESENT']))
for row in rows.values():
    if row['crate']=='bazaar' and row['route']=='/{lang}/bazaar/items/{id}/{action}':
        row['notApplicable']='Compatibility item action adapter is not mounted when the qualified Bazaar runtime is selected; current actions use account/bazaar listing bids and control endpoints (bazaar.spec.mjs). The absence is asserted as 404.'
result=dict(routes=list(rows.values()),sections=sections)
if sys.argv[1:] == ['--json']:
    print(json.dumps(result, indent=2))
    raise SystemExit

(ROOT/'e2e/inventory.json').write_text(json.dumps(result,indent=2)+'\n')
lines=['# Portal coverage inventory','','Source scan: `python3 e2e/inventory.py`. `{lang}` expands to pl and en in all four projects. Unprefixed aliases are retained separately. Source locations identify the owning router; route methods are retained in inventory.json. This inventory is provisional until the executed matrix is reconciled.','','| Route | Module crate | Enabling flags | Actor | Spec + case | Result |','| --- | --- | --- | --- | --- | --- |']
for row in result['routes']:
    actor='staff' if re.search(r'/(admin|console)(/|$)',row['route']) else 'owner' if re.search(r'/(account|panel|support/tickets|support/reports)(/|$)',row['route']) else 'anonymous/player'
    lines.append(f"| `{row['route']}` | {row['crate']} | {', '.join(row['flags']) or 'always mounted'} | {actor} | pending | NOT_RUN |")
lines+=['','## Registry sections','','| Section | Route | Group | Module | Footer | Result |','| --- | --- | --- | --- | --- | --- |']
for row in sections:
    lines.append(f"| {row['section']} | `{row['path']}` | {row['group']} | {row['crate']} | {row['footer']} | NOT_RUN |")
(ROOT/'e2e/COVERAGE.md').write_text('\n'.join(lines)+'\n')
print(f"{len(rows)} route rows; {len(sections)} registry sections")
