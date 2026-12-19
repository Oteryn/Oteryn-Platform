#!/usr/bin/env python3
"""Supervise Docker incarnations through shipped durable Game ops commands.

An uncertain registration without its receipt stops for explicit reconciliation.
No spent launch authorization is replayed by Docker or systemd.
"""
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import sys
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
STOP_DEADLINE = None
# Leave time to exit before oteryn-game.service's TimeoutStopSec=90.
SHUTDOWN_BUDGET = 85
UUID = r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}'
STEP_WAIT_ENV = 'OTERYN_STEP_WAIT_RECEIPTS'
CERTIFICATE_PENDING = 'gameplay-tls-restart-pending'
CERTIFICATES = Path('/var/lib/docker/volumes/oteryn-oracle-edge_caddy_data/_data/caddy/certificates')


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


def inspect():
    try:
        result = invoke(['docker', 'container', 'inspect', CONTAINER], check=False)
        if result.returncode:
            # Only a successful listing that includes stopped containers can confirm absence.
            containers = invoke(['docker', 'container', 'ls', '--all', '--quiet',
                                 '--filter', f'name=^/{CONTAINER}$'], check=False)
            if containers.returncode == 0 and not containers.stdout.strip():
                return None
            raise GameInspectionError('Docker did not confirm Game container absence')
        current, = json.loads(result.stdout)
        if not isinstance(current['State']['Running'], bool):
            raise ValueError('invalid running state')
    except (OSError, subprocess.SubprocessError, ValueError, TypeError, KeyError):
        raise GameInspectionError('could not determine Game container state') from None
    return current


def save(state):
    atomic(ROOT / 'current.json', json.dumps(state, sort_keys=True).encode())


def ops(state, *args):
    check_shutdown()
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


def copy_certificate():
    """Reconcile both files under the certificate lock and return any pending generation."""
    certificates = list(CERTIFICATES.glob('*/game.oteryn.com/game.oteryn.com.crt'))
    if len(certificates) != 1:
        raise RuntimeError('expected one managed game.oteryn.com certificate')
    cert = certificates[0]
    invoke(['openssl', 'x509', '-in', str(cert), '-noout', '-checkhost', 'game.oteryn.com'], timeout=10)
    invoke(['openssl', 'x509', '-in', str(cert), '-noout', '-checkend', '0'], timeout=10)
    updates = []
    for source, target in [(cert, BASE / 'node/secrets/gameplay.crt'),
                           (cert.with_suffix('.key'), BASE / 'node/secrets/gameplay.key')]:
        if source.is_symlink() or target.is_symlink():
            raise RuntimeError('certificate symlink refused')
        data = source.read_bytes()
        if not target.exists() or target.read_bytes() != data:
            updates.append((target, data))
    refresh = certificate_refresh_state()
    if updates or refresh is None or (ROOT / CERTIFICATE_PENDING).exists():
        # Persist the restart intent before touching either file. The first run
        # also establishes what legacy installations are actually serving.
        refresh = dict(generation=uuid.uuid4().hex, pending=True)
        atomic(ROOT / 'certificate-refresh.json', json.dumps(refresh).encode())
        (ROOT / CERTIFICATE_PENDING).unlink(missing_ok=True)
    for target, data in updates:
        atomic(target, data, 1001)
    return refresh['generation'] if refresh['pending'] else None


def acknowledge_certificate(generation):
    """Acknowledge a ready launch under the certificate lock."""
    if generation is not None and certificate_refresh_state() == dict(generation=generation, pending=True):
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


class RetryableStopError(RuntimeError):
    pass


def stop_game():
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
                ['docker', 'container', 'ls', '--quiet', '--filter', f'name=^/{CONTAINER}$'],
                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=min(5, remaining), check=True,
            )
        except (OSError, subprocess.SubprocessError):
            reason = 'could not verify the Game container stopped'
        else:
            if not running.stdout.strip():
                return
            reason = 'Game container is still running after stop'
        time.sleep(min(1, max(0, deadline - time.monotonic())))
    raise RetryableStopError(reason)


def wait_registration(state):
    for _ in range(180):
        if STOP:
            return False
        current = inspect()
        if STOP:
            return False
        if current is None or current['Config']['Labels'].get('io.oteryn.launch-cycle') != state['cycle']:
            fail('launch container identity differs; reconcile the retained cycle')
        logs = invoke(['docker', 'logs', '--tail', '500', CONTAINER], check=False).stdout
        if STOP:
            return False
        match = re.search(r'event=registered .*?node_id=(' + UUID + r') registration_revision=([1-9][0-9]*)', logs)
        if match:
            state.update(node_id=match[1], revision=match[2], phase='assigning')
            save(state)
            return True
        if not current['State']['Running']:
            fail('node exited without a registered receipt; reconcile the registration gap')
        time.sleep(1)
    fail('registered receipt deadline exceeded; reconcile before another launch')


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


