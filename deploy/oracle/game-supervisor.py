#!/usr/bin/env python3
"""Supervise Docker incarnations through shipped durable Game ops commands.

An uncertain registration without its receipt stops for explicit reconciliation.
No spent launch authorization is replayed by Docker or systemd.
"""
from contextlib import contextmanager
import errno
import fcntl
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import signal
import socket
import ssl
import stat
import subprocess
import sys
import tempfile
import time
import tomllib
import uuid

# Unset is the only node of a production host. '2' is the second node of a test host
# (README, "A second Game node"), with its own state, files, container and unit.
INSTANCE = os.environ.get('OTERYN_GAME_INSTANCE', '')
SUFFIX = '-2' if INSTANCE == '2' else ''
ROOT = Path('/opt/oteryn-oracle/state/game-controller' + SUFFIX)
BASE = Path('/opt/oteryn-game' + SUFFIX)
NODE = BASE / 'node/node.toml'
COMPOSE = ['docker', 'compose', '-f', '/opt/oteryn-oracle/game-runtime.compose.yml']
if SUFFIX:
    # The overlay changes the project, so both nodes take the image from one file.
    COMPOSE += ['-f', '/opt/oteryn-oracle/game-runtime-2.compose.yml']
CONTAINER = f'oteryn-oracle-runtime{SUFFIX}-game-1'
UNIT = f'oteryn-game{SUFFIX}.service'
INSIDE = '/srv/oteryn/game'
REPORT = '/srv/oteryn/game-ops/report.toml'
STOP = False
STOP_DEADLINE = None
# Leave time to exit before oteryn-game.service's TimeoutStopSec=90.
SHUTDOWN_BUDGET = 85
UUID = r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}'
STEP_WAIT_ENV = 'OTERYN_STEP_WAIT_RECEIPTS'
CERTIFICATE_PENDING = 'gameplay-tls-restart-pending'
CERTIFICATES = Path('/var/lib/docker/volumes/oteryn-oracle-edge_caddy_data/_data/caddy/certificates')
# The second node has no default name: it must never take the certificate of the first.
HOST_SETTING, HOST_DEFAULT = (('OTERYN_EDGE_GAME2_HOST', '') if SUFFIX
                              else ('OTERYN_EDGE_GAME_HOST', 'game.oteryn.com'))
GAME_HOST = os.environ.get(HOST_SETTING, HOST_DEFAULT)
HOST_RE = re.compile(r'(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}')
# Optional <IPv4 address>:<port> of the portal's mTLS listener. Unset means no check.
PORTAL_LISTENER = os.environ.get('OTERYN_GAME_PORTAL_LISTENER', '')
PORTAL_TIMEOUT = 120
PROBE_TIMEOUT = 5
RECEIPT_TIMEOUT = 180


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


def invoke(args, *, check=True, timeout=180):
    result = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                            timeout=timeout, text=True)
    if check and result.returncode:
        raise RuntimeError('command failed: ' + args[0])
    return result


class GameInspectionError(RuntimeError):
    pass


def container_ids(name):
    try:
        result = invoke(['docker', 'container', 'ls', '--all', '--quiet', '--filter', f'name=^/{name}$'],
                        check=False, timeout=PROBE_TIMEOUT)
    except (OSError, subprocess.SubprocessError, UnicodeError):
        raise GameInspectionError('could not list Docker containers') from None
    if result.returncode:
        raise GameInspectionError('could not list Docker containers')
    return result.stdout.strip()


def inspect():
    try:
        result = invoke(['docker', 'container', 'inspect', CONTAINER],
                        check=False, timeout=PROBE_TIMEOUT)
        if result.returncode:
            # Only a successful listing that includes stopped containers can confirm absence.
            if not container_ids(CONTAINER):
                return None
            raise GameInspectionError('Docker did not confirm Game container absence')
        current, = json.loads(result.stdout)
        if not isinstance(current['State']['Running'], bool) \
                or not isinstance(current['Id'], str) or not current['Id'] \
                or not isinstance(current['Config']['Labels'], dict):
            raise ValueError('invalid container state')
    except (OSError, subprocess.SubprocessError, ValueError, TypeError, KeyError):
        raise GameInspectionError('could not determine Game container state') from None
    return current


