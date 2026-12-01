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
DATABASE_START_TIMEOUT = 120
STOP_POLL_INTERVAL = 0.2
UUID = r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}'
STEP_WAIT_ENV = 'OTERYN_STEP_WAIT_RECEIPTS'
OPS_PREFIX = 'oteryn-oracle-runtime-supervisor-ops-'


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


class StopRequested(Exception):
    pass


def check_stop():
    if STOP:
        raise StopRequested


def pause(seconds):
    deadline = time.monotonic() + seconds
    while (remaining := deadline - time.monotonic()) > 0:
        check_stop()
        time.sleep(min(remaining, STOP_POLL_INTERVAL))


def invoke(args, *, check=True, timeout=180):
    check_stop()
    deadline = time.monotonic() + timeout
    with subprocess.Popen(args, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                          text=True, start_new_session=True) as child:
        try:
            while True:
                check_stop()
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise subprocess.TimeoutExpired(args, timeout)
                try:
                    output, _ = child.communicate(timeout=min(remaining, STOP_POLL_INTERVAL))
                    break
                except subprocess.TimeoutExpired:
                    pass
        except BaseException:
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            raise
    check_stop()
    result = subprocess.CompletedProcess(args, child.returncode, output)
    if check and result.returncode:
        raise RuntimeError('command failed: ' + args[0])
    return result


def inspect():
    result = invoke(['docker', 'inspect', '--type', 'container', CONTAINER], check=False)
    if result.returncode == 0:
        return json.loads(result.stdout)[0]
    missing = {f'Error: No such object: {CONTAINER}',
               f'Error response from daemon: No such container: {CONTAINER}'}
    if missing.intersection(result.stdout.splitlines()):
        return None
    raise RuntimeError('could not inspect the Game container')


def save(state):
    check_stop()
    atomic(ROOT / 'current.json', json.dumps(state, sort_keys=True).encode())


def ops(state, *args):
    check_stop()
    # A cancelled Compose client can leave its daemon-owned worker behind.
    # Retain its unique name until it is known to have stopped.
    name = OPS_PREFIX + uuid.uuid4().hex
    active = ROOT / 'ops-active'
    atomic(active, name.encode())
    result = invoke(COMPOSE + ['run', '--rm', '-T', '--no-deps', '--name', name, 'ops', *args],
                    check=False)
    status = invoke(running_containers(name), check=False)
    if status.returncode or status.stdout.strip():
        raise RetryableStopError('could not verify the Game ops worker stopped')
    active.unlink()
    # Ops prints fixed diagnostics/receipts, never credential or launch bytes.
    fd = os.open(ROOT / (state['cycle'] + '.log'),
                 os.O_WRONLY | os.O_APPEND | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'a') as log:
        log.write(result.stdout)
        log.flush()
        os.fsync(log.fileno())
    return result


def fail(reason):
    check_stop()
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
            check_stop()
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


def running_containers(*names):
    command = ['docker', 'container', 'ls', '--quiet']
    for name in names:
        command.extend(['--filter', f'name=^/{name}$'])
    return command


def stop_game():
    active = ROOT / 'ops-active'
    names = [CONTAINER]
    try:
        worker = active.read_text()
    except FileNotFoundError:
        worker = None
    except (OSError, UnicodeError):
        worker = ''
    valid_worker = worker is not None and re.fullmatch(OPS_PREFIX + r'[0-9a-f]{32}', worker)
    if valid_worker:
        names.append(worker)
    try:
        subprocess.run(['docker', 'stop', '-t', '60', *names],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=75)
    except (OSError, subprocess.SubprocessError):
        # The stop can time out after Docker has already stopped the container.
        pass
    try:
        running = subprocess.run(
            running_containers(*names),
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=10, check=True,
        )
    except (OSError, subprocess.SubprocessError):
        raise RetryableStopError('could not verify the Game container stopped') from None
    if running.stdout.strip():
        raise RetryableStopError('Game or its ops worker is still running after stop')
    if worker is not None:
        if not valid_worker:
            raise RuntimeError('invalid retained Game ops worker')
        active.unlink()


def matches_cycle(current, state):
    return current and (current['Config'].get('Labels') or {}).get('io.oteryn.launch-cycle') == state['cycle']


def wait_registration(state):
    for _ in range(180):
        if STOP:
            return False
        current = inspect()
        if not matches_cycle(current, state):
            fail('launch container identity differs; reconcile the retained cycle')
        logs = invoke(['docker', 'logs', '--tail', '500', current['Id']], check=False).stdout
        match = re.search(r'event=registered .*?node_id=(' + UUID + r') registration_revision=([1-9][0-9]*)', logs)
        if match:
            state.update(node_id=match[1], revision=match[2], phase='assigning')
            save(state)
            return True
        if not current['State']['Running']:
            fail('node exited without a registered receipt; reconcile the registration gap')
        pause(1)
    fail('registered receipt deadline exceeded; reconcile before another launch')


def next_cycle(state, previous):
    cycle = uuid.uuid4().hex
    fresh = dict(cycle=cycle, previous=previous, launch='launch-oracle-' + cycle + '.json',
                 phase='authorizing')
    save(fresh)
    state.clear()
    state.update(fresh)


