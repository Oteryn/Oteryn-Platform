"""Exercise the service entry points with real signals and a local Docker stand-in."""
import fcntl
import importlib.util
import json
import os
from pathlib import Path
import shlex
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
CONTAINER = 'oteryn-oracle-runtime-game-1'
OLD_NODE = '01a13fcf-b7f0-793a-af1c-8b8061a587d4'
NEW_NODE = '01a13fcf-b7f0-793a-af1c-8b8061a587d5'
OLD_CYCLE = 'a' * 32


def game_container(cycle, status):
    return {'Id': 'container-' + cycle, 'State': {'Status': status, 'Running': status == 'running'},
            'Config': {'Labels': {'io.oteryn.launch-cycle': cycle}}}


def fixture_cli(tool, root, args):
    """Keep daemon state on disk so stopping a CLI process cannot stop a worker."""
    container = root / 'container.json'
    worker = root / 'worker'
    options = json.loads((root / 'options.json').read_text())
    current = json.loads(container.read_text()) if container.exists() else None
    cycle = current['Config']['Labels']['io.oteryn.launch-cycle'] if current else None
    request = root / 'game/state' / ('assign-oracle-' + str(cycle) + '.json')

    def event(name):
        with (root / 'commands.jsonl').open('a') as log:
            log.write(json.dumps([name, args, os.environ.get('OTERYN_STEP_WAIT_RECEIPTS')]) + '\n')
        if name == options.get('block'):
            pending = root / 'blocking-pid.pending'
            pending.write_text(str(os.getpid()))
            pending.replace(root / 'blocking-pid')
            while root.exists() and not (root / 'release').exists():
                time.sleep(0.02)
            return True
        return False

    if tool == 'openssl':
        event('certificate')
    elif tool == 'systemctl':
        event('systemctl')
    elif args[0] == 'inspect' and 'postgres' in args[-1]:
        event('database')
        time.sleep(options.get('database_delay', 0))
        print(json.dumps([{'State': {'Running': True, 'Health': {'Status': 'healthy'}}}]))
    elif args[0] == 'inspect':
        if event('inspect') or options.get('inspect_error'):
            print('error during connect', file=sys.stderr)
            return 1
        if not current:
            print(f'Error response from daemon: No such container: {CONTAINER}', file=sys.stderr)
            return 1
        print(json.dumps([current]))
    elif args[0] == 'start':
        assert args[1] == current['Id'] and current['State']['Status'] == 'created'
        event('start')
        container.write_text(json.dumps(game_container(cycle, 'running')))
    elif args[0] == 'logs':
        assert args[-1] in (current['Id'], CONTAINER)
        event('readiness' if request.exists() else 'registration')
        if not options.get('registration_gap'):
            print(f'event=registered source=fixture node_id={OLD_NODE if cycle == OLD_CYCLE else NEW_NODE}'
                  ' registration_revision=17')
        if request.exists():
            print('readiness fixture ready=true')
    elif args[0] == 'stop':
        event('stop')
        if (root / 'fail-stop').exists():
            (root / 'fail-stop').unlink()
            return 1
        if current and current['State']['Running'] and CONTAINER in args:
            container.write_text(json.dumps(game_container(cycle, 'exited')))
        if worker.exists() and worker.read_text() in args:
            worker.unlink()
    elif args[:2] == ['container', 'ls']:
        event('verify')
        if current and current['State']['Running'] and f'name=^/{CONTAINER}$' in args:
            print(current['Id'])
        if worker.exists() and f'name=^/{worker.read_text()}$' in args:
            print('ops-container-id')
    elif args[:2] == ['compose', '-f'] and 'up' in args:
        event('create')
        cycle = os.environ['OTERYN_GAME_CYCLE']
        container.write_text(json.dumps(game_container(cycle, 'created' if '--no-start' in args else 'running')))
    elif args[:2] == ['compose', '-f'] and 'run' in args:
        kind, action = args[args.index('ops') + 1:args.index('ops') + 3]
        option = '--file' if kind == 'authorization' else '--request'
        state_file = root / 'game/state' / args[args.index(option) + 1]
        if '--name' in args:
            worker.write_text(args[args.index('--name') + 1])
        if action in ('issue', 'replace'):
            with state_file.open('x') as out:
                out.write('retained opaque request')
        else:
            assert state_file.exists()
        event(kind + '-' + action)
        if kind == 'assignment':
            print('assignment=absent' if options.get('assignment_absent') else 'assignment=present')
        worker.unlink(missing_ok=True)
    else:
        raise AssertionError(args)
    return 0