def save(state):
    atomic(ROOT / 'current.json', json.dumps(state, sort_keys=True).encode())


def ops_name(state, operation):
    return 'oteryn-oracle-' + operation + '-' + state['cycle']


def ops(state, *args):
    check_shutdown()
    name = ops_name(state, args[0])
    try:
        result = invoke(COMPOSE + ['run', '--rm', '-T', '--no-deps',
                                   '--name', name, 'ops', *args], check=False)
    except (OSError, subprocess.TimeoutExpired, UnicodeError):
        # The Docker client may be gone while its one-off container is still working.
        return None
    # Ops prints fixed diagnostics/receipts, never credential or launch bytes.
    fd = os.open(ROOT / (state['cycle'] + '.log'),
                 os.O_WRONLY | os.O_APPEND | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'a') as log:
        log.write(result.stdout)
        log.flush()
        os.fsync(log.fileno())
    if result.returncode and args[1] == 'reconcile':
        # A late Docker request can still own the name after an earlier timeout.
        try:
            if container_ids(name):
                return None
        except GameInspectionError:
            return None
    return result


def wait_ops(state, operation):
    while not STOP:
        try:
            if not container_ids(ops_name(state, operation)):
                return True
        except GameInspectionError:
            pass
        pause(1)
    return False


def resolve_ops(state, operation, file, mutate, reconcile, reason):
    path = BASE / 'state' / file
    if state.get('ops_attempted'):
        if not wait_ops(state, operation):
            return False
        if not path.exists():
            fail(reason)
    else:
        # An interrupted controller must consult the invocation and file before
        # attempting an operation that may already have committed remotely.
        state['ops_attempted'] = True
        save(state)
        if not path.exists():
            try:
                result = ops(state, operation, *mutate())
            except ShutdownRequested:
                # Nothing was invoked, so the next start may issue it afresh.
                state.pop('ops_attempted', None)
                save(state)
                raise
            if result is not None and result.returncode == 0:
                if operation == 'assignment' and 'assignment=absent' in result.stdout:
                    fail(reason)
                return True
            if not wait_ops(state, operation):
                return False
            if not path.exists():
                fail(reason)

    for _ in range(2):
        if STOP:
            return False
        result = ops(state, operation, *reconcile)
        if result is not None:
            if result.returncode or (operation == 'assignment' and 'assignment=absent' in result.stdout):
                fail(reason)
            return True
        if not wait_ops(state, operation):
            return False
    fail(reason)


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
    certificates = list(CERTIFICATES.glob(f'*/{GAME_HOST}/{GAME_HOST}.crt'))
    if len(certificates) != 1:
        raise RetryableGameError(f'expected one managed {GAME_HOST} certificate')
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
                         '-verify_hostname', GAME_HOST, str(cert)], check=False, timeout=10)
        if verify.returncode:
            raise RetryableGameError('Game certificate hostname or validity check failed')


def pair_digest(pair):
    return hashlib.sha256(b''.join(hashlib.sha256(data).digest() for data in pair)).hexdigest()