def start(state, baseline):
    os.environ['OTERYN_GAME_CYCLE'] = state['cycle']
    if state['phase'] == 'authorizing':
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
        check_stop()
        atomic(NODE, document.encode(), 1001)
        state['phase'] = 'creating'
        save(state)
    if state['phase'] == 'creating':
        current = inspect()
        if current and current['State']['Running']:
            fail('running container prevents creating the next Game incarnation')
        if not matches_cycle(current, state):
            # Game reads the switch once per process, so the marker applies per incarnation.
            os.environ[STEP_WAIT_ENV] = step_wait_receipts()
            print('oracle_game_step_wait_receipts=' + os.environ[STEP_WAIT_ENV], flush=True)
            # A cancelled create never spends the authorization. Persist the
            # starting phase before sending Docker a separate start request.
            invoke(COMPOSE + ['up', '--no-start', '--no-deps', '--force-recreate', 'game'])
            current = inspect()
        if not matches_cycle(current, state) or current['State']['Status'] != 'created':
            fail('could not prove the new Game container has never started')
        state['phase'] = 'starting'
        save(state)
    if state['phase'] == 'starting':
        current = inspect()
        if not matches_cycle(current, state):
            fail('launch container identity differs; reconcile the retained cycle')
        if current['State']['Status'] == 'created':
            invoke(['docker', 'start', current['Id']])
        if not wait_registration(state):
            return
    if state['phase'] == 'assigning':
        request = 'assign-oracle-' + state['cycle'] + '.json'
        current = inspect()
        if not matches_cycle(current, state):
            fail('assigned container identity differs; reconcile the retained cycle')
        common = ['--report-config', REPORT, '--node-config', INSIDE + '/node/node.toml']
        if (BASE / 'state' / request).exists():
            result = ops(state, 'assignment', 'reconcile', *common, '--request', request)
        elif current['State']['Status'] == 'exited':
            # Registration was confirmed and there is no assignment to reconcile.
            next_cycle(state, state['node_id'])
            return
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
            if not matches_cycle(current, state):
                fail('assigned container identity differs; reconcile the retained cycle')
            if current['State']['Status'] == 'exited':
                # Exact assignment is confirmed for this stopped incarnation.
                # Supersede its registered node without replaying its launch.
                next_cycle(state, state['node_id'])
                return
            if not current['State']['Running']:
                fail('assigned node state is uncertain; retain receipts for reconciliation')
            logs = invoke(['docker', 'logs', '--tail', '500', current['Id']], check=False).stdout
            if re.search(r'readiness.*ready=true', logs):
                state['phase'] = 'ready'
                save(state)
                print('oracle_game_ready node_id=' + state['node_id'], flush=True)
                return
            pause(1)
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
    deadline = time.monotonic() + DATABASE_START_TIMEOUT
    while (remaining := deadline - time.monotonic()) > 0:
        try:
            db = invoke(['docker', 'inspect', 'oteryn-oracle-game-postgres-1'], check=False, timeout=remaining)
        except subprocess.TimeoutExpired:
            check_stop()
            raise RuntimeError('Game database startup deadline exceeded') from None
        if db.returncode == 0:
            health = json.loads(db.stdout)[0]['State'].get('Health', {})
            if health.get('Status') == 'healthy':
                break
        pause(min(1, deadline - time.monotonic()))
    else:
        check_stop()
        raise RuntimeError('Game database startup deadline exceeded')
    check_stop()
    copy_certificate()
    state = {}
    retained = ROOT / 'current.json'
    if retained.exists():
        state = json.loads(retained.read_text())
        if state.get('phase') not in ('authorizing', 'creating', 'starting', 'assigning', 'ready'):
            raise RuntimeError('invalid retained Game phase')
    while not STOP:
        current = inspect()
        if state and current and state['phase'] == 'ready' and not matches_cycle(current, state):
            fail('container differs from the retained incarnation')
        if not state or (state['phase'] == 'ready' and (not current or not current['State']['Running'])):
            previous = state['node_id'] if state else baseline['previous']
            next_cycle(state, previous)
        if state['phase'] != 'ready':
            start(state, baseline)
        if state['phase'] == 'ready':
            pause(3)


def main():
    if os.geteuid() != 0:
        raise RuntimeError('root required')
    os.umask(0o077)
    args = sys.argv[1:]
    if args == ['--refresh-certificate']:
        if copy_certificate():
            invoke(['systemctl', 'try-restart', 'oteryn-game.service'])
        return
    ensure_stopped = args == ['--ensure-stopped']
    if not ensure_stopped:
        if args:
            raise RuntimeError('invalid Game supervisor arguments')
        signal.signal(signal.SIGTERM, request_stop)
        signal.signal(signal.SIGINT, request_stop)
    ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    fd = os.open(ROOT / 'lock', os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'r+') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if ensure_stopped or (ROOT / 'ops-active').exists():
            stop_game()
            if ensure_stopped or STOP:
                return
        try:
            supervise()
        except StopRequested:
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
