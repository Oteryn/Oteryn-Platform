"""Check every portal actor against the current route inventory and probe declarations."""
import argparse
import json
import re
import sys
from pathlib import Path


root = Path(__file__).resolve().parent


def collect_coverage(inventory):
    routes = {(row['listener'], row['method'], row['path']): row for row in inventory['routes']}
    covered = {}
    covered_profiles = set()
    groups = {}
    registration_errors = []


    def add(listener, method, path, group, profile=None):
        key = listener, method, path
        if key not in routes:
            registration_errors.append(f'Case or limitation has no registration: {key}')
            return
        profiles = {item.get('profile') for item in routes[key]['registrations']}
        if profile not in profiles:
            raise ValueError(f'Case or limitation has no registration in profile {profile}: {key}')
        if profile:
            covered_profiles.add((*key, profile))
        covered.setdefault(key, group)
        groups.setdefault((*key, profile), set()).add(group)


    def array(name, group):
        source = (root / name).read_text()
        suffix = r'(?:,|\])' if group == 'package-panels.spec' else r'\]'
        for method, path in re.findall(r"\['(GET|POST|DELETE|PUT|PATCH|HEAD)', '(/[^']*)'" + suffix, source):
            profile = None
            if '/bazaar/items' in path:
                profile = 'bazaar-unavailable' if group == 'checkout-unavailable.spec' else 'bazaar-runtime'
            add('public', method, path, group, profile)
            if profile and method == 'GET':
                add('public', 'HEAD', path, group, profile)


    def valid_source(reference):
        file, line = reference.rsplit(':', 1)
        return 0 < int(line) <= len((root.parents[1] / file).read_text().splitlines())


    for f in ['public-reads', 'protected-reads']:
        for r in json.loads((root/(f+'.json')).read_text()):
            method, path = r.get('method', 'GET'), r['path']
            profile = 'bazaar-runtime' if path == '/{locale}/bazaar/items' else None
            add('public', method, path, f, profile)
            head = ('public', 'HEAD', path)
            if head in routes and method == 'GET':
                add(*head, f, profile)
    src=(root/'matrix.spec.mjs').read_text()
    m = re.search(r"const browserRoutes = \[.*?\.flatMap", src, re.S)[0]
    for p in re.findall(r"'(/[^']*)'", m):
        for method in ('GET', 'HEAD'):
            add('public', method, p, 'matrix')
    for p in ['/admin/roles','/__test/payments/webhook']: add('public','POST',p,'matrix')
    for listener,m,p in routes:
        r=routes[listener,m,p]
        protected_private = listener in {'internal', 'admission'} and any(
            item.get('refusal') for item in r['registrations'])
        isolated_private = listener in {'bazaar', 'closure', 'league'}
        health = (listener == 'gateway' or (listener == 'admission' and p == '/health')) and m in {'GET', 'HEAD'}
        if protected_private or isolated_private or health:
            add(listener,m,p,'matrix-protocol')
    src=(root/'protected.spec.mjs').read_text()
    for m,p in re.findall(r"method: '(GET|POST|DELETE|PUT|PATCH|HEAD)', path: '(/[^']*)'",src):
        add('public',m,p,'identity')
    for m in ['POST','DELETE']: add('public',m,'/api/v1/stats/watches','identity')
    for loc in ['', '/pl','/en']:
        add('public','POST',loc+'/account/sudo','identity')
        if loc: add('public','GET',loc+'/account/privacy/export','identity')
    for name in ['editorial','support','calendar','resource-reads','staff-actions','referrals','shop','party','checkout-unavailable.spec','oauth','commerce','package-panels.spec']:
        array(name+'.mjs',name)
    for loc in ['', '/pl','/en']:
        for m,s in [('DELETE',''),('POST','/others'),('POST','/{id}'),('DELETE','/{id}'),('POST','/all')]:
            add('public',m,loc+'/account/sessions'+s,'sessions')
        add('public','POST',loc+'/logout','sessions')
        for m,s in [('POST',''),('POST','/confirm'),('POST','/revoke'),('DELETE','')]:
            add('public',m,loc+'/account/recovery-key'+s,'recovery')
    src=(root/'protocol.mjs').read_text()
    for m,p in re.findall(r"method: '(GET|POST|DELETE|PUT|PATCH|HEAD)', path: '(/[^']*)'",src):
        add('public',m,p,'protocol')
    for l,m,p in re.findall(r"\['(public|native)', '(GET|POST)', '(/[^']*)'\]",src):
        add(l,m,p,'protocol')
    for m,s in [('POST',''),('GET','/{id}/edit'),('GET','/{id}/preview/{locale}'),('POST','/{id}'),('GET','/{id}/revisions'),('POST','/{id}/revisions/{source}/restore'),('POST','/{id}/{action}')]:
        add('public',m,'/admin/wiki/articles'+s,'wiki')
    for p in ['/wiki/articles/{slug}','/{locale}/wiki/articles/{slug}']:
        add('public','GET',p,'wiki')
    limits=json.loads((root/'local-limitations.json').read_text())
    for loc in ['', '/pl','/en']:
     for family in ['achievements','equipment','outfit']:
        add('public','GET',loc+'/account/characters/{name}/'+family,'character-families')
    for area in ['dashboard','worlds','nodes','database']:
        add('public','POST','/console/'+area,'console')
    for prefix in ['', '/pl','/en']:
        add('public','POST',prefix+'/account/badges','badges')
    for f in ['collection','journal','feature-gates']:
     for method,path in re.findall(r"method: '(GET|POST)', path: '(/[^']*)'",(root/(f+'.mjs')).read_text()):
        add('public',method,path,f)
    for p in re.findall(r"\['(/updates/[^']*)',",(root/'downloads.mjs').read_text()):
        add('public','GET',p,'downloads')
    for p in ['/v1/login','/v1/recover','/v1/recover/revoke']:
        add('gateway','POST',p,'gateway')
    checkout = '/native-account/coin-checkout/{order_id}'
    for method in ('CONNECT', 'DELETE', 'GET', 'HEAD', 'OPTIONS', 'PATCH', 'POST', 'PUT', 'TRACE'):
        registrations = routes['public', method, checkout]['registrations']
        expected = {'unavailable': 'anonymous'}
        if method in {'GET', 'HEAD', 'POST'}:
            expected['configured'] = 'logged-in'
        if {row.get('profile'): row['guard']['kind'] for row in registrations} != expected:
            raise ValueError(f'Unexpected checkout profiles for {method} {checkout}')
        add('public', method, checkout, 'checkout-unavailable', 'unavailable')
        if 'configured' in expected:
            add('public', method, checkout, 'native-checkout', 'configured')
    for prefix in ['', '/pl','/en']:
        for p in ['/login','/mfa/login','/account/security/email','/register/abuse/challenge','/verify-email/resend']:
            add('public','POST',prefix+p,'account-workflows')
        for m in ['POST','PUT']: add('public',m,prefix+'/password/change','passwords')
    console = (root / 'console.mjs').read_text()
    for name, methods in [('adm3Reads', ('GET', 'HEAD')), ('adm3Writes', ('POST',))]:
        arms = re.search(rf'const {name} = \[\n(.*?)^\];', console, re.S | re.M)[1]
        for path in re.findall(r"\['(?:GET|POST)', '(/[^']+)'", arms):
            for method in methods:
                add('public', method, path, 'console')
    for p in ['/admin/console/players','/admin/control/step-up']:
        add('public','POST',p,'console')
    for s in ['', '/cancel']:
        add('public','POST','/{lang}/account/privacy/delete'+s,'termination')
    add('public','GET','/oauth/authorize','oauth')
    for method in ('GET', 'HEAD', 'POST'):
        add('public', method, '/{lang}/admin/store/codes', 'store-codes')
    add('public', 'POST', '/{lang}/shop/codes/redeem', 'store-codes')
    for method in ('GET', 'HEAD'):
        add('public', method, '/wiki/{slug}', 'wiki')
    for path in ('/{locale}/account/bazaar/sell', '/{locale}/account/bazaar/{listing}/bids'):
        add('public', 'POST', path, 'bazaar')
    for case in json.loads((root / 'browser-boundaries.json').read_text()):
        method, path = case['method'], case['path']
        if method not in {'GET', 'POST', 'DELETE'}:
            raise ValueError(f'Unsupported browser probe method: {method}')
        key = ('public', method, path)
        if key in covered or (*key, case.get('profile')) in covered_profiles:
            registration_errors.append(f'Duplicate browser probe: {key}')
        for actor in ('guest', 'player') if method == 'GET' else ('guest', 'player', 'noCsrf'):
            if type(case.get(actor)) is not int or not 200 <= case[actor] <= 599:
                raise ValueError(f'Browser probe needs an exact {actor} status: {key}')
        add(*key, 'browser-boundaries', case.get('profile'))
        if method == 'GET':
            add('public', 'HEAD', path, 'browser-boundaries', case.get('profile'))

    for r in limits:
        if not r['reason'].strip() or not valid_source(r['source']):
            raise ValueError(f"Invalid local limitation: {r['method']} {r['path']}")
        key = (r['listener'], r['method'], r['path'])
        profile = r.get('profile')
        if key not in routes:
            add(*key, 'limitation', profile)
            continue
        if profile and not any(item.get('profile') == profile and item['source'] == r['source']
                               for item in routes[key]['registrations']):
            registration_errors.append(f'Profile limitation must name its specific registration: {key}')
            continue
        if (*key, profile) in covered_profiles or (not profile and key in covered):
            registration_errors.append(f'Executable route also has a local limitation: {key}')
            continue
        add(*key, 'limitation', profile)
        head = routes.get((key[0], 'HEAD', key[2]))
        if profile and key[1] == 'GET' and head and any(
            item.get('profile') == profile and item.get('implicitFrom') == 'GET' for item in head['registrations']
        ):
            add(key[0], 'HEAD', key[2], 'limitation', profile)

    # Feature fixtures that also probe HEAD using the GET outcome and the same target.
    with_head = {
        'calendar', 'character-families', 'checkout-unavailable.spec', 'collection', 'downloads',
        'editorial', 'feature-gates', 'identity', 'journal', 'native-checkout', 'oauth', 'protocol',
        'package-panels.spec', 'referrals', 'resource-reads', 'shop', 'staff-actions', 'support', 'wiki',
    }
    for (listener, method, path), group in list(covered.items()):
        if method != 'GET' or group not in with_head | {'limitation'}:
            continue
        row = routes.get((listener, 'HEAD', path))
        if row and any(item.get('profile') for item in row['registrations']):
            continue  # Profile-specific HEAD cases are declared alongside their GETs.
        if row and (group != 'limitation' or all(item.get('implicitFrom') == 'GET' for item in row['registrations'])):
            add(listener, 'HEAD', path, group)

    private_http = json.loads((root / 'private-http.json').read_text())
    registered_private = {(method, path) for listener, method, path in routes if listener == 'internal'}
    probed_private = {(r['method'], r['path']) for r in private_http}
    if registered_private != probed_private or len(probed_private) != len(private_http):
        registration_errors.append('CA-valid private HTTP probes must match the internal inventory exactly')
        for method, path in sorted(registered_private - probed_private):
            registration_errors.append(f'Internal route has no CA-valid private HTTP probe: {method} {path}')
        for method, path in sorted(probed_private - registered_private):
            registration_errors.append(f'CA-valid private HTTP probe has no registration: {method} {path}')
    for r in private_http:
        if r['status'] == 401 and not (r.get('authorizedPeer') and r.get('authorizedInvalidBodyStatus') == 400):
            raise ValueError(f"Missing admitted peer fixture for {r['method']} {r['path']}")
        if r['status'] != 401 and not (r.get('localLimit') and r.get('limitSource') and valid_source(r['limitSource'])):
            raise ValueError(f"Missing authority limitation for {r['method']} {r['path']}")

    profiles = [(*key, item['profile']) for key, row in routes.items()
                for item in row['registrations'] if item.get('profile')]
    if len(set(profiles)) != len(profiles):
        registration_errors.append('Each listener, path, method and startup profile must identify one registration')
    for key in sorted(set(profiles) - covered_profiles):
        registration_errors.append(f'Startup profile needs a case or source-backed limitation: {key}')
    return groups, registration_errors