def copy_certificate(*, launch=False):
    """Reconcile both files under the certificate lock and return any pending generation.

    A launch may fall back to the installed pair while Caddy's files are unusable.
    """
    try:
        pair = caddy_pair()
        validate_pair(pair)
    except (RetryableGameError, OSError, subprocess.SubprocessError) as error:
        if not launch:
            raise RetryableGameError('Caddy certificate unavailable: ' + str(error)) from None
        try:
            pair = installed_pair()
            validate_pair(pair)
        except (RetryableGameError, OSError, subprocess.SubprocessError) as installed_error:
            raise RetryableGameError('no usable Game certificate: ' + str(installed_error)) from None
        print('oracle_game_using_installed_certificate: ' + str(error), file=sys.stderr, flush=True)
    try:
        updates = [(target, data) for target, old, data in zip(certificate_paths(), installed_pair(), pair)
                   if old != data]
        refresh = certificate_refresh_state()
        digest = pair_digest(pair)
        restart_marker = ROOT / CERTIFICATE_PENDING
        if refresh and ':' not in refresh['generation'] and not updates and not restart_marker.exists():
            # Keep a pending legacy generation until its retained launch acknowledges it.
            if not refresh['pending']:
                refresh['generation'] += ':' + digest
                atomic(ROOT / 'certificate-refresh.json', json.dumps(refresh).encode())
        elif (refresh is None or refresh['generation'].partition(':')[2] != digest
              or (updates and not refresh['pending']) or restart_marker.exists()):
            # Persist the restart intent before touching either file.
            refresh = dict(generation=uuid.uuid4().hex + ':' + digest, pending=True)
            atomic(ROOT / 'certificate-refresh.json', json.dumps(refresh).encode())
            restart_marker.unlink(missing_ok=True)
        for target, data in updates:
            atomic(target, data, 1001)
    except OSError as error:
        raise RetryableGameError('could not publish Game certificate: ' + str(error)) from None
    return refresh['generation'] if refresh['pending'] else None


def acknowledge_certificate(generation):
    """Acknowledge a ready launch under the certificate lock."""
    if generation is None or certificate_refresh_state() != dict(generation=generation, pending=True):
        return
    if ':' not in generation:
        pair = installed_pair()
        if not all(pair):
            return
        generation += ':' + pair_digest(pair)
    receipt = dict(generation=generation, pending=False)
    atomic(ROOT / 'certificate-refresh.json', json.dumps(receipt).encode())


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


def pause(seconds):
    # The supervisor's own waits; subprocess shares the time module, so tests replace this.
    time.sleep(seconds)


def request_stop(*_):
    global STOP, STOP_DEADLINE
    if not STOP:
        STOP = True
        STOP_DEADLINE = time.monotonic() + SHUTDOWN_BUDGET


class ShutdownRequested(Exception):
    pass


def check_shutdown():
    # A durable Game operation never starts after the unit was asked to stop.
    if STOP:
        raise ShutdownRequested


class RetryableStopError(RetryableGameError):
    pass


def stop_game():
    verify = ['docker', 'container', 'ls', '--quiet', '--filter', f'name=^/{CONTAINER}$']
    deadline = STOP_DEADLINE if STOP else time.monotonic() + SHUTDOWN_BUDGET
    reason = 'could not verify the Game container stopped'
    while (remaining := deadline - time.monotonic()) > 0:
        # Keep Docker's graceful stop period and reserve time to verify or retry.
        if remaining > 5:
            try:
                subprocess.run(['docker', 'stop', '-t', '60', CONTAINER],
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                               timeout=min(70, remaining - 5))
            except (OSError, subprocess.SubprocessError):
                # The stop can time out after Docker has already stopped the container.
                pass
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        try:
            running = subprocess.run(
                verify,
                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=min(5, remaining), check=True,
            )
        except (OSError, subprocess.SubprocessError):
            reason = 'could not verify the Game container stopped'
        else:
            if not running.stdout.strip():
                return
            reason = 'Game container is still running after stop'
        pause(min(1, max(0, deadline - time.monotonic())))
    raise RetryableStopError(reason)


def portal_address():
    host, _, port = PORTAL_LISTENER.partition(':')
    if not re.fullmatch(r'[1-9][0-9]{0,4}', port) or int(port) > 65535:
        raise ValueError('invalid port')
    return str(ipaddress.IPv4Address(host)), int(port)


def portal_answers():
    # The relay of a test host accepts TCP while the portal behind it is still down,
    # so only a TLS handshake counts. Nothing is sent, so the certificate is not judged;
    # Game verifies it with its own trust root.
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    context.check_hostname = False
    context.verify_mode = ssl.CERT_NONE
    try:
        with socket.create_connection(portal_address(), PROBE_TIMEOUT) as connection, \
                context.wrap_socket(connection):
            return True
    except OSError:
        return False


