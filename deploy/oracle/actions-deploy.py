#!/usr/bin/env python3
"""Root-owned, component-bound SSH forced command; never a general shell.

Install manually after review. A runner may observe its component or deploy the
current protected main after its aggregate gate passes. Nothing is built here: the
runner streams an arm64 image artifact on stdin. Game's comes from the same
qualified Game run, Platform's from the main run that scanned and attested it. Host
secrets/configuration, World content, custody and the incarnation controller
remain separately installed.
"""
import datetime as dt
import fcntl
import hashlib
import importlib
import ipaddress
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile
import time
import traceback
import urllib.request
import zipfile

import maintenance
from portal_assets import STATIC_PATHS

ROOT = Path('/opt/oteryn-oracle')
STATE = ROOT / 'state/actions'
BUILD = Path('/opt/oteryn-build')
REPOS = {'platform': 'Oteryn-Platform', 'game': 'Oteryn-Game'}
SHA = r'[0-9a-f]{40}'
# The Game runtime image (Debian slim plus three release binaries) is a few
# hundred MiB as `docker save` output, and the Portal image is no larger. 1 GiB
# of zip stream and 3 GiB unpacked
# leave several times that headroom while bounding what one transfer may write
# to the host disk before its digest is known.
IMAGE_ZIP_LIMIT = 1 << 30
IMAGE_TAR_LIMIT = 3 << 30
CHUNK = 1 << 20
GITHUB_REQUESTS_PER_AUTHORIZATION = 4


def parse(component, command):
    if component not in REPOS:
        raise ValueError('unknown component')
    if command == 'status':
        return 'status', None, None, None, None
    # Neither component is built on this host: only a qualified CI image artifact.
    match = re.fullmatch(r'deploy-image (' + SHA + r') ([1-9][0-9]{0,19}) ([1-9][0-9]{0,5}) ([1-9][0-9]{0,19})', command)
    if not match:
        raise ValueError('only status or deploy-image <full protected-main SHA> <run> <attempt> <artifact> is allowed')
    return 'deploy', match[1], int(match[2]), int(match[3]), int(match[4])


def run(args, *, output=False, env=None, cwd=None, timeout=1800, umask=-1):
    result = subprocess.run(args, check=True, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, text=True, env=env,
                            cwd=cwd, timeout=timeout, umask=umask)
    if output:
        return result.stdout


def github_json(path, *, deadline=None):
    timeout = 30 if deadline is None else remaining(deadline)
    return json.loads(run(['curl', '--disable', '--fail', '--silent', '--show-error',
                           '--max-time', str(timeout), '--user-agent', 'oteryn-oracle-deploy',
                           '--header', 'Accept: application/vnd.github+json',
                           '--header', 'Cache-Control: no-cache',
                           'https://api.github.com/' + path], output=True, timeout=timeout))


def api(path, *, deadline=None):
    return github_json('repos/Oteryn/' + path, deadline=deadline)


def require_api_capacity(authorizations):
    # GitHub's /rate_limit endpoint does not count against the primary quota.
    # The remaining quota is shared by address and can still fall during deploy.
    available = github_json('rate_limit')['resources']['core']['remaining']
    if type(available) is not int or available < authorizations * GITHUB_REQUESTS_PER_AUTHORIZATION:
        raise ValueError('insufficient GitHub API quota to start deployment')


def qualify_main(repo, sha, *, deadline=None):
    branch = api(repo + '/branches/main', deadline=deadline)
    if branch.get('protected') is not True or branch['commit']['sha'] != sha:
        raise ValueError('source must equal current protected main')


def qualify_gate(component, sha, *, deadline=None):
    repo = REPOS[component]
    checks = api(repo + '/commits/' + sha + '/check-runs?per_page=100', deadline=deadline)['check_runs']
    gate = component + '-gate'
    # Latest matching check, bound to GitHub Actions and this exact commit.
    matches = [c for c in checks if c['name'] == gate and c['head_sha'] == sha
               and c['app']['slug'] == 'github-actions']
    if not matches or max(matches, key=lambda c: c['id'])['conclusion'] != 'success':
        raise ValueError('protected-main aggregate gate has not passed')


def qualify(component, sha):
    qualify_main(REPOS[component], sha)
    qualify_gate(component, sha)


def qualify_workflow(component, sha, run_id, attempt, *, deadline=None):
    repo = REPOS[component]
    workflow = api(repo + '/actions/runs/' + str(run_id), deadline=deadline)
    expected = {'head_sha': sha, 'head_branch': 'main', 'event': 'workflow_dispatch',
                'path': '.github/workflows/oracle-operations.yml', 'status': 'in_progress',
                'run_attempt': attempt, 'display_title': 'Oracle deploy ' + sha}
    if any(workflow.get(key) != value for key, value in expected.items()):
        raise ValueError('deployment requires its exact active protected workflow request')
    if workflow['repository']['full_name'] != 'Oteryn/' + repo or workflow['head_repository']['full_name'] != 'Oteryn/' + repo:
        raise ValueError('workflow repository differs')
    jobs = api(repo + '/actions/runs/' + str(run_id) + '/attempts/' + str(attempt) + '/jobs',
               deadline=deadline)['jobs']
    # A job is in progress on this runner only after GitHub's deployment
    # environment protections have released it. Status jobs cannot authorize deploy.
    if not any(job['name'] == 'operate' and job['status'] == 'in_progress'
               and job.get('runner_name') == 'oteryn-oracle-' + component for job in jobs):
        raise ValueError('protected operation is not running on its bound runner')


