#!/usr/bin/env python3
"""Supervise Docker incarnations through shipped durable Game ops commands.

An uncertain registration without its receipt stops for explicit reconciliation.
No spent launch authorization is replayed by Docker or systemd.
"""
from contextlib import contextmanager
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import ssl
import stat
import subprocess
import sys
import tempfile
import time
import tomllib
import uuid

ROOT = Path('/opt/oteryn-oracle/state/game-controller')
BASE = Path('/opt/oteryn-game')
NODE = BASE / 'node/node.toml'
COMPOSE = ['docker', 'compose', '-f', '/opt/oteryn-oracle/game-runtime.compose.yml']
CONTAINER = 'oteryn-oracle-runtime-game-1'
INSIDE = '/srv/oteryn/game'
REPORT = '/srv/oteryn/game-ops/report.toml'
STOP = False
UUID = r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}'
STEP_WAIT_ENV = 'OTERYN_STEP_WAIT_RECEIPTS'
GAME_HOST = 'game.oteryn.com'
NEVER_STARTED = '0001-01-01T00:00:00Z'


def atomic(path, data, uid=0):
    """Never follow a service-owned destination or temporary symlink."""
    parent = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    name = '.oracle-' + uuid.uuid4().hex
    try:
        fd = os.open(name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                     0o600, dir_fd=parent)
        with os.fdopen(fd, 'wb') as out:
            os.fchown(out.fileno(), uid, uid)
            out.write(data)
            out.flush()
            os.fsync(out.fileno())
        os.replace(name, path.name, src_dir_fd=parent, dst_dir_fd=parent)
        os.fsync(parent)
    finally:
        os.close(parent)


def invoke(args, *, check=True):
    result = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                            timeout=180, text=True)
    if check and result.returncode:
        raise RuntimeError('command failed: ' + args[0])
    return result


def inspect():
    result = invoke(['docker', 'inspect', CONTAINER], check=False)
    if result.returncode == 0:
        return json.loads(result.stdout)[0]
    diagnostic = [line.lower() for line in result.stdout.splitlines() if line not in ('', '[]')]
    if diagnostic == ['error: no such object: ' + CONTAINER]:
        return None
    raise RetryableGameError('could not inspect the Game container')


def save(state):
    atomic(ROOT / 'current.json', json.dumps(state, sort_keys=True).encode())


def ops(state, *args):
    result = invoke(COMPOSE + ['run', '--rm', '-T', '--no-deps', 'ops', *args], check=False)
    # Ops prints fixed diagnostics/receipts, never credential or launch bytes.
    fd = os.open(ROOT / (state['cycle'] + '.log'),
                 os.O_WRONLY | os.O_APPEND | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'a') as log:
        log.write(result.stdout)
        log.flush()
        os.fsync(log.fileno())
    return result


def fail(reason):
    atomic(ROOT / 'reconciliation-required', (reason + '\n').encode())
    raise RuntimeError(reason)


@contextmanager
def certificate_lock():
    fd = os.open(ROOT / 'certificate-lock', os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'r+') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def certificate_refresh_state():
    try:
        return json.loads((ROOT / 'certificate-refresh.json').read_text())
    except FileNotFoundError:
        return None


class RetryableGameError(RuntimeError):
    pass


def read_certificate_file(path):
    parent = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        try:
            fd = os.open(path.name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
        except OSError as error:
            if error.errno == errno.ELOOP:
                raise RetryableGameError('certificate symlink refused') from None
            raise
        with os.fdopen(fd, 'rb') as source:
            if not stat.S_ISREG(os.fstat(source.fileno()).st_mode):
                raise RetryableGameError('certificate file must be regular')
            return source.read()
    finally:
        os.close(parent)


def caddy_pair():
    directory = Path('/var/lib/docker/volumes/oteryn-oracle-edge_caddy_data/_data/caddy/certificates')
    certificates = list(directory.glob(f'*/{GAME_HOST}/{GAME_HOST}.crt'))
    if len(certificates) != 1:
        raise RetryableGameError('expected one managed game.oteryn.com certificate')
    cert = certificates[0]
    return read_certificate_file(cert), read_certificate_file(cert.with_suffix('.key'))


def certificate_paths():
    return BASE / 'node/secrets/gameplay.crt', BASE / 'node/secrets/gameplay.key'


def installed_pair():
    pair = []
    for path in certificate_paths():
        try:
            pair.append(read_certificate_file(path))
        except FileNotFoundError:
            pair.append(None)
    return tuple(pair)


def validate_pair(pair):
    if not all(pair):
        raise RetryableGameError('Game certificate pair is incomplete')
    # OpenSSL and the TLS context see only the exact captured bytes. Caddy
    # can replace either source pathname independently during renewal.
    with tempfile.TemporaryDirectory(dir=ROOT) as directory:
        cert, key = Path(directory) / 'tls.crt', Path(directory) / 'tls.key'
        cert.write_bytes(pair[0])
        key.write_bytes(pair[1])
        try:
            ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER).load_cert_chain(cert, key, password='')
        except ssl.SSLError:
            raise RetryableGameError('Game certificate and key could not be loaded together') from None
        verify = invoke(['openssl', 'verify', '-partial_chain', '-trusted', str(cert),
                         '-verify_hostname', GAME_HOST, str(cert)], check=False)
        if verify.returncode:
            raise RetryableGameError('Game certificate hostname or validity check failed')