def wait_portal():
    """Wait for the portal while no launch authorization is spent; False when stopping.

    Game without the portal exits before it registers, and its authorization is lost.
    """
    if not PORTAL_LISTENER:
        return True
    deadline = time.monotonic() + PORTAL_TIMEOUT
    waiting = False
    while not STOP:
        if portal_answers():
            return True
        if time.monotonic() >= deadline:
            raise RetryableGameError(f'portal listener {PORTAL_LISTENER} does not answer;'
                                     ' Game not launched, no launch authorization spent')
        if not waiting:
            print(f'oracle_game_waiting_for_portal: {PORTAL_LISTENER}', file=sys.stderr, flush=True)
            waiting = True
        pause(1)
    return False


def matches_cycle(current, state):
    return current is not None and current['Config']['Labels'].get('io.oteryn.launch-cycle') == state['cycle']


def cycle_logs(current):
    try:
        result = invoke(['docker', 'logs', '--tail', '500', current['Id']],
                        check=False, timeout=PROBE_TIMEOUT)
    except (OSError, subprocess.SubprocessError, ValueError):
        raise GameInspectionError('could not read Game container logs') from None
    if result.returncode:
        raise GameInspectionError('could not read Game container logs')
    return result.stdout


def observe_receipt(state, *, registration):
    deadline = time.monotonic() + RECEIPT_TIMEOUT
    while not STOP:
        try:
            current = inspect()
            if STOP:
                return
            if not matches_cycle(current, state):
                fail('launch container identity differs; reconcile the retained cycle')
            if not registration and not current['State']['Running']:
                fail('assigned node stopped before readiness; retain receipts for reconciliation')
            # Read by ID so a name reused between inspect and logs cannot supply a receipt.
            logs = cycle_logs(current)
            if STOP:
                return
        except GameInspectionError as error:
            print('oracle_game_supervisor_observation_retry: ' + str(error), file=sys.stderr, flush=True)
        else:
            yield current, logs
            if time.monotonic() >= deadline:
                fail('registered receipt deadline exceeded; reconcile before another launch' if registration
                     else 'assigned node readiness deadline exceeded')
        pause(1)


def wait_registration(state):
    for current, logs in observe_receipt(state, registration=True):
        match = re.search(r'event=registered .*?node_id=(' + UUID + r') registration_revision=([1-9][0-9]*)', logs)
        if match:
            state.update(node_id=match[1], revision=match[2], phase='assigning')
            state.pop('launch_attempted', None)
            save(state)
            return True
        if not current['State']['Running'] and current['State'].get('Status') != 'created':
            fail('node exited without a registered receipt; reconcile the registration gap')
    return False


def wait_launched(state):
    deadline = time.monotonic() + RECEIPT_TIMEOUT
    while not STOP:
        try:
            current = inspect()
        except GameInspectionError:
            pass
        else:
            if matches_cycle(current, state):
                return True
            if time.monotonic() >= deadline:
                fail('launch outcome unresolved; reconcile the retained cycle')
        pause(1)
    return False


def require_release_launch():
    try:
        pending = json.loads((ROOT.parent / 'actions/game-pending.json').read_text())
    except FileNotFoundError:
        return
    if pending['phase'] == 'ready':
        return
    if pending['phase'] == 'launching':
        boot = Path('/proc/sys/kernel/random/boot_id').read_text().strip()
        if pending['launch_boot'] == boot and time.monotonic() < pending['launch_deadline']:
            return
    raise RuntimeError('pending Game deployment requires explicit reconciliation')


def resolve_assignment(state, baseline):
    request = 'assign-oracle-' + state['cycle'] + '.json'
    common = ['--report-config', REPORT, '--node-config', INSIDE + '/node/node.toml']
    return resolve_ops(
        state, 'assignment', request,
        lambda: ['replace', *common, '--request', request, '--node-identity', baseline['node_identity'],
                 '--world', baseline['world_id'], '--channel', baseline['channel_id'],
                 '--node-id', state['node_id'], '--revision', state['revision']],
        ['reconcile', *common, '--request', request],
        'assignment/report unresolved; reconcile its exact retained request',
    )