def source(component, sha):
    directory = BUILD / ('Actions-' + REPOS[component] + '-' + sha)
    if not directory.exists():
        run(['git', '-c', 'core.hooksPath=/dev/null', 'clone', '--no-checkout',
             '--filter=blob:none', '--depth=1',
             'https://github.com/Oteryn/' + REPOS[component] + '.git', str(directory)], umask=0o022)
    # These are public tracked build inputs. Their copied image metadata must
    # permit the non-root application to read them. Keep the operator process
    # and every private state/configuration write at its owner-only umask.
    run(['git', '-c', 'core.hooksPath=/dev/null', 'fetch', '--depth=1', 'origin', sha], cwd=directory, umask=0o022)
    run(['git', '-c', 'core.hooksPath=/dev/null', 'checkout', '--detach', sha], cwd=directory, umask=0o022)
    if run(['git', 'rev-parse', 'HEAD'], cwd=directory, output=True).strip() != sha:
        raise ValueError('source identity differs')
    if run(['git', 'status', '--porcelain'], cwd=directory, output=True).strip():
        raise ValueError('source is dirty')
    return directory


def atomic(path, data):
    temporary = path.with_name(path.name + '.actions-next')
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'w') as stream:
        stream.write(data)
        stream.flush()
        os.fsync(stream.fileno())
    durable_replace(temporary, path)


def durable_replace(source, path):
    os.replace(source, path)
    parent = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(parent)
    finally:
        os.close(parent)


def reauthorize(component, sha, run_id, attempt, *, deadline=None):
    qualify_gate(component, sha, deadline=deadline)
    qualify_workflow(component, sha, run_id, attempt, deadline=deadline)
    # SHA-scoped evidence can all be valid for a commit main has moved past.
    qualify_main(REPOS[component], sha, deadline=deadline)


def journal(component, sha, phase, **facts):
    path = STATE / (component + '-pending.json')
    previous = json.loads(path.read_text()) if path.exists() else {}
    if previous and previous['sha'] != sha:
        raise ValueError('another release requires reconciliation')
    previous.update(component=component, sha=sha, phase=phase, **facts)
    atomic(path, json.dumps(previous, sort_keys=True))


def contract(directory):
    migrations = sorted((directory / 'portal-rs/migrations').glob('*.sql'))
    if not migrations or not (directory / 'deploy/oracle/portal.Dockerfile').is_file():
        raise ValueError('Rust build inputs or migrations missing')
    schema = 'portal-rs-' + migrations[-1].name.split('_', 1)[0]
    current = STATE / 'platform-current.json'
    if current.exists():
        previous = json.loads(current.read_text())['schema']
        accepted = {'portal-rs-' + path.name.split('_', 1)[0] for path in migrations}
        if previous not in accepted:
            raise ValueError('retained schema is not a Rust portal predecessor; operator reconciliation required')
    return schema


def inspect(name):
    return json.loads(run(['docker', 'inspect', name], output=True))[0]


def status(component, *, allow_pending=False, deadline=None):
    if not allow_pending and (STATE / (component + '-pending.json')).exists():
        raise ValueError('release requires reconciliation')
    if component == 'game':
        state = json.loads((ROOT / 'state/game-controller/current.json').read_text())
        if (ROOT / 'state/game-controller/reconciliation-required').exists() or state['phase'] != 'ready':
            raise ValueError('Game requires reconciliation')
        command = ['systemctl', 'is-active', '--quiet', 'oteryn-game.service']
        if deadline is None:
            run(command)
        else:
            run(command, timeout=remaining(deadline))
        names = ['oteryn-oracle-runtime-game-1', 'oteryn-oracle-game-postgres-1']
    else:
        platform_status(allow_pending)
        names = []
    for name in names:
        info = inspect(name) if deadline is None else inspect_with_deadline('container', name, deadline)
        if not info['State']['Running'] or info['State'].get('Health', {}).get('Status', 'healthy') != 'healthy':
            raise ValueError('component is not healthy: ' + name)
        if component == 'game' and name == 'oteryn-oracle-runtime-game-1':
            if info['Config']['Labels']['io.oteryn.launch-cycle'] != state['cycle']:
                raise ValueError('running Game differs from retained ready incarnation')
    print(component + '_ready=true', flush=True)


def verify_current_release(component, sha):
    record = json.loads((STATE / (component + '-current.json')).read_text())
    if record.get('sha') != sha or record.get('phase') != 'ready':
        raise ValueError('receipt differs from retained current release')
    images = ({'oteryn-oracle-runtime-game-1': record['image']} if component == 'game' else
              {PORTAL_CONTAINERS[name]: record['platform_image'] for name in PORTAL_APPS})
    if any(inspect(name)['Image'] != identity for name, identity in images.items()):
        raise ValueError('receipt differs from current runtime images')


PORTAL = Path('/opt/oteryn-portal')
PORTAL_PROJECT = 'oteryn-portal'
PORTAL_NETWORK = 'oteryn-oracle_private'
PORTAL_HTTP_PORT = 8080
GATEWAY_HTTP_PORT = 8081
RELEASE_TIMEOUT = 60
PROBE_TIMEOUT = 4
PORTAL_CONTAINERS = {'portal': 'oteryn-portal-portal-1', 'portal-worker': 'oteryn-portal-portal-worker-1',
                     'portal-gateway': 'oteryn-portal-portal-gateway-1', 'portal-pg': 'oteryn-portal-portal-pg-1'}
PORTAL_APPS = ('portal', 'portal-worker', 'portal-gateway')
REVISION = 'org.opencontainers.image.revision'
PORTAL_IMAGE_LINE = r'(?m)^([ \t]+image:[ \t]+)(oteryn-portal:[A-Za-z0-9_.-]+)[ \t]*$'
PORTAL_MIGRATION = 'oteryn-portal-maintenance-migrate'
SUPPLY_CHAIN_WORKFLOW = '.github/workflows/container-supply-chain.yml'
PORTAL_IMAGE_ARTIFACT = 'oracle-portal-image'
PORTAL_IMAGE_JOBS = {'build-deployed (oracle-portal)', 'scan (oracle-portal)', 'provenance'}

DISPLAY_NAME_RECONCILIATION = 'reconciling_display_names'
SIGNUP_CHECK = ['run', '--rm', '-T', '--no-deps', 'portal', 'check-signup-legal']


