#!/usr/bin/env python3
"""Supervise Docker incarnations through shipped durable Game ops commands.

An uncertain registration without its receipt stops for explicit reconciliation.
No spent launch authorization is replayed by Docker or systemd.
"""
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
UUID = r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}'
STEP_WAIT_ENV = 'OTERYN_STEP_WAIT_RECEIPTS'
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
        time.sleep(1)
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
            result = ops(state, operation, *mutate())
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


def copy_certificate():
    directory = Path('/var/lib/docker/volumes/oteryn-oracle-edge_caddy_data/_data/caddy/certificates')
    certificates = list(directory.glob('*/game.oteryn.com/game.oteryn.com.crt'))
    if len(certificates) != 1:
        raise RuntimeError('expected one managed game.oteryn.com certificate')
    cert = certificates[0]
    invoke(['openssl', 'x509', '-in', str(cert), '-noout', '-checkhost', 'game.oteryn.com'])
    invoke(['openssl', 'x509', '-in', str(cert), '-noout', '-checkend', '0'])
    changed = False
    for source, target in [(cert, BASE / 'node/secrets/gameplay.crt'),
                           (cert.with_suffix('.key'), BASE / 'node/secrets/gameplay.key')]:
        if source.is_symlink() or target.is_symlink():
            raise RuntimeError('certificate symlink refused')
        data = source.read_bytes()
        if not target.exists() or target.read_bytes() != data:
            atomic(target, data, 1001)
            changed = True
    return changed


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


class RetryableStopError(RuntimeError):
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
            if not matches_cycle(current, state):
                fail('launch container identity differs; reconcile the retained cycle')
            if not registration and not current['State']['Running']:
                fail('assigned node stopped before readiness; retain receipts for reconciliation')
            # Read by ID so a name reused between inspect and logs cannot supply a receipt.
            logs = cycle_logs(current)
        except GameInspectionError as error:
            print('oracle_game_supervisor_observation_retry: ' + str(error), file=sys.stderr, flush=True)
        else:
            yield current, logs
            if time.monotonic() >= deadline:
                fail('registered receipt deadline exceeded; reconcile before another launch' if registration
                     else 'assigned node readiness deadline exceeded')
        time.sleep(1)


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
        time.sleep(1)
    return False


def start(state, baseline):
    os.environ['OTERYN_GAME_CYCLE'] = state['cycle']
    if state['phase'] == 'authorizing':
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
    if state['phase'] == 'starting':
        current = inspect()
        if not matches_cycle(current, state):
            if not state.get('launch_attempted'):
                # Record the launch before Compose can spend the authorization.
                state['launch_attempted'] = True
                save(state)
                os.environ[STEP_WAIT_ENV] = step_wait_receipts()
                print('oracle_game_step_wait_receipts=' + os.environ[STEP_WAIT_ENV], flush=True)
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
    if state['phase'] == 'assigning':
        request = 'assign-oracle-' + state['cycle'] + '.json'
        common = ['--report-config', REPORT, '--node-config', INSIDE + '/node/node.toml']
        if not resolve_ops(
            state, 'assignment', request,
            lambda: ['replace', *common, '--request', request, '--node-identity', baseline['node_identity'],
                     '--world', baseline['world_id'], '--channel', baseline['channel_id'],
                     '--node-id', state['node_id'], '--revision', state['revision']],
            ['reconcile', *common, '--request', request],
            'assignment/report unresolved; reconcile its exact retained request',
        ):
            return
        for _, logs in observe_receipt(state, registration=False):
            if re.search(r'readiness.*ready=true', logs):
                state['phase'] = 'ready'
                state.pop('ops_attempted', None)
                save(state)
                print('oracle_game_ready node_id=' + state['node_id'], flush=True)
                return


def wait_database():
    deadline = time.monotonic() + 120
    while not STOP:
        budget = deadline - time.monotonic()
        if budget <= 0:
            raise RuntimeError('Game database startup deadline exceeded')
        try:
            db = invoke(['docker', 'inspect', 'oteryn-oracle-game-postgres-1'],
                        check=False, timeout=min(PROBE_TIMEOUT, budget))
            if db.returncode == 0:
                current, = json.loads(db.stdout)
                if current['State'].get('Health', {}).get('Status') == 'healthy':
                    return True
        except (OSError, subprocess.SubprocessError, ValueError, TypeError, KeyError, AttributeError):
            pass
        time.sleep(min(1, max(0, deadline - time.monotonic())))
    return False


def supervise():
    if (ROOT / 'reconciliation-required').exists():
        raise RuntimeError('retained operation requires explicit reconciliation')
    baseline = json.loads((ROOT / 'migration-baseline.json').read_text())
    node = tomllib.loads(NODE.read_text())
    if any(not re.fullmatch(UUID, baseline[k]) for k in ['previous', 'world_id', 'channel_id']):
        raise RuntimeError('invalid migration identity')
    if node['scope']['world_id'] != baseline['world_id'] or node['scope']['channel_id'] != baseline['channel_id']:
        raise RuntimeError('node differs from root-owned migration scope')
    signal.signal(signal.SIGTERM, request_stop)
    signal.signal(signal.SIGINT, request_stop)
    if not wait_database():
        return
    copy_certificate()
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
        if state is None or (state['phase'] == 'ready' and (not current or not current['State']['Running'])):
            previous = state['node_id'] if state else baseline['previous']
            cycle = uuid.uuid4().hex
            state = dict(cycle=cycle, previous=previous, launch='launch-oracle-' + cycle + '.json', phase='authorizing')
            save(state)
        if state['phase'] != 'ready':
            try:
                start(state, baseline)
            except GameInspectionError as error:
                print('oracle_game_supervisor_inspect_retry: ' + str(error), file=sys.stderr, flush=True)
        time.sleep(3)


def main():
    if os.geteuid() != 0:
        raise RuntimeError('root required')
    os.umask(0o077)
    ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    if len(sys.argv) == 2 and sys.argv[1] == '--refresh-certificate':
        if copy_certificate():
            invoke(['systemctl', 'try-restart', 'oteryn-game.service'])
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
    except Exception as error:
        print('oracle_game_supervisor_stopped: ' + str(error), file=sys.stderr, flush=True)
        return 78
    return 0


if __name__ == '__main__':
    sys.exit(exit_status())