def next_cycle(previous):
    cycle = uuid.uuid4().hex
    return dict(cycle=cycle, previous=previous, launch='launch-oracle-' + cycle + '.json', phase='authorizing')


def start(state, baseline, certificate_generation=None):
    if STOP:
        return
    os.environ['OTERYN_GAME_CYCLE'] = state['cycle']
    if state['phase'] == 'authorizing':
        if not wait_portal():
            return
        if not resolve_ops(
            state, 'authorization', state['launch'],
            lambda: ['issue', '--file', state['launch'], '--binding', 'oracle-' + state['cycle'],
                     '--supersedes', state['previous']],
            ['reconcile', '--file', state['launch']],
            'launch authorization unresolved; retain and reconcile its exact file',
        ):
            return
        fd = os.open(NODE, os.O_RDONLY | os.O_NOFOLLOW)
        with os.fdopen(fd) as source:
            document = source.read()
        document, count = re.subn(r'(?m)^authorization_file = ".*"$',
                                 'authorization_file = "' + INSIDE + '/state/' + state['launch'] + '"', document)
        if count != 1:
            fail('node must name exactly one authorization file')
        atomic(NODE, document.encode(), 1001)
        state['phase'] = 'starting'
        state.pop('ops_attempted', None)
        save(state)
    if STOP:
        return
    if state['phase'] == 'starting':
        current = inspect()
        if not matches_cycle(current, state):
            if not state.get('launch_attempted'):
                if not wait_portal():
                    return
                require_release_launch()
                # Game reads the switch once per process, so the marker applies per incarnation.
                os.environ[STEP_WAIT_ENV] = step_wait_receipts()
                print('oracle_game_step_wait_receipts=' + os.environ[STEP_WAIT_ENV], flush=True)
                if STOP:
                    return
                # Record the launch before Compose can spend the authorization.
                state['launch_attempted'] = True
                state['certificate_generation'] = certificate_generation
                save(state)
                try:
                    result = invoke(COMPOSE + ['up', '-d', '--no-deps', '--force-recreate', 'game'], check=False)
                except (OSError, subprocess.TimeoutExpired, UnicodeError):
                    result = None
                if (result is None or result.returncode) and not wait_launched(state):
                    return
            elif not wait_launched(state):
                return
        if not wait_registration(state):
            return
    if STOP:
        return
    if state['phase'] == 'assigning':
        if not resolve_assignment(state, baseline):
            return
        for _, logs in observe_receipt(state, registration=False):
            if re.search(r'readiness.*ready=true', logs):
                state['phase'] = 'ready'
                state.pop('ops_attempted', None)
                save(state)
                # observe_receipt only yields the retained cycle's container.
                acknowledge_certificate(state.pop('certificate_generation', None))
                print('oracle_game_ready node_id=' + state['node_id'], flush=True)
                return


def wait_database():
    deadline = time.monotonic() + 120
    while not STOP:
        budget = deadline - time.monotonic()
        if budget <= 0:
            raise RuntimeError('Game database startup deadline exceeded')
        try:
            # Leave time for stop_game() within the unit's 90-second stop budget.
            db = invoke(['docker', 'inspect', 'oteryn-oracle-game-postgres-1'],
                        check=False, timeout=min(3, budget))
        except (OSError, subprocess.SubprocessError):
            db = None
        if STOP:
            return False
        if db is not None and db.returncode == 0:
            try:
                current, = json.loads(db.stdout)
                if current['State'].get('Health', {}).get('Status') == 'healthy':
                    return True
            except (ValueError, TypeError, KeyError, AttributeError):
                pass
        pause(min(1, max(0, deadline - time.monotonic())))
    return False