class DisplayNameReconciliationRequired(ValueError):
    def __init__(self):
        super().__init__('display-name reconciliation required; see deploy/oracle/README.md')


def portal_compose():
    # The live, host-retained composition; never the manual-deploy checkout under src/.
    return ['docker', 'compose', '-p', PORTAL_PROJECT, '-f', str(PORTAL / 'compose.yml')]


def portal_image(sha):
    return 'oteryn-portal:' + sha[:8] + '-arm64'


def portal_texts(sha, *, read=Path.read_text):
    """Return (path, before, after) for every live file the release rewrites.

    Validated before any effect, so an unexpected layout leaves no pending marker.
    """
    compose_path = PORTAL / 'compose.yml'
    before = read(compose_path)
    after, count = re.subn(PORTAL_IMAGE_LINE,
                           lambda match: match[1] + portal_image(sha), before)
    if count != 2:
        raise ValueError('expected exactly the portal anchor and gateway image declarations')
    texts = [(compose_path, before, after)]
    gateway_path = PORTAL / 'gateway.env'
    gateway = read(gateway_path)
    after, count = re.subn(r'(?m)^GATEWAY_VERSION=.*$', 'GATEWAY_VERSION=portal-rs-' + sha[:8], gateway)
    if count > 1:
        raise ValueError('expected at most one gateway version setting')
    if count:
        texts.append((gateway_path, gateway, after))
    return texts


def rewrite(path, data):
    # Keep the owner and mode of the operator-managed file so the manual
    # deployment path keeps working; atomic() would leave it root-only.
    info = path.stat()
    temporary = path.with_name(path.name + '.actions-next')
    # A temporary left by an interrupted attempt must not block the restore.
    temporary.unlink(missing_ok=True)
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'w') as stream:
        stream.write(data)
        stream.flush()
        os.fchown(stream.fileno(), info.st_uid, info.st_gid)
        os.fchmod(stream.fileno(), info.st_mode & 0o7777)
        os.fsync(stream.fileno())
    durable_replace(temporary, path)


def portal_ready(*, signup=False):
    # The portal is published only on the private network and its image has no
    # HTTP client. Host root reaches the bridge address directly; /readyz
    # includes the database check. No edge, DNS or TLS dependency.
    networks = inspect(PORTAL_CONTAINERS['portal'])['NetworkSettings']['Networks']
    address = networks.get(PORTAL_NETWORK, {}).get('IPAddress')
    if not address:
        raise ValueError('portal has no address on the private network')
    paths = ('/readyz', '/en/register', '/pl/register') if signup else ('/readyz',)
    for path in paths:
        url = f'http://{address}:{PORTAL_HTTP_PORT}{path}'
        try:
            with urllib.request.urlopen(url, timeout=10) as response:
                if response.status != 200 or response.geturl() != url:
                    raise ValueError('portal readiness differs: ' + path)
        except OSError as error:
            raise ValueError('portal readiness probe failed: ' + path) from error


def remaining(deadline):
    budget = deadline - time.monotonic()
    if budget <= 0:
        raise ValueError('deployment readiness deadline exceeded')
    return min(budget, PROBE_TIMEOUT)


def inspect_with_deadline(kind, name, deadline):
    return json.loads(run(['docker', 'inspect', '--type', kind, name],
                          output=True, timeout=remaining(deadline)))[0]


def portal_containers(deadline, services=PORTAL_CONTAINERS):
    containers = {}
    for service in services:
        name = PORTAL_CONTAINERS[service]
        info = inspect_with_deadline('container', name, deadline)
        state = info['State']
        health = state.get('Health')
        # Container state and an optional Docker healthcheck are liveness
        # prerequisites. The release probes establish readiness independently.
        if (not state['Running'] or state.get('Restarting')
                or (health is not None and health.get('Status') != 'healthy')):
            raise ValueError('component is not healthy: ' + name)
        containers[service] = info
    return containers


def role_ready(role, deadline, *args):
    name = PORTAL_CONTAINERS[role]
    readiness_role = {'portal': 'serve', 'portal-worker': 'worker', 'portal-gateway': 'gateway'}[role]
    try:
        run(['docker', 'exec', name, '/app/oteryn-portal', 'check-readiness', readiness_role, *args],
            timeout=remaining(deadline))
    except (OSError, subprocess.SubprocessError) as error:
        raise ValueError('release readiness probe failed: ' + role) from error


def http_ready(address, port, path, deadline):
    budget = remaining(deadline)
    try:
        status = run(['curl', '--disable', '--noproxy', '*', '--silent', '--output', '/dev/null',
                      '--write-out', '%{http_code}', '--max-time', str(budget),
                      f'http://{address}:{port}{path}'], output=True, timeout=budget)
    except (OSError, subprocess.SubprocessError) as error:
        raise ValueError('HTTP readiness probe failed: ' + path) from error
    if status != '200':
        raise ValueError('HTTP readiness probe failed: ' + path)


def portal_address(portal):
    networks = portal['NetworkSettings']['Networks']
    try:
        return ipaddress.IPv4Address(networks.get(PORTAL_NETWORK, {}).get('IPAddress', ''))
    except ipaddress.AddressValueError as error:
        raise ValueError('portal has no valid address on the private network') from error


def release_probes(containers, deadline, *, with_worker=True):
    address = portal_address(containers['portal'])
    started = None
    if with_worker:
        started = containers['portal-worker']['State'].get('StartedAt')
        if not isinstance(started, str) or not started:
            raise ValueError('worker start timestamp is missing')
    role_ready('portal', deadline, '--require-signup')
    for path in ('/readyz', '/en/register', '/pl/register', *STATIC_PATHS):
        http_ready(address, PORTAL_HTTP_PORT, path, deadline)
    if with_worker:
        role_ready('portal-worker', deadline, started)
    http_ready(address, GATEWAY_HTTP_PORT, '/health', deadline)
    role_ready('portal-gateway', deadline)