def service_entry(root, script, args):
    spec = importlib.util.spec_from_file_location('supervisor', HERE / Path(script).name)
    sup = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(sup)
    sup.ROOT, sup.BASE = root / 'state/game-controller', root / 'game'
    sup.NODE = sup.BASE / 'node/node.toml'
    sup.DATABASE_START_TIMEOUT = 8
    sys.argv = [script, *args]
    if not args and json.loads((root / 'options.json').read_text()).get('block') == 'before-controller':
        (root / 'before-controller').touch()
        signal.pause()
    with patch.object(sup.os, 'geteuid', return_value=0), patch.object(sup.os, 'fchown'), \
         patch.object(Path, 'glob', return_value=[root / 'game.oteryn.com.crt']):
        return sup.exit_status()


class LifecycleTests(unittest.TestCase):
    def setUp(self):
        self.prepare_fixture()

    def prepare_fixture(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.controller = self.root / 'state/game-controller'
        self.controller.mkdir(parents=True)
        self.game = self.root / 'game'
        for name in ('state', 'node/secrets', 'run'):
            (self.game / name).mkdir(parents=True)
        self.current = self.controller / 'current.json'
        self.fence = self.controller / 'reconciliation-required'
        baseline = dict(previous=OLD_NODE, world_id=OLD_NODE, channel_id=NEW_NODE, node_identity='fixture')
        (self.controller / 'migration-baseline.json').write_text(json.dumps(baseline))
        (self.game / 'node/node.toml').write_text(
            f'[scope]\nworld_id = "{OLD_NODE}"\nchannel_id = "{NEW_NODE}"\n'
            '[launch]\nauthorization_file = "retained"\n'
        )
        (self.root / 'game.oteryn.com.crt').write_text('certificate fixture')
        (self.root / 'game.oteryn.com.key').write_text('key fixture')
        for tool in ('docker', 'openssl', 'systemctl'):
            executable = self.root / tool
            executable.write_text(
                f'#!/bin/sh\nexec {shlex.quote(sys.executable)} {shlex.quote(str(Path(__file__).resolve()))} '
                f'--fixture-cli {tool} {shlex.quote(str(self.root))} "$@"\n'
            )
            executable.chmod(0o700)
        self.options()
        self.unit = dict(line.split('=', 1) for line in (HERE / 'oteryn-game.service').read_text().splitlines()
                         if line.startswith(('ExecStart=', 'ExecStopPost=', 'KillMode=')))

    def options(self, **options):
        (self.root / 'options.json').write_text(json.dumps(options))

    def retain(self, phase, status, *, cycle=OLD_CYCLE, assignment=False, authorization=False):
        self.current.write_text(json.dumps(dict(phase=phase, cycle=OLD_CYCLE, previous=OLD_NODE,
                                               launch='launch-retained.json', node_id=OLD_NODE, revision='17')))
        if status:
            (self.root / 'container.json').write_text(json.dumps(game_container(cycle, status)))
        if assignment:
            (self.game / 'state' / ('assign-oracle-' + OLD_CYCLE + '.json')).write_text('retained assignment')
        if authorization:
            (self.game / 'state/launch-retained.json').write_text('retained authorization')

    def entry(self, key='ExecStart', *args):
        _, path, *unit_args = shlex.split(self.unit[key])
        proc = subprocess.Popen(
            [sys.executable, __file__, '--service-entry', str(self.root), path, *unit_args, *args],
            env={**os.environ, 'PATH': f'{self.root}:{os.environ["PATH"]}',
                 'OTERYN_STEP_WAIT_RECEIPTS': 'stale'},
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        self.addCleanup(self.reap, proc, self.root)
        return proc

    def reap(self, proc, root):
        # Unblock any fixture child if the implementation left it behind.
        (root / 'release').touch()
        if proc.poll() is None:
            proc.kill()
        proc.wait(timeout=2)

    def events(self, name):
        path = self.root / 'commands.jsonl'
        lines = path.read_text().splitlines() if path.exists() else []
        events = [json.loads(line) for line in lines]
        return [(args, flag) for event, args, flag in events if event == name]

    def wait_for(self, condition, timeout=8):
        deadline = time.monotonic() + timeout
        while not condition():
            if time.monotonic() >= deadline:
                commands = self.root / 'commands.jsonl'
                self.fail('condition timed out; commands: ' + (commands.read_text() if commands.exists() else 'none'))
            time.sleep(0.02)

    def stop(self, proc, code=0):
        proc.send_signal(signal.SIGTERM)
        self.assertEqual(proc.wait(timeout=2), code)

    def ready(self):
        return self.current.exists() and json.loads(self.current.read_text())['phase'] == 'ready'

    def assert_stopped(self):
        self.assertFalse(json.loads((self.root / 'container.json').read_text())['State']['Running'])
        self.assertTrue(self.events('verify'))

    def test_stop_post_verifies_game_after_early_exit_or_failed_cleanup(self):
        self.retain('ready', 'running')
        self.options(block='before-controller')
        early = self.entry()
        self.wait_for(lambda: (self.root / 'before-controller').exists())
        self.stop(early, code=-signal.SIGTERM)
        (self.root / 'fail-stop').touch()
        self.assertEqual(self.entry('ExecStopPost').wait(timeout=3), 1)
        self.assertTrue(json.loads((self.root / 'container.json').read_text())['State']['Running'])
        self.assertEqual(self.entry('ExecStopPost').wait(timeout=3), 0)
        self.assert_stopped()
        # Also exercise a failed controller cleanup followed by the unit fallback.
        self.options()
        self.retain('ready', 'running')
        owner = self.entry()
        self.wait_for(lambda: self.events('inspect'))
        (self.root / 'fail-stop').touch()
        self.stop(owner, code=1)
        self.assertEqual(self.entry('ExecStopPost').wait(timeout=3), 0)
        self.assert_stopped()

    def test_stop_post_refuses_while_another_controller_owns_game(self):
        self.retain('ready', 'running')
        with (self.controller / 'lock').open('w') as owner:
            fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.assertEqual(self.entry('ExecStopPost').wait(timeout=3), 78)
        self.assertFalse(self.events('stop'))

    def test_invalid_stop_hook_arguments_cannot_start_or_stop_a_game(self):
        self.retain('ready', 'running')
        self.assertEqual(self.entry('ExecStopPost', '--invalid').wait(timeout=3), 78)
        self.assertFalse(self.events('database'))
        self.assertFalse(self.events('stop'))

    def test_startup_commands_cancel_with_time_left_to_verify_shutdown(self):
        for stage in ('database', 'certificate', 'authorization-issue', 'authorization-reconcile',
                      'create', 'start', 'registration', 'assignment-replace', 'assignment-reconcile',
                      'readiness'):
            with self.subTest(stage=stage):
                self.prepare_fixture()
                self.options(block=stage)
                self.retain('authorizing', 'exited', cycle='b' * 32,
                            authorization=stage == 'authorization-reconcile')
                if stage == 'assignment-reconcile':
                    self.retain('assigning', 'running', assignment=True)
                proc = self.entry()
                self.wait_for(lambda: (self.root / 'blocking-pid').exists())
                # KillMode=mixed initially signals only the supervisor.
                self.stop(proc)
                self.assertEqual(self.unit['KillMode'], 'mixed')
                self.assert_stopped()
                self.assertFalse(self.fence.exists())
                self.assertFalse((self.root / 'worker').exists())
                self.assertFalse((self.controller / 'ops-active').exists())
                with self.assertRaises(ProcessLookupError):
                    os.kill(int((self.root / 'blocking-pid').read_text()), 0)

    def test_interrupted_inspect_does_not_replace_retained_cycle(self):
        self.options(block='inspect')
        self.retain('ready', 'running')
        original = self.current.read_bytes()
        proc = self.entry()
        self.wait_for(lambda: (self.root / 'blocking-pid').exists())
        proc.send_signal(signal.SIGTERM)
        (self.root / 'release').touch()
        self.assertEqual(proc.wait(timeout=2), 0)
        self.assertEqual(self.current.read_bytes(), original)
        self.assertFalse(self.events('authorization-issue'))
        self.assertFalse(self.events('create'))
        self.assert_stopped()

    def test_inspect_daemon_error_is_not_proof_of_absence(self):
        self.options(inspect_error=True)
        self.retain('ready', 'running')
        original = self.current.read_bytes()
        self.assertEqual(self.entry().wait(timeout=3), 78)
        self.assertEqual(self.current.read_bytes(), original)
        self.assertFalse(self.events('create'))
        self.assert_stopped()

    def test_restart_reconciles_stopped_assignment_and_uses_fresh_launch(self):
        self.retain('assigning', 'running', assignment=True, authorization=True)
        self.options(block='readiness')
        proc = self.entry()
        self.wait_for(lambda: (self.root / 'blocking-pid').exists())
        self.stop(proc)
        self.assert_stopped()
        self.assertEqual(json.loads(self.current.read_text())['phase'], 'assigning')

        (self.game / 'run/step-wait-receipts').write_text('1\n')
        self.options()
        proc = self.entry()
        self.wait_for(self.ready)
        self.assertEqual(len(self.events('assignment-reconcile')), 2)
        self.assert_fresh_ready(expected_flag='1')
        self.stop(proc)

    def test_legacy_stopped_starting_uses_registration_receipt_without_replay(self):
        self.retain('starting', 'exited', authorization=True)
        proc = self.entry()
        self.wait_for(self.ready)
        self.assertTrue(self.events('registration'))
        self.assert_fresh_ready(expected_flag='0')
        self.assertEqual(len(self.events('assignment-replace')), 1)
        self.stop(proc)

    def test_legacy_stopped_starting_without_registration_receipt_stays_fenced(self):
        self.retain('starting', 'exited', authorization=True)
        self.options(registration_gap=True)
        self.assertEqual(self.entry().wait(timeout=3), 78)
        self.assertIn('registration gap', self.fence.read_text())
        self.assertFalse(self.events('authorization-issue'))
        self.assertFalse(self.events('assignment-replace'))

    def test_empty_retained_state_cannot_reinitialize_the_controller(self):
        self.current.write_text('{}')
        self.assertEqual(self.entry().wait(timeout=3), 78)
        self.assertEqual(self.current.read_text(), '{}')
        self.assertFalse(self.events('authorization-issue'))

    def assert_fresh_ready(self, expected_flag):
        state = json.loads(self.current.read_text())
        self.assertEqual(state['previous'], OLD_NODE)
        self.assertEqual(state['node_id'], NEW_NODE)
        self.assertNotEqual(state['cycle'], OLD_CYCLE)
        self.assertEqual((self.game / 'state/launch-retained.json').read_text(), 'retained authorization')
        [(issue, _)] = self.events('authorization-issue')
        self.assertEqual(issue[issue.index('--supersedes') + 1], OLD_NODE)
        self.assertEqual(issue[issue.index('--file') + 1], state['launch'])
        [(create, flag)] = self.events('create')
        self.assertIn('--no-start', create)
        self.assertEqual(flag, expected_flag)
        self.assertFalse(self.fence.exists())

    def test_stopped_foreign_assignment_cannot_supersede_retained_node(self):
        self.retain('assigning', 'exited', cycle='b' * 32, assignment=True)
        self.assertEqual(self.entry().wait(timeout=3), 78)
        self.assertIn('identity differs', self.fence.read_text())
        self.assertFalse(self.events('assignment-reconcile'))
        self.assertFalse(self.events('authorization-issue'))

    def test_stopped_unresolved_assignment_stays_fenced(self):
        self.retain('assigning', 'exited', assignment=True)
        self.options(assignment_absent=True)
        self.assertEqual(self.entry().wait(timeout=3), 78)
        self.assertEqual(len(self.events('assignment-reconcile')), 1)
        self.assertIn('assignment/report unresolved', self.fence.read_text())
        self.assertFalse(self.events('authorization-issue'))

    def test_legacy_started_phase_with_missing_container_refuses_launch_replay(self):
        self.retain('starting', None, authorization=True)
        self.assertEqual(self.entry().wait(timeout=3), 78)
        self.assertIn('identity differs', self.fence.read_text())
        self.assertFalse(self.events('create'))
        self.assertFalse(self.events('authorization-issue'))

    def test_cancelled_create_and_start_resume_the_same_unspent_file(self):
        self.retain('authorizing', 'exited', cycle='b' * 32, authorization=True)
        for stage, phase in (('create', 'creating'), ('start', 'starting')):
            self.options(block=stage)
            proc = self.entry()
            self.wait_for(lambda: (self.root / 'blocking-pid').exists())
            self.stop(proc)
            self.assertEqual(json.loads(self.current.read_text())['phase'], phase)
            (self.root / 'blocking-pid').unlink()
        self.options()
        proc = self.entry()
        self.wait_for(self.ready)
        state = json.loads(self.current.read_text())
        self.assertEqual(state['cycle'], OLD_CYCLE)
        self.assertEqual(state['launch'], 'launch-retained.json')
        self.assertEqual(len(self.events('authorization-reconcile')), 1)
        self.assertFalse(self.events('authorization-issue'))
        self.stop(proc)

    def test_controller_replacement_quiesces_worker_and_reconciles_interrupted_authorization(self):
        self.retain('authorizing', 'exited', cycle='b' * 32)
        self.options(block='authorization-issue')
        proc = self.entry()
        self.wait_for(lambda: (self.root / 'blocking-pid').exists())
        proc.kill()
        self.assertEqual(proc.wait(timeout=2), -signal.SIGKILL)
        # systemd sweeps the remaining service processes before the stop hook.
        os.kill(int((self.root / 'blocking-pid').read_text()), signal.SIGKILL)
        self.options()
        replacement = self.entry()
        self.wait_for(self.ready)
        self.assertFalse((self.root / 'worker').exists())
        self.assertFalse((self.controller / 'ops-active').exists())
        self.assertEqual(len(self.events('authorization-issue')), 1)
        self.assertEqual(len(self.events('authorization-reconcile')), 1)
        self.assertEqual(json.loads(self.current.read_text())['cycle'], OLD_CYCLE)
        self.stop(replacement)

    def test_interrupted_assignment_reconciles_exact_request_before_superseding(self):
        self.retain('assigning', 'running', authorization=True)
        self.options(block='assignment-replace')
        proc = self.entry()
        self.wait_for(lambda: (self.root / 'blocking-pid').exists())
        self.stop(proc)
        self.assertFalse((self.root / 'worker').exists())
        self.assertEqual(json.loads(self.current.read_text())['phase'], 'assigning')
        [(replace, _)] = self.events('assignment-replace')

        self.options()
        proc = self.entry()
        self.wait_for(self.ready)
        [(reconcile, _)] = self.events('assignment-reconcile')
        self.assertEqual(replace[replace.index('--request') + 1], reconcile[reconcile.index('--request') + 1])
        self.assert_fresh_ready(expected_flag='0')
        self.stop(proc)

    def test_slow_healthy_database_reaches_durable_ready(self):
        self.options(database_delay=4)
        proc = self.entry()
        self.wait_for(self.ready, timeout=12)
        self.assertEqual(len(self.events('database')), 1)
        self.assertTrue(self.events('assignment-replace'))
        self.assertEqual(json.loads(self.current.read_text())['node_id'], NEW_NODE)
        spec = importlib.util.spec_from_file_location('actions_deploy', HERE / 'actions-deploy.py')
        deploy = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(deploy)
        with patch.object(deploy, 'ROOT', self.root), \
             patch.dict(os.environ, {'PATH': f'{self.root}:{os.environ["PATH"]}'}):
            deploy.status('game', allow_pending=True)
        self.stop(proc)
        self.assert_stopped()


if __name__ == '__main__':
    if sys.argv[1:2] == ['--fixture-cli']:
        sys.exit(fixture_cli(sys.argv[2], Path(sys.argv[3]), sys.argv[4:]))
    if sys.argv[1:2] == ['--service-entry']:
        sys.exit(service_entry(Path(sys.argv[2]), sys.argv[3], sys.argv[4:]))
    unittest.main()