def supervise():
    if (ROOT / 'reconciliation-required').exists():
        raise RuntimeError('retained operation requires explicit reconciliation')
    require_release_launch()
    baseline = json.loads((ROOT / 'migration-baseline.json').read_text())
    node = tomllib.loads(NODE.read_text())
    if any(not re.fullmatch(UUID, baseline[k]) for k in ['previous', 'world_id', 'channel_id']):
        raise RuntimeError('invalid migration identity')
    if node['scope']['world_id'] != baseline['world_id'] or node['scope']['channel_id'] != baseline['channel_id']:
        raise RuntimeError('node differs from root-owned migration scope')
    if not wait_database():
        return
    try:
        state = json.loads((ROOT / 'current.json').read_text())
    except FileNotFoundError:
        state = None
    else:
        if not isinstance(state, dict) or state.get('phase') not in ('authorizing', 'starting', 'assigning', 'ready'):
            raise RuntimeError('invalid retained Game phase')
    while not STOP:
        try:
            current = inspect()
        except GameInspectionError as error:
            print('oracle_game_supervisor_inspect_retry: ' + str(error), file=sys.stderr, flush=True)
            pause(3)
            continue
        if STOP:
            break
        if (state and state['phase'] == 'assigning' and current and not current['State']['Running']
                and current['State'].get('Status') == 'exited'):
            if not matches_cycle(current, state):
                fail('assigned container identity differs; reconcile the retained cycle')
            request = BASE / 'state' / ('assign-oracle-' + state['cycle'] + '.json')
            if state.get('ops_attempted') or request.exists():
                if not resolve_assignment(state, baseline):
                    return
            check_shutdown()
            state = next_cycle(state['node_id'])
            save(state)
            pause(3)
            continue
        if state and state['phase'] == 'ready' and current and current['State']['Running']:
            if current['Config']['Labels'].get('io.oteryn.launch-cycle') != state['cycle']:
                fail('running container differs from the retained ready incarnation')
            generation = state.pop('certificate_generation', None)
            if generation is not None:
                with certificate_lock():
                    acknowledge_certificate(generation)
        if state is None or (state['phase'] == 'ready' and (not current or not current['State']['Running'])):
            previous = state['node_id'] if state else baseline['previous']
            state = next_cycle(previous)
            if STOP:
                break
            save(state)
        if state['phase'] != 'ready':
            try:
                # Keep the timer from changing either file while Game loads them.
                with certificate_lock():
                    generation = copy_certificate(launch=True)
                    if not STOP:
                        start(state, baseline, generation)
            except GameInspectionError as error:
                print('oracle_game_supervisor_inspect_retry: ' + str(error), file=sys.stderr, flush=True)
        if not STOP:
            pause(3)


def main():
    if os.geteuid() != 0:
        raise RuntimeError('root required')
    args = sys.argv[1:]
    if args not in ([], ['--refresh-certificate'], ['--ensure-stopped']):
        raise RuntimeError('invalid Game supervisor arguments')
    # Without a known instance even a stop could reach the other node.
    if INSTANCE not in ('', '2'):
        raise RuntimeError('OTERYN_GAME_INSTANCE must be unset or 2')
    # Stopping must work even when the setting is wrong.
    if args != ['--ensure-stopped'] and not HOST_RE.fullmatch(GAME_HOST):
        raise RuntimeError(HOST_SETTING + ' must be a lower-case DNS name')
    if not args and PORTAL_LISTENER:
        try:
            portal_address()
        except ValueError:
            raise RuntimeError('OTERYN_GAME_PORTAL_LISTENER must be <IPv4 address>:<port>') from None
    os.umask(0o077)
    ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    if args == ['--refresh-certificate']:
        with certificate_lock():
            pending = copy_certificate()
        # The new supervisor needs the certificate lock while launching Game.
        if pending is not None:
            invoke(['systemctl', 'try-restart', UNIT], timeout=300)
        return
    if not args:
        signal.signal(signal.SIGTERM, request_stop)
        signal.signal(signal.SIGINT, request_stop)
    fd = os.open(ROOT / 'lock', os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'r+') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if args == ['--ensure-stopped']:
            # A restarted controller waits for retained ops before inspecting their files.
            stop_game()
            return
        try:
            supervise()
        except ShutdownRequested:
            pass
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