def platform_sample(roles):
    return [(info['Id'], info['RestartCount'], info['State']['StartedAt']) for info in roles]


def predecessor_sample(image_id, deadline):
    # A restored predecessor may predate both the receipt and the probe CLI.
    containers = portal_containers(deadline)
    roles = [containers[name] for name in PORTAL_APPS]
    if any(info['Image'] != image_id for info in roles):
        raise ValueError('running image differs from retained predecessor')
    address = portal_address(containers['portal'])
    for path in ('/readyz', *STATIC_PATHS):
        http_ready(address, PORTAL_HTTP_PORT, path, deadline)
    return platform_sample(roles)


def platform_status(allow_pending, deadline=None, *, image_id=None, with_worker=True):
    deadline = time.monotonic() + RELEASE_TIMEOUT if deadline is None else deadline
    pending = STATE / 'platform-pending.json'
    record = pending if allow_pending and pending.exists() else STATE / 'platform-current.json'
    if not record.exists():
        raise ValueError('no runner-deployed portal release is recorded')
    sha = json.loads(record.read_text())['sha']
    services = PORTAL_APPS if with_worker else ('portal', 'portal-gateway')
    containers = portal_containers(deadline, (*services, 'portal-pg'))
    roles = [containers[name] for name in services]
    images = {info['Image'] for info in roles}
    if len(images) != 1:
        raise ValueError('portal roles run different images')
    image = images.pop()
    if image_id is not None and image != image_id:
        raise ValueError('running image differs from qualified build')
    labels = inspect_with_deadline('image', image, deadline)['Config'].get('Labels') or {}
    if labels.get(REVISION) != sha:
        raise ValueError('running portal differs from the recorded release')
    release_probes(containers, deadline, with_worker=with_worker)
    remaining(deadline)
    return platform_sample(roles)


def wait_platform(image_id, *, predecessor=False, with_worker=True, authorize=None, deadline=None):
    # Each maintenance phase gets one deadline for two stable samples.
    deadline = time.monotonic() + RELEASE_TIMEOUT if deadline is None else deadline
    previous = None
    last_error = None
    while time.monotonic() < deadline:
        try:
            if predecessor:
                sample = predecessor_sample(image_id, deadline)
            else:
                sample = platform_status(True, deadline, image_id=image_id, with_worker=with_worker)
            remaining(deadline)
            if sample == previous:
                break
            previous = sample
        except (ValueError, OSError, subprocess.SubprocessError) as error:
            previous = None
            last_error = error
        delay = min(2, deadline - time.monotonic())
        if delay > 0:
            time.sleep(delay)
    else:
        raise ValueError('deployment readiness deadline exceeded') from last_error

    if authorize is not None:
        # Authorization is a single decision under this phase's deadline. Its
        # latency cannot turn the preceding samples into the cutover proof.
        authorize(deadline)
        if platform_status(True, deadline, image_id=image_id) != sample:
            raise ValueError('Portal roles changed during cutover authorization')
        remaining(deadline)


def stop_platform(compose):
    run(compose + ['stop', '--timeout', '45', *PORTAL_APPS], timeout=75)
    # Compose can leave a replacement with a temporary name if up is interrupted.
    # A successful Docker listing establishes absence; an inspect error cannot.
    for service in PORTAL_APPS:
        ids = run(['docker', 'ps', '-aq', '--no-trunc',
                   '--filter', 'label=com.docker.compose.project=' + PORTAL_PROJECT,
                   '--filter', 'label=com.docker.compose.service=' + service],
                  output=True, timeout=15).split()
        for container in ids:
            state = inspect(container)['State']
            if state['Running'] or state.get('Restarting'):
                run(['docker', 'stop', '--time', '45', container], timeout=60)
                state = inspect(container)['State']
                if state['Running'] or state.get('Restarting'):
                    raise ValueError('Portal role is still running: ' + service)


def migration_container():
    return run(['docker', 'ps', '-aq', '--filter', 'name=^/' + PORTAL_MIGRATION + '$'],
               output=True, timeout=15).strip()


def rollback_platform(sha, compose, texts, previous_image, database, backup):
    stop_platform(compose)
    leftover = migration_container()
    if leftover:
        run(['docker', 'rm', '-f', leftover], timeout=30)
    journal('platform', sha, 'recovering')
    if backup is not None:
        database.restore(backup, run, inspect)
        journal('platform', sha, 'database_restored', restore_required=False)
    for path, before, _ in texts:
        rewrite(path, before)
    # Verify the retained tags before Compose can launch any predecessor role.
    for _, image in re.findall(PORTAL_IMAGE_LINE, texts[0][1]):
        if inspect_image(image)['Id'] != previous_image:
            raise ValueError('predecessor tag no longer points to the retained image')
    run(compose + ['up', '-d', '--no-deps', '--no-build', '--pull', 'never', *PORTAL_APPS], timeout=120)
    wait_platform(previous_image, predecessor=True)
    journal('platform', sha, 'rolled_back')
    maintenance.edge_maintenance(run, False)


def platform_database():
    database = maintenance.PostgresRestorePoint(inspect(PORTAL_CONTAINERS['portal-pg']))
    database.preflight(run, require_archive=True)
    for service, container in PORTAL_CONTAINERS.items():
        if inspect(container)['HostConfig']['RestartPolicy']['Name'] == 'always':
            raise ValueError('Portal role could restart during maintenance: ' + service)
    if migration_container():
        raise ValueError('retained migration container requires reconciliation')
    return database


def display_name_snapshot(database):
    # Table creation and the freeze commit together. Check for the snapshot
    # even if an operator has already filled in all the choices.
    found = database.sql(run, """SELECT EXISTS (
        SELECT FROM pg_catalog.pg_class snapshot
        JOIN pg_catalog.pg_class accounts ON accounts.relnamespace = snapshot.relnamespace
        JOIN pg_catalog.pg_trigger name_guard ON name_guard.tgrelid = accounts.oid
        WHERE snapshot.relname = 'account_display_name_reconciliation' AND snapshot.relkind = 'r'
          AND accounts.relname = 'accounts' AND name_guard.tgname = 'freeze_legacy_display_names'
          AND name_guard.tgenabled IN ('O', 'A')
    )""")
    if found not in ('t', 'f'):
        raise ValueError('could not verify the display-name snapshot')
    return found == 't'