def pair_digest(pair):
    cert, key = pair
    return hashlib.sha256(hashlib.sha256(cert).digest() + hashlib.sha256(key).digest()).hexdigest()


def refresh_pair_digest(refresh):
    return refresh['generation'].partition(':')[2] if refresh else ''


def copy_certificate(*, launch=False):
    """Validate under the certificate lock and record any pending installed pair."""
    try:
        pair = caddy_pair()
        validate_pair(pair)
    except (RetryableGameError, OSError, subprocess.TimeoutExpired) as error:
        if not launch:
            raise RetryableGameError('Caddy certificate unavailable: ' + str(error)) from None
        try:
            pair = installed_pair()
            validate_pair(pair)
        except (RetryableGameError, OSError, subprocess.TimeoutExpired) as installed_error:
            raise RetryableGameError('no usable Game certificate: ' + str(installed_error)) from None
        print('oracle_game_using_installed_certificate: ' + str(error), file=sys.stderr, flush=True)

    digest = pair_digest(pair)
    refresh = certificate_refresh_state()
    try:
        installed = installed_pair()
        if refresh_pair_digest(refresh) != digest or (installed != pair and not refresh['pending']):
            # Persist intent before publishing either file, including when an
            # older script installed matching bytes without a pair receipt.
            # Keep the generation opaque to older supervisors during rollback.
            refresh = dict(generation=uuid.uuid4().hex + ':' + digest, pending=True)
            atomic(ROOT / 'certificate-refresh.json', json.dumps(refresh).encode())
        for target, old, data in zip(certificate_paths(), installed, pair):
            if old != data:
                atomic(target, data, 1001)
    except OSError as error:
        raise RetryableGameError('could not publish Game certificate: ' + str(error)) from None
    return refresh['generation'] if refresh['pending'] else None


def acknowledge_certificate(generation):
    """Acknowledge a ready launch under the certificate lock."""
    if generation is None:
        return
    refresh = certificate_refresh_state()
    if refresh_pair_digest(refresh) and refresh['generation'] == generation and refresh['pending']:
        atomic(ROOT / 'certificate-refresh.json', json.dumps(dict(refresh, pending=False)).encode())


def certificate_restart_pending():
    refresh = certificate_refresh_state()
    if not refresh or not refresh['pending']:
        return False
    try:
        pair = installed_pair()
        if not all(pair) or pair_digest(pair) != refresh_pair_digest(refresh):
            return False
        validate_pair(pair)
    except (RetryableGameError, OSError, subprocess.TimeoutExpired):
        return False
    return True


