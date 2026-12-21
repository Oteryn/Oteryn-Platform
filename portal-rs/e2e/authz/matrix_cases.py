"""Build and compare actor coverage for the generated route inventory."""
import json
import re
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parent
OUTPUT = ROOT / 'actor-cases.json'
EXPECTATIONS = ROOT.parent / 'route-expectations.json'
LOCALE = re.compile(r'\{(?:lang|language|locale|code)\}')
DEFERRED_PAYMENTS = ('/admin/payment-review', '/admin/commerce/reconcil', '/admin/commerce/operation-status')

# These fixture groups run inside actorDefinitions(roles) loops. Groups with
# a single service identity, a local limitation or a specialized fixture need
# individual evidence before they can contribute portal actor cells.
ALL_ACTORS = {
    'account-workflows', 'badges', 'bazaar', 'calendar', 'character-families',
    'checkout-unavailable.spec', 'collection', 'commerce', 'console', 'downloads',
    'editorial', 'feature-gates', 'identity', 'journal', 'matrix',
    'oauth', 'party', 'passwords', 'protected-reads', 'protocol', 'public-reads',
    'recovery', 'referrals', 'resource-reads', 'sessions', 'shop', 'staff-actions',
    'store-codes', 'support', 'termination', 'wiki',
}


def cells(inventory):
    return {
        (actor, route['listener'], route['method'], route['path'])
        for actor in (*inventory['roles'], 'anonymous', 'player', 'other-owner')
        for route in inventory['routes']
    }


def existing_cells(inventory, groups):
    roles = {*inventory['roles'], 'anonymous', 'player'}
    covered = set()
    for (listener, method, path, profile), names in groups.items():
        actors = roles if listener == 'public' and names & ALL_ACTORS else set()
        if 'browser-boundaries' in names:
            # The metrics spec uses a bearer credential and distinct clients.
            actors = {'anonymous'} if profile == 'metrics-token' else {'anonymous', 'player'}
        if names & {'gateway', 'protocol'} and listener in {'gateway', 'native'}:
            actors = actors | {'anonymous'}
        if 'matrix-protocol' in names and (
            (listener == 'admission' and (path == '/health' or path.startswith('/internal/v1/game-auth/')))
            or (listener == 'gateway' and method in {'GET', 'HEAD'})
        ):
            actors = actors | {'anonymous'}
        if ('sessions' in names and path.endswith('/account/sessions/{id}')) or (
            'resource-reads' in names and path in {'/{lang}/account/hunts/{id}', '/{lang}/account/hunts/compare'}
        ) or (
            'native-checkout' in names and profile == 'configured'
        ):
            actors = actors | {'other-owner'}
        covered.update((actor, listener, method, path) for actor in actors)
    return covered


def permission_allows(guard, permissions):
    return (
        all(p in permissions for p in guard['all'])
        and ('any' not in guard or any(p in permissions for p in guard['any']))
        and ('anyAll' not in guard or any(all(p in permissions for p in group) for group in guard['anyAll']))
    )


def fixture_key(path):
    return LOCALE.sub('{lang}', path)


def expectation_rows(record):
    """Expand one record as routeRows does in ../matrix.mjs.

    Additional checks of a journey witness inherit its spec, case and actor.
    Checks of a route probe inherit nothing and must name their actor.
    """
    for witness in filter(None, (record, record.get('journey'))):
        inherited = {key: witness[key] for key in ('spec', 'case', 'actor')} if 'spec' in witness else {}
        for row in (witness, *({**inherited, **check} for check in witness.get('additionalChecks', []))):
            if 'actor' not in row:
                raise ValueError(f"Route expectation has no actor: {record['route']} {row['method']}")
            yield row


def catalogue_reads(records):
    statuses = defaultdict(set)
    for index, record in enumerate(records):
        for row in expectation_rows(record):
            # These expectations can have a different terminal path or depend
            # on extra fixture setup, as every browser journey (spec) does.
            # They do not specify this raw request.
            if (row['method'] != 'GET' or 'spec' in row
                    or record.keys() & {'target', 'redirect', 'localeStatus', 'crawlStatus'}
                    or row['status'] not in {200, 403}):
                continue
            actor = 'platform_admin' if row['actor'] == 'staff' else row['actor']
            statuses[fixture_key(record['route']), actor].add((row['status'], index))
    return statuses


def generate_cases(inventory, covered):
    catalogue = catalogue_reads(json.loads(EXPECTATIONS.read_text()))
    boundaries = {
        fixture_key(row['path']): row
        for row in json.loads((ROOT / 'browser-boundaries.json').read_text())
        if row['method'] == 'GET' and not row.get('profile')
    }
    cases = []
    for route in inventory['routes']:
        listener, method, path = (route[k] for k in ('listener', 'method', 'path'))
        if listener != 'public' or method not in {'GET', 'HEAD'} or len(route['registrations']) != 1:
            continue
        registration, = route['registrations']
        guard = registration['guard']
        if (registration.get('profile') or payments_deferred(route)
                or (method == 'HEAD' and registration.get('implicitFrom') != 'GET')
                or '{' in LOCALE.sub('', path)):
            continue
        key = fixture_key(path)
        boundary = boundaries.get(key, {})
        for actor in ('anonymous', 'player', *inventory['roles']):
            if (actor, listener, method, path) in covered:
                continue
            anchors = catalogue[key, actor]
            if guard['kind'] in {'anonymous', 'logged-in'} and actor in inventory['roles']:
                # The existing boundary checks the raw response for a logged-in
                # account. Here no staff permission is involved in admission.
                if boundary.get('player') != 200:
                    continue
                anchors = catalogue[key, 'player']
            elif guard['kind'] == 'staff' and actor in inventory['roles']:
                allowed = permission_allows(guard, inventory['roles'][actor])
                if not allowed and boundary.get('player') == 403:
                    anchors = catalogue[key, 'player']
                anchors = {(status, index) for status, index in anchors if status == (200 if allowed else 403)}
            else:
                # This data contract follows redirects. For anonymous and
                # player require the raw boundary to establish the same status.
                raw = boundary.get('guest' if actor == 'anonymous' else 'player')
                anchors = {(status, index) for status, index in anchors if status == raw}
            if len({status for status, _ in anchors}) == 1:
                status, index = min(anchors)
                cases.append(dict(actor=actor, method=method, path=path, status=status,
                                  expectation=f'route-expectations.json#/{index}', source=registration['source']))
    return cases


def payments_deferred(route):
    return route['path'].startswith(DEFERRED_PAYMENTS) or any(
        item['source'].startswith('crates/payments/') for item in route['registrations']
    )


def decision_reason(route, actor):
    if payments_deferred(route):
        return 'Payment probe generation is deferred.'
    if actor == 'other-owner':
        return 'Define the foreign resource fixture and its outcome for this route.'
    if route['listener'] != 'public':
        return 'Define how this portal actor maps to the listener credential and its expected outcome.'
    return 'Supply the exact response contract and a runnable request fixture for this actor.'