def platform_before(sha, path):
    return STATE / (sha + '-portal.' + path.name.split('.')[0] + '.before')


def receive_portal_image(sha, run_id, attempt, artifact_id, stream, path):
    """Store the streamed artifact zip and prove main scanned and attested it."""
    digest, size = hashlib.sha256(), 0
    with exclusive(path) as out:
        while chunk := stream.read(CHUNK):
            size += len(chunk)
            if size > IMAGE_ZIP_LIMIT:
                raise ValueError('Portal image artifact exceeds the size limit')
            digest.update(chunk)
            out.write(chunk)
        out.flush()
        os.fsync(out.fileno())
    repo = REPOS['platform']
    artifact = api(repo + '/actions/artifacts/' + str(artifact_id))
    producer = artifact.get('workflow_run') or {}
    expected = {'id': artifact_id, 'name': PORTAL_IMAGE_ARTIFACT, 'expired': False,
                'digest': 'sha256:' + digest.hexdigest()}
    if any(artifact.get(key) != value for key, value in expected.items()) \
            or type(producer.get('id')) is not int or producer.get('head_sha') != sha:
        raise ValueError('Portal image artifact differs from the CI upload for this commit')
    workflow = api(repo + '/actions/runs/' + str(producer['id']))
    expected = {'id': producer['id'], 'head_sha': sha, 'head_branch': 'main', 'path': SUPPLY_CHAIN_WORKFLOW,
                'status': 'completed', 'conclusion': 'success'}
    if any(workflow.get(key) != value for key, value in expected.items()) \
            or workflow.get('event') not in ('push', 'workflow_dispatch') \
            or any(workflow[key]['full_name'] != 'Oteryn/' + repo for key in ('repository', 'head_repository')):
        raise ValueError('Portal image was not produced by a successful supply-chain run on main')
    # A successful run can still have skipped the attestation, so name the jobs.
    jobs = api(repo + '/actions/runs/' + str(producer['id']) + '/jobs?per_page=100')['jobs']
    if not PORTAL_IMAGE_JOBS <= {job['name'] for job in jobs if job['conclusion'] == 'success'}:
        raise ValueError('Portal image has not been scanned and attested')
    # The hosted job of this deployment checked the attestation signature. The
    # host has no verifier of its own and relies on that job's result.
    jobs = api(repo + '/actions/runs/' + str(run_id) + '/attempts/' + str(attempt) + '/jobs')['jobs']
    if not any(job['name'] == 'verify_image' and job['conclusion'] == 'success' for job in jobs):
        raise ValueError('Portal image attestation has not been verified for this deployment')


def load_portal_image(sha, run_id, attempt, artifact_id, stream):
    archive, tarball = STATE / (sha + '-portal-image.zip'), STATE / (sha + '-portal-image.tar')
    # The deployment lock is held: a leftover is an aborted transfer of this host.
    for path in (archive, tarball):
        path.unlink(missing_ok=True)
    try:
        receive_portal_image(sha, run_id, attempt, artifact_id, stream, archive)
        unpack_image(archive, tarball, portal_image(sha))
        run(['docker', 'load', '--input', str(tarball)])
    finally:
        for path in (archive, tarball):
            path.unlink(missing_ok=True)


def platform_deploy(directory, sha, run_id, attempt, artifact_id, stream):
    image = portal_image(sha)
    schema = contract(directory)
    load_portal_image(sha, run_id, attempt, artifact_id, stream)
    info = inspect_image(image)
    if info['Architecture'] != 'arm64' or info['Config']['Labels'].get(REVISION) != sha:
        raise ValueError('portal image provenance differs')
    run(['docker', 'run', '--rm', '--network', 'none', image, 'check-image'], timeout=120)
    texts = portal_texts(sha)
    deadline = time.monotonic() + RELEASE_TIMEOUT
    containers = portal_containers(deadline)
    images = {containers[name]['Image'] for name in PORTAL_APPS}
    if len(images) != 1:
        raise ValueError('predecessor Portal roles run different images')
    previous_image = images.pop()
    for _, tag in re.findall(PORTAL_IMAGE_LINE, texts[0][1]):
        if inspect_image(tag)['Id'] != previous_image:
            raise ValueError('predecessor tag no longer points to the retained image')
    portal_ready()
    reauthorize('platform', sha, run_id, attempt)
    current = portal_compose()
    # Keep the web service's environment, user, workdir, and mounts. The
    # asset probe does not need networking or the running portal's address.
    with tempfile.TemporaryDirectory(prefix='portal-preflight-', dir=STATE) as temporary:
        override = Path(temporary) / 'candidate.json'
        atomic(override, json.dumps({'services': {'portal': {'image': image}}}))
        candidate = current + ['-f', str(override)]
        offline = Path(temporary) / 'offline.yml'
        atomic(offline, 'services:\n  portal:\n    networks: !reset []\n    network_mode: none\n')
        run(candidate + ['-f', str(offline), 'run', '--rm', '-T', '--no-deps',
                         '--pull', 'never', 'portal', 'check-image'], timeout=120)
        run(candidate + SIGNUP_CHECK, timeout=120)

    maintenance.await_window()
    maintenance.check_worker_rollback_environment(current, 'portal-worker')
    maintenance.edge_preflight(run)
    database = platform_database()
    reauthorize('platform', sha, run_id, attempt)
    # After backup, before worker startup, and at activation.
    require_api_capacity(3)
    if not maintenance.window_open():
        raise ValueError('Platform maintenance window closed before deployment could start')

    backup = STATE / (sha + '-platform.base.tar')
    for path, before, _ in texts:
        atomic(platform_before(sha, path), before)
    journal('platform', sha, 'prepared', schema=schema, previous_image=previous_image,
            platform_image=info['Id'], database=database.container, backup=backup.name,
            restore_required=False)
    maintenance.edge_maintenance(run, True)
    try:
        stop_platform(current)
        journal('platform', sha, 'writers_stopped')
        backup_started = dt.datetime.now(dt.timezone.utc)

        def publish_restore_point(source, destination):
            durable_replace(source, destination)
            offsite = importlib.import_module('offsite-backup')
            offsite.preserve_platform_base(destination, backup_started, dt.datetime.now(dt.timezone.utc),
                                           durable_replace)

        database.backup(backup, publish_restore_point)
        journal('platform', sha, 'backed_up')
        reauthorize('platform', sha, run_id, attempt)
        for path, _, after in texts:
            rewrite(path, after)
    except BaseException:
        rollback_platform(sha, current, texts, previous_image, database, None)
        raise

    migrate_and_activate_platform(sha, run_id, attempt, texts, previous_image, info['Id'], database, backup)