def step_wait_receipts():
    """Owner marker BASE/run/step-wait-receipts: on only for a regular file of exactly 1 or 1 newline.

    Anything else (absent, symlink, directory, other or extra bytes) keeps Game's default off.
    """
    try:
        fd = os.open(BASE / 'run' / 'step-wait-receipts', os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        return '0'
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            return '0'
        # Read the whole file (bounded): a prefix match must never enable the switch.
        data = b''
        while len(data) <= 2:
            chunk = os.read(fd, 3 - len(data))
            if not chunk:
                break
            data += chunk
    finally:
        os.close(fd)
    return '1' if data in (b'1', b'1\n') else '0'


def request_stop(*_):
    global STOP
    STOP = True


class RetryableStopError(RetryableGameError):
    pass


def stop_game():
    try:
        subprocess.run(['docker', 'stop', '-t', '60', CONTAINER],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=75)
    except (OSError, subprocess.SubprocessError):
        # The stop can time out after Docker has already stopped the container.
        pass
    try:
        running = subprocess.run(
            ['docker', 'container', 'ls', '--quiet', '--filter', f'name=^/{CONTAINER}$'],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=10, check=True,
        )
    except (OSError, subprocess.SubprocessError):
        raise RetryableStopError('could not verify the Game container stopped') from None
    if running.stdout.strip():
        raise RetryableStopError('Game container is still running after stop')


def wait_registration(state):
    for _ in range(180):
        if STOP:
            return False
        current = inspect()
        if not launch_matches(state, current):
            fail('launch container identity differs; reconcile the retained cycle')
        logs = invoke(['docker', 'logs', '--tail', '500', CONTAINER], check=False).stdout
        match = re.search(r'event=registered .*?node_id=(' + UUID + r') registration_revision=([1-9][0-9]*)', logs)
        if match:
            state.update(node_id=match[1], revision=match[2], phase='assigning')
            save(state)
            return True
        if not current['State']['Running']:
            fail('node exited without a registered receipt; reconcile the registration gap')
        time.sleep(1)
    fail('registered receipt deadline exceeded; reconcile before another launch')


def launch_matches(state, current):
    return current is not None and current['Config']['Labels'].get('io.oteryn.launch-cycle') == state['cycle'] \
        and ('launch_container_id' not in state or current.get('Id') == state['launch_container_id'])


def never_started(current):
    status = current['State']
    return status.get('Status') == 'created' and status.get('Running') is False \
        and status.get('StartedAt') == status.get('FinishedAt') == NEVER_STARTED and status.get('Error') == ''


def start(state, baseline):
    os.environ['OTERYN_GAME_CYCLE'] = state['cycle']
    certificate_generation = None
    prepared = False
    if state['phase'] == 'authorizing':
        certificate_generation = copy_certificate(launch=True)
        prepared = True
        if STOP:
            return
        launch = BASE / 'state' / state['launch']
        if launch.exists():
            result = ops(state, 'authorization', 'reconcile', '--file', state['launch'])
        else:
            result = ops(state, 'authorization', 'issue', '--file', state['launch'],
                         '--binding', 'oracle-' + state['cycle'], '--supersedes', state['previous'])
            if result.returncode and launch.exists():
                result = ops(state, 'authorization', 'reconcile', '--file', state['launch'])
        if result.returncode:
            fail('launch authorization unresolved; retain and reconcile its exact file')
        fd = os.open(NODE, os.O_RDONLY | os.O_NOFOLLOW)
        with os.fdopen(fd) as source:
            document = source.read()
        document, count = re.subn(r'(?m)^authorization_file = ".*"$',
                                 'authorization_file = "' + INSIDE + '/state/' + state['launch'] + '"', document)
        if count != 1:
            fail('node must name exactly one authorization file')
        atomic(NODE, document.encode(), 1001)
        state['phase'] = 'starting'
        save(state)
    if state['phase'] == 'starting':
        current = inspect()
        matches = launch_matches(state, current)
        if not matches and ('launch_container_id' in state or 'certificate_generation' in state):
            fail('launch container identity differs; reconcile the retained cycle')
        if not matches or (never_started(current) and 'launch_container_id' not in state):
            if not prepared:
                certificate_generation = copy_certificate(launch=True)
            if STOP:
                return
            if not matches:
                # Create and start are separate so a crash during create can
                # resume the exact container without replaying a start request.
                os.environ[STEP_WAIT_ENV] = step_wait_receipts()
                print('oracle_game_step_wait_receipts=' + os.environ[STEP_WAIT_ENV], flush=True)
                invoke(COMPOSE + ['create', '--force-recreate', 'game'])
                current = inspect()
                if not launch_matches(state, current) or not never_started(current):
                    fail('created container does not prove an unstarted retained launch')
            if STOP:
                return
            state['certificate_generation'] = certificate_generation
            state['launch_container_id'] = current['Id']
            save(state)
            invoke(['docker', 'start', current['Id']])
        if not wait_registration(state):
            return
    if state['phase'] == 'assigning':
        if not launch_matches(state, inspect()):
            fail('assignment container identity differs; reconcile the retained cycle')
        request = 'assign-oracle-' + state['cycle'] + '.json'
        common = ['--report-config', REPORT, '--node-config', INSIDE + '/node/node.toml']
        if (BASE / 'state' / request).exists():
            result = ops(state, 'assignment', 'reconcile', *common, '--request', request)
        else:
            result = ops(state, 'assignment', 'replace', *common, '--request', request,
                         '--node-identity', baseline['node_identity'], '--world', baseline['world_id'],
                         '--channel', baseline['channel_id'], '--node-id', state['node_id'],
                         '--revision', state['revision'])
        if result.returncode and (BASE / 'state' / request).exists():
            result = ops(state, 'assignment', 'reconcile', *common, '--request', request)
        if result.returncode or 'assignment=absent' in result.stdout:
            fail('assignment/report unresolved; reconcile its exact retained request')
        for _ in range(180):
            if STOP:
                return
            current = inspect()
            if not launch_matches(state, current):
                fail('assignment container identity differs; reconcile the retained cycle')
            logs = invoke(['docker', 'logs', '--tail', '500', CONTAINER], check=False).stdout
            if current['State']['Running'] and re.search(r'readiness.*ready=true', logs):
                state['phase'] = 'ready'
                save(state)
                acknowledge_certificate(state.pop('certificate_generation', None))
                print('oracle_game_ready node_id=' + state['node_id'], flush=True)
                return
            if not current['State']['Running']:
                fail('assigned node stopped before readiness; retain receipts for reconciliation')
            time.sleep(1)
        fail('assigned node readiness deadline exceeded')


def supervise():
    if (ROOT / 'reconciliation-required').exists():
        raise RuntimeError('retained operation requires explicit reconciliation')
    baseline = json.loads((ROOT / 'migration-baseline.json').read_text())
    node = tomllib.loads(NODE.read_text())
    if any(not re.fullmatch(UUID, baseline[k]) for k in ['previous', 'world_id', 'channel_id']):
        raise RuntimeError('invalid migration identity')
    if node['scope']['world_id'] != baseline['world_id'] or node['scope']['channel_id'] != baseline['channel_id']:
        raise RuntimeError('node differs from root-owned migration scope')
    for _ in range(120):
        db = invoke(['docker', 'inspect', 'oteryn-oracle-game-postgres-1'], check=False)
        if db.returncode == 0 and json.loads(db.stdout)[0]['State'].get('Health', {}).get('Status') == 'healthy':
            break
        time.sleep(1)
    else:
        raise RuntimeError('Game database startup deadline exceeded')
    signal.signal(signal.SIGTERM, request_stop)
    signal.signal(signal.SIGINT, request_stop)
    state = json.loads((ROOT / 'current.json').read_text()) if (ROOT / 'current.json').exists() else None
    while not STOP:
        current = inspect()
        if state and state['phase'] == 'ready' and current and current['State']['Running']:
            if not launch_matches(state, current):
                fail('running container differs from the retained ready incarnation')
            with certificate_lock():
                acknowledge_certificate(state.pop('certificate_generation', None))
                # The timer only publishes. This controller owns the decision
                # to stop its ready incarnation after any in-flight launch.
                if not STOP and certificate_restart_pending():
                    stop_game()
                    continue
        if state is None or (state['phase'] == 'ready' and (not current or not current['State']['Running'])):
            previous = state['node_id'] if state else baseline['previous']
            cycle = uuid.uuid4().hex
            state = dict(cycle=cycle, previous=previous, launch='launch-oracle-' + cycle + '.json', phase='authorizing')
            save(state)
        if state['phase'] != 'ready':
            # Keep the timer from changing either file while Game loads them.
            with certificate_lock():
                if not STOP:
                    start(state, baseline)
        time.sleep(3)


def main():
    if os.geteuid() != 0:
        raise RuntimeError('root required')
    os.umask(0o077)
    ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    if len(sys.argv) == 2 and sys.argv[1] == '--refresh-certificate':
        with certificate_lock():
            copy_certificate()
        return
    fd = os.open(ROOT / 'lock', os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'r+') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        try:
            supervise()
        finally:
            # Confirm shutdown before releasing controller ownership.
            stop_game()


def exit_status():
    try:
        main()
    except RetryableStopError as error:
        print('oracle_game_supervisor_stop_retry: ' + str(error), file=sys.stderr, flush=True)
        return 1
    except RetryableGameError as error:
        print('oracle_game_supervisor_retry: ' + str(error), file=sys.stderr, flush=True)
        return 1
    except Exception as error:
        print('oracle_game_supervisor_stopped: ' + str(error), file=sys.stderr, flush=True)
        return 78
    return 0


if __name__ == '__main__':
    sys.exit(exit_status())