def start(state, baseline, certificate_generation=None):
    if STOP:
        return
    os.environ['OTERYN_GAME_CYCLE'] = state['cycle']
    if state['phase'] == 'authorizing':
        launch = BASE / 'state' / state['launch']
        if launch.exists():
            result = ops(state, 'authorization', 'reconcile', '--file', state['launch'])
        else:
            result = ops(state, 'authorization', 'issue', '--file', state['launch'],
                         '--binding', 'oracle-' + state['cycle'], '--supersedes', state['previous'])
            if STOP:
                return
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
    if STOP:
        return
    if state['phase'] == 'starting':
        current = inspect()
        if current is None or current['Config']['Labels'].get('io.oteryn.launch-cycle') != state['cycle']:
            require_release_launch()
            # Game reads the switch once per process, so the marker applies per incarnation.
            os.environ[STEP_WAIT_ENV] = step_wait_receipts()
            print('oracle_game_step_wait_receipts=' + os.environ[STEP_WAIT_ENV], flush=True)
            if STOP:
                return
            state['certificate_generation'] = certificate_generation
            save(state)
            invoke(COMPOSE + ['up', '-d', '--no-deps', '--force-recreate', 'game'])
        if not wait_registration(state):
            return
    if STOP:
        return
    if state['phase'] == 'assigning':
        request = 'assign-oracle-' + state['cycle'] + '.json'
        common = ['--report-config', REPORT, '--node-config', INSIDE + '/node/node.toml']
        if (BASE / 'state' / request).exists():
            result = ops(state, 'assignment', 'reconcile', *common, '--request', request)
        else:
            result = ops(state, 'assignment', 'replace', *common, '--request', request,
                         '--node-identity', baseline['node_identity'], '--world', baseline['world_id'],
                         '--channel', baseline['channel_id'], '--node-id', state['node_id'],
                         '--revision', state['revision'])
        if STOP:
            return
        if result.returncode and (BASE / 'state' / request).exists():
            result = ops(state, 'assignment', 'reconcile', *common, '--request', request)
        if result.returncode or 'assignment=absent' in result.stdout:
            fail('assignment/report unresolved; reconcile its exact retained request')
        for _ in range(180):
            if STOP:
                return
            current = inspect()
            if STOP:
                return
            logs = invoke(['docker', 'logs', '--tail', '500', CONTAINER], check=False).stdout
            if STOP:
                return
            if current and current['State']['Running'] and re.search(r'readiness.*ready=true', logs):
                state['phase'] = 'ready'
                save(state)
                if current['Config']['Labels'].get('io.oteryn.launch-cycle') == state['cycle']:
                    acknowledge_certificate(state.pop('certificate_generation', None))
                print('oracle_game_ready node_id=' + state['node_id'], flush=True)
                return
            if not current or not current['State']['Running']:
                fail('assigned node stopped before readiness; retain receipts for reconciliation')
            time.sleep(1)
        fail('assigned node readiness deadline exceeded')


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
    for _ in range(120):
        if STOP:
            return
        try:
            # Leave time for stop_game() within the unit's 90-second stop budget.
            db = invoke(['docker', 'inspect', 'oteryn-oracle-game-postgres-1'], check=False, timeout=3)
        except subprocess.TimeoutExpired:
            db = None
        if STOP:
            return
        if db is not None and db.returncode == 0:
            health = json.loads(db.stdout)[0]['State'].get('Health', {})
            if health.get('Status') == 'healthy':
                break
        time.sleep(1)
    else:
        if not STOP:
            raise RuntimeError('Game database startup deadline exceeded')
    if STOP:
        return
    state = json.loads((ROOT / 'current.json').read_text()) if (ROOT / 'current.json').exists() else None
    while not STOP:
        try:
            current = inspect()
        except GameInspectionError as error:
            print('oracle_game_supervisor_inspect_retry: ' + str(error), file=sys.stderr, flush=True)
            time.sleep(3)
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
            cycle = uuid.uuid4().hex
            state = dict(cycle=cycle, previous=previous, launch='launch-oracle-' + cycle + '.json', phase='authorizing')
            if STOP:
                break
            save(state)
        if state['phase'] != 'ready':
            # Keep the timer from changing either file while Game loads them.
            with certificate_lock():
                generation = copy_certificate()
                if not STOP:
                    start(state, baseline, generation)
        if not STOP:
            time.sleep(3)


def main():
    if os.geteuid() != 0:
        raise RuntimeError('root required')
    os.umask(0o077)
    ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    if len(sys.argv) == 2 and sys.argv[1] == '--refresh-certificate':
        with certificate_lock():
            pending = copy_certificate()
        # The new supervisor needs the certificate lock while launching Game.
        if pending is not None:
            invoke(['systemctl', 'try-restart', 'oteryn-game.service'], timeout=300)
        return
    signal.signal(signal.SIGTERM, request_stop)
    signal.signal(signal.SIGINT, request_stop)
    fd = os.open(ROOT / 'lock', os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'r+') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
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
    except Exception as error:
        print('oracle_game_supervisor_stopped: ' + str(error), file=sys.stderr, flush=True)
        return 78
    return 0


if __name__ == '__main__':
    sys.exit(exit_status())