def resume_platform(sha, run_id, attempt, pending):
    def read_before(path):
        saved = platform_before(sha, path)
        if path.name == 'gateway.env' and not saved.exists():
            # Only gateways with GATEWAY_VERSION were rewritten and saved.
            return path.read_text()
        return saved.read_text()

    texts = portal_texts(sha, read=read_before)
    if any(path.read_text() != after for path, _, after in texts):
        raise ValueError('retained Portal configuration differs from the staged release')
    backup = STATE / (sha + '-platform.base.tar')
    if pending['restore_required'] is not True or pending['backup'] != backup.name or not backup.is_file():
        raise ValueError('retained Portal restore point is missing')
    info = inspect_image(portal_image(sha))
    if info['Id'] != pending['platform_image'] or info['Architecture'] != 'arm64' or \
            info['Config']['Labels'].get(REVISION) != sha:
        raise ValueError('retained Portal candidate image differs')
    for _, tag in re.findall(PORTAL_IMAGE_LINE, texts[0][1]):
        if inspect_image(tag)['Id'] != pending['previous_image']:
            raise ValueError('predecessor tag no longer points to the retained image')

    maintenance.await_window()
    compose = portal_compose()
    maintenance.check_worker_rollback_environment(compose, 'portal-worker')
    maintenance.edge_preflight(run, in_maintenance=True)
    database = platform_database()
    if database.container != pending['database']:
        raise ValueError('retained Portal database container differs')
    if not display_name_snapshot(database):
        raise ValueError('retained display-name snapshot is missing')
    stop_platform(compose)
    reauthorize('platform', sha, run_id, attempt)
    # Before worker startup and at activation.
    require_api_capacity(2)
    if not maintenance.window_open():
        raise ValueError('Platform maintenance window closed before deployment could resume')
    # The deployment lock is held. The published journal and database have
    # just been verified, so discard any unpublished update from a crashed run.
    (STATE / 'platform-pending.json.actions-next').unlink(missing_ok=True)
    migrate_and_activate_platform(sha, run_id, attempt, texts, pending['previous_image'],
                                  pending['platform_image'], database, backup)


def migrate_and_activate_platform(sha, run_id, attempt, texts, previous_image, image_id, database, backup):
    compose = portal_compose()
    journal('platform', sha, 'migrating', restore_required=True)
    try:
        run(compose + ['run', '--rm', '-T', '--no-deps', '--name', PORTAL_MIGRATION,
                       'portal', 'migrate'], timeout=300)
    except subprocess.CalledProcessError as error:
        # An uncertain exit or an unavailable database leaves the migrating
        # journal intact for recovery. Never restore while migration might run.
        if migration_container():
            raise
        if display_name_snapshot(database):
            journal('platform', sha, DISPLAY_NAME_RECONCILIATION)
            raise DisplayNameReconciliationRequired() from error
        rollback_platform(sha, compose, texts, previous_image, database, backup)
        raise

    try:
        journal('platform', sha, 'migrated')
        run(compose + SIGNUP_CHECK, timeout=120)
        up = compose + ['up', '-d', '--no-deps', '--no-build', '--pull', 'never']
        run(up + ['portal', 'portal-gateway'], timeout=120)
        wait_platform(image_id, with_worker=False)
        reauthorize('platform', sha, run_id, attempt)
        run(up + ['portal-worker'], timeout=120)
        deadline = time.monotonic() + RELEASE_TIMEOUT
        wait_platform(image_id, authorize=lambda deadline: reauthorize(
            'platform', sha, run_id, attempt, deadline=deadline), deadline=deadline)
        journal('platform', sha, 'activating')
        remaining(deadline)
    except BaseException:
        rollback_platform(sha, compose, texts, previous_image, database, backup)
        raise

    # Edge activation can admit live writes even if Docker loses the reply.
    # After the durable activating phase, recovery must complete forward.
    maintenance.edge_maintenance(run, False)
    journal('platform', sha, 'ready', restore_required=False)
    pending = STATE / 'platform-pending.json'
    atomic(STATE / 'platform-current.json', pending.read_text())
    atomic(STATE / (sha + '-platform.json'), json.dumps({'component': 'platform', 'sha': sha, 'ready': True}))
    pending.unlink()
    print('platform_ready=true', flush=True)


def inspect_image(image):
    return json.loads(run(['docker', 'image', 'inspect', image], output=True))[0]


def exclusive(path):
    return os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600), 'wb')