def main():
    from generate import current_inventory
    from matrix_cases import OUTPUT, cells, decision_reason, existing_cells, generate_cases

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--summary', action='store_true', help='print only counts')
    args = parser.parse_args()
    inventory = current_inventory()
    groups, registration_errors = collect_coverage(inventory)
    if json.loads((root / 'routes.json').read_text()) != inventory:
        registration_errors.append('routes.json is stale; rerun generate.py')
    required = cells(inventory)
    existing = existing_cells(inventory, groups)
    recorded = json.loads(OUTPUT.read_text()) if OUTPUT.is_file() else []
    expected = generate_cases(inventory, existing)
    if recorded != expected:
        registration_errors.append(f'{OUTPUT.name} is stale; rerun generate.py')
    expected_rows = {
        (case['actor'], 'public', case['method'], case['path']): case for case in expected
    }
    generated = {
        (case['actor'], 'public', case['method'], case['path'])
        for case in recorded
        if expected_rows.get((case['actor'], 'public', case['method'], case['path'])) == case
    }
    routes = {(row['listener'], row['method'], row['path']): row for row in inventory['routes']}
    registered_probes = {key[:3] for key in groups} | {cell[1:] for cell in generated}
    for key in sorted(routes.keys() - registered_probes):
        source = routes[key]['registrations'][0]['source']
        registration_errors.append(f"Route needs a case or source-backed limitation: {' '.join(key)} ({source})")
    missing = required - existing - generated
    needs_decision = missing - expected_rows.keys()
    print(f'{len(required)} actor/method/route cells across {len(inventory["routes"])} listener routes')
    print(f'Before generated probes: {len(required & existing)} covered, {len(required - existing)} missing')
    print(f'With generated probes: {len(required) - len(missing)} covered, {len(missing)} missing, '
          f'{len(needs_decision)} needs decision')
    print(f'{len(registration_errors)} registration ledger errors')
    if not args.summary:
        for error in registration_errors:
            print(error)
        if missing - needs_decision:
            print('\nMissing generated probes')
            for cell in sorted(missing - needs_decision):
                print(*cell)
        if needs_decision:
            print('\nNeeds decision')
            for actor, listener, method, path in sorted(needs_decision):
                route = routes[listener, method, path]
                sources = ', '.join(item['source'] for item in route['registrations'])
                print(actor, listener, method, path, f'({sources}) -', decision_reason(route, actor))
    return int(bool(missing or registration_errors))


if __name__ == '__main__':
    sys.exit(main())