def receive_artifact(sha, run_id, artifact_id, stream, path):
    """Store the streamed artifact zip and prove it is the qualified run's upload."""
    digest, size = hashlib.sha256(), 0
    with exclusive(path) as out:
        while chunk := stream.read(CHUNK):
            size += len(chunk)
            if size > IMAGE_ZIP_LIMIT:
                raise ValueError('Game image artifact exceeds the size limit')
            digest.update(chunk)
            out.write(chunk)
        out.flush()
        os.fsync(out.fileno())
    artifact = api(REPOS['game'] + '/actions/artifacts/' + str(artifact_id))
    workflow = artifact.get('workflow_run') or {}
    expected = {'id': artifact_id, 'name': 'oteryn-game-image-' + sha, 'expired': False,
                'digest': 'sha256:' + digest.hexdigest()}
    if any(artifact.get(key) != value for key, value in expected.items()) \
            or workflow.get('id') != run_id or workflow.get('head_sha') != sha:
        raise ValueError('Game image artifact differs from the qualified run upload')


def unpack_image(archive_path, path, image):
    """Extract the single image.tar and refuse any other tag in it."""
    with zipfile.ZipFile(archive_path) as archive:
        members = archive.infolist()
        if [member.filename for member in members] != ['image.tar'] or members[0].file_size > IMAGE_TAR_LIMIT:
            raise ValueError('Game image artifact must hold only image.tar')
        copied = 0
        with archive.open(members[0]) as source, exclusive(path) as out:
            while chunk := source.read(CHUNK):
                copied += len(chunk)
                if copied > IMAGE_TAR_LIMIT:
                    raise ValueError('Game image artifact exceeds the size limit')
                out.write(chunk)
            out.flush()
            os.fsync(out.fileno())
    # `docker load` applies every tag named in the archive; one foreign tag
    # could replace another local image, such as the Platform's.
    with tarfile.open(path) as layout:
        manifest = layout.extractfile('manifest.json')
        entries = json.load(manifest) if manifest else None
    if not isinstance(entries, list) or len(entries) != 1 or entries[0].get('RepoTags') != [image]:
        raise ValueError('Game image archive must carry exactly its qualified tag')


def load_image(sha, run_id, artifact_id, stream):
    image = 'oteryn-game:' + sha + '-arm64'
    archive, tarball = STATE / (sha + '-game-image.zip'), STATE / (sha + '-game-image.tar')
    # The deployment lock is held: a leftover is an aborted transfer of this host.
    for path in (archive, tarball):
        path.unlink(missing_ok=True)
    try:
        receive_artifact(sha, run_id, artifact_id, stream, archive)
        unpack_image(archive, tarball, image)
        run(['docker', 'load', '--input', str(tarball)])
    finally:
        for path in (archive, tarball):
            path.unlink(missing_ok=True)
    info = inspect_image(image)
    if image not in (info.get('RepoTags') or []) or info['Architecture'] != 'arm64' \
            or (info['Config'].get('Labels') or {}).get(REVISION) != sha:
        raise ValueError('Game image provenance differs')
    return image, info


def game_schema_create(statement):
    run(['docker', 'compose', '-f', str(ROOT / 'game-db.compose.yml'), 'exec', '-T', 'postgres',
         'gosu', 'postgres', 'psql', '-XqAt', '-v', 'ON_ERROR_STOP=1', '-d', 'oteryn_game', '-c',
         statement + ' CREATE ON SCHEMA public ' + ('TO' if statement == 'GRANT' else 'FROM')
         + ' oteryn_game_control'])


def game_migrate(override):
    # Game migrations hand Control-issued objects to oteryn_game_control
    # (ALTER ... OWNER TO), which needs Control's CREATE on the schema. Control
    # holds it only while migrate runs; ownership already transferred stays.
    game_schema_create('GRANT')
    try:
        run(['docker', 'compose', '-f', str(ROOT / 'game-db.compose.yml'), '-f', str(override),
             'run', '--rm', '-T', '--no-deps', 'migrate'])
    finally:
        game_schema_create('REVOKE')


GAME_CONTAINER = 'oteryn-oracle-runtime-game-1'
GAME_UNIT = 'oteryn-game.service'


def prepared_game_release(sha):
    pending = STATE / 'game-pending.json'
    if not pending.exists():
        return None
    record = json.loads(pending.read_text())
    if record['component'] != 'game' or record['sha'] != sha or record['phase'] != 'prepared':
        raise ValueError('retained release requires explicit reconciliation')
    return record


def stop_game_for_migration(previous_cycle):
    try:
        run(['systemctl', 'stop', GAME_UNIT], timeout=95)
    except subprocess.TimeoutExpired:
        # The stop job may have completed after the client lost its response.
        pass
    deadline = time.monotonic() + RELEASE_TIMEOUT
    while time.monotonic() < deadline:
        try:
            unit = run(['systemctl', 'show', '--property=ActiveState', '--value', GAME_UNIT],
                       output=True, timeout=remaining(deadline)).strip()
            current = inspect_with_deadline('container', GAME_CONTAINER, deadline)
            stopped = current['State']['Running'] is False and not current['State'].get('Restarting')
            cycle = current['Config']['Labels']['io.oteryn.launch-cycle']
        except (OSError, subprocess.SubprocessError, ValueError, TypeError, KeyError, IndexError):
            pass
        else:
            if cycle != previous_cycle:
                raise ValueError('stopped Game differs from prepared predecessor; migration refused')
            if unit == 'inactive':
                if not stopped:
                    raise ValueError('old Game is still running; migration refused')
                return
        time.sleep(min(1, max(0, deadline - time.monotonic())))
    raise ValueError('could not verify old Game stopped; migration refused')


def game_deploy(sha, run_id, attempt, artifact_id, stream):
    prepared = prepared_game_release(sha)
    image, info = load_image(sha, run_id, artifact_id, stream)
    reauthorize('game', sha, run_id, attempt)
    # Existing configuration, content, custody and durable controller stay intact.
    path = ROOT / 'game-runtime.compose.yml'
    before = path.read_text()
    changed, count = re.subn(r'(?m)^(    image:) oteryn-game:[^\n]+$', r'\1 ' + image, before)
    if count != 2:
        raise ValueError('expected exactly Game and ops image declarations')

    controller = ROOT / 'state/game-controller'
    pending = STATE / 'game-pending.json'
    snapshot = STATE / (sha + '-game.compose.before')
    override = STATE / (sha + '-game-migrate.json')
    if prepared is None:
        status('game')
        run(['systemctl', 'start', 'oteryn-game-backup.service'])
        reauthorize('game', sha, run_id, attempt)
        # Before migration and at launch.
        require_api_capacity(2)
        previous = json.loads((controller / 'current.json').read_text())
        if previous['phase'] != 'ready' or (controller / 'reconciliation-required').exists():
            raise ValueError('Game predecessor changed during preparation')
        pending.with_name(pending.name + '.actions-next').unlink(missing_ok=True)
        journal('game', sha, 'prepared', image=info['Id'], previous_cycle=previous['cycle'])
        previous_cycle = previous['cycle']
    else:
        # Before migration and at launch.
        require_api_capacity(2)
        previous_cycle = prepared['previous_cycle']
        previous = json.loads((controller / 'current.json').read_text())
        if (prepared['image'] != info['Id'] or previous['cycle'] != previous_cycle
                or previous['phase'] != 'ready' or (controller / 'reconciliation-required').exists()):
            raise ValueError('prepared Game image or predecessor differs; reconciliation required')

    # The deployment lock excludes a live writer. The retained prepared phase
    # proves an unfinished temp file could not have authorized migration.
    for path_to_write in (pending, snapshot, override):
        path_to_write.with_name(path_to_write.name + '.actions-next').unlink(missing_ok=True)
    if snapshot.exists():
        if snapshot.read_text() != before:
            raise ValueError('Game Compose differs from prepared snapshot; reconciliation required')
    else:
        atomic(snapshot, before)
    atomic(override, json.dumps({'services': {'migrate': {'image': image}}}))
    stop_game_for_migration(previous_cycle)
    reauthorize('game', sha, run_id, attempt)
    journal('game', sha, 'schema_unknown')
    game_migrate(override)
    journal('game', sha, 'schema_known')
    deadline = time.monotonic() + RELEASE_TIMEOUT
    reauthorize('game', sha, run_id, attempt, deadline=deadline)
    atomic(path, changed)
    # systemd can start the supervisor independently after a reboot. Only a
    # fresh authorization in this boot may admit a pending candidate.
    journal('game', sha, 'launching', launch_boot=Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
            launch_deadline=deadline)
    remaining(deadline)
    try:
        run(['systemctl', 'start', GAME_UNIT], timeout=deadline - time.monotonic())
    except subprocess.TimeoutExpired:
        # The caller verifies the running image and new ready incarnation.
        pass
    return {GAME_CONTAINER: info['Id']}


def main():
    os.umask(0o077)
    if os.geteuid() != 0:
        raise ValueError('host root required')
    component = sys.argv[1] if len(sys.argv) == 2 else ''
    action, sha, run_id, attempt, artifact = parse(component, os.environ.get('SSH_ORIGINAL_COMMAND', ''))
    STATE.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (STATE / 'deployment.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if action == 'deploy':
            prepared = prepared_game_release(sha) if component == 'game' else None
            pending = STATE / 'platform-pending.json'
            if component == 'platform' and pending.exists():
                record = json.loads(pending.read_text())
                if record['sha'] == sha and record['phase'] in (DISPLAY_NAME_RECONCILIATION, 'migrating'):
                    reauthorize(component, sha, run_id, attempt)
                    resume_platform(sha, run_id, attempt, record)
                    return
                raise ValueError('retained release requires explicit reconciliation')
            receipt = STATE / (sha + '-' + component + '.json')
            reauthorize(component, sha, run_id, attempt)
            if receipt.exists():
                if prepared is not None:
                    raise ValueError('retained release requires explicit reconciliation')
                verify_current_release(component, sha)
                status(component)
                return
            if component == 'platform':
                directory = source(component, sha)
                # Recheck after the source transfer. platform_deploy reauthorizes
                # again after the image transfer, before any effect.
                qualify(component, sha)
                platform_deploy(directory, sha, run_id, attempt, artifact, sys.stdin.buffer)
                return
            else:
                # game_deploy re-qualifies after the transfer, before any effect.
                images = game_deploy(sha, run_id, attempt, artifact, sys.stdin.buffer)
            deadline = time.monotonic() + 180
            while time.monotonic() < deadline:
                try:
                    status(component, allow_pending=True, deadline=deadline)
                    if any(inspect_with_deadline('container', name, deadline)['Image'] != identity for name, identity in images.items()):
                        raise ValueError('running image differs from qualified build')
                    if component == 'game':
                        before = json.loads((STATE / 'game-pending.json').read_text())
                        after = json.loads((ROOT / 'state/game-controller/current.json').read_text())
                        if before['previous_cycle'] == after['cycle']:
                            raise ValueError('Game incarnation did not advance')
                    break
                except (OSError, ValueError, subprocess.SubprocessError, TypeError, KeyError, IndexError):
                    time.sleep(min(2, max(0, deadline - time.monotonic())))
            else:
                raise ValueError('deployment readiness deadline exceeded')
            journal(component, sha, 'ready')
            pending = STATE / (component + '-pending.json')
            atomic(STATE / (component + '-current.json'), pending.read_text())
            atomic(STATE / (sha + '-' + component + '.json'), json.dumps({'component': component, 'sha': sha, 'ready': True}))
            pending.unlink()
        else:
            status(component)


if __name__ == '__main__':
    try:
        main()
    except Exception as error:
        # Captured command output may contain private operational data. Keep it
        # host-private; SSH/GitHub receives only the exception class.
        if STATE.is_dir():
            with (STATE / ('failure-' + str(time.time_ns()) + '.log')).open('x') as log:
                traceback.print_exc(file=log)
                command_error = error.__cause__ if isinstance(error, DisplayNameReconciliationRequired) else error
                if isinstance(command_error, subprocess.CalledProcessError):
                    log.write(command_error.stdout or '')
                    log.write(command_error.stderr or '')
        print('oracle_operation_failed=' + type(error).__name__, file=sys.stderr)
        sys.exit(1)
