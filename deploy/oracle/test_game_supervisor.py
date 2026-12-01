"""Focused custody/registration-gap tests; never contact a Docker daemon."""
import fcntl
import importlib.util
import json
import os
import runpy
import shutil
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location('oracle_supervisor', Path(__file__).with_name('game-supervisor.py'))
SUP = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(SUP)


DB_SPEC = importlib.util.spec_from_file_location('oracle_game_db', Path(__file__).with_name('prepare-game-db.py'))
DB = importlib.util.module_from_spec(DB_SPEC)
DB_SPEC.loader.exec_module(DB)


class DatabaseCertificateTests(unittest.TestCase):
    def test_prepare_issues_long_lived_game_database_ca(self):
        with tempfile.TemporaryDirectory() as temporary:
            source = Path(temporary) / 'source'
            postgres = source / 'game-postgres'
            postgres.mkdir(parents=True)
            (postgres / 'postgresql.conf').write_text("ssl = on\n")
            (postgres / 'archive-wal.sh').write_text('#!/bin/sh\n')
            root = Path(temporary) / 'game-db'
            ca_days = []

            def openssl(*args):
                self.assertEqual(args[0], 'openssl')
                for option in ('-out', '-keyout'):
                    if option in args:
                        Path(args[args.index(option) + 1]).write_text('fixture')
                if '-x509' in args:
                    ca_days.append(int(args[args.index('-days') + 1]))

            previous_umask = os.umask(0o077)
            self.addCleanup(os.umask, previous_umask)
            with patch.multiple(DB, ROOT=root, SOURCE=source, run=openssl), \
                 patch.object(DB.os, 'geteuid', return_value=0), \
                 patch.object(DB.os, 'chown'), patch.object(DB.os, 'fchown'):
                DB.main()
            self.assertEqual(len(ca_days), 1)
            self.assertGreaterEqual(ca_days[0], 365)
            self.assertEqual((root / 'client/ca.crt').read_bytes(), (root / 'signer/ca.crt').read_bytes())

    def database_certificates(self, root, ca_days):
        ca = root / 'signer'
        server = root / 'server'
        client = root / 'client'
        for directory in (ca, server, client):
            directory.mkdir()
        subprocess.run(
            ['openssl', 'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-nodes',
             '-days', str(ca_days), '-subj', '/CN=Oteryn Oracle Game PostgreSQL CA',
             '-addext', 'basicConstraints=critical,CA:TRUE',
             '-keyout', str(ca / 'ca.key'), '-out', str(ca / 'ca.crt')],
            check=True, capture_output=True,
        )
        shutil.copyfile(ca / 'ca.crt', client / 'ca.crt')
        subprocess.run(
            ['openssl', 'genpkey', '-algorithm', 'EC', '-pkeyopt', 'ec_paramgen_curve:P-256',
             '-out', str(server / 'server.key')], check=True, capture_output=True,
        )
        with tempfile.TemporaryDirectory(dir=root) as temporary, patch.object(DB, 'SERVER_DAYS', 1), \
             patch.object(DB.os, 'fchown'):
            certificate = DB.issue_server_certificate(ca, server / 'server.key', Path(temporary))
            certificate.replace(server / 'server.crt')

    def test_game_database_renews_under_retained_ca_and_retries_failed_reload(self):
        oracle = Path(__file__).parent
        self.assertIn('OnCalendar=daily', (oracle / 'oteryn-game-db-certificate.timer').read_text())
        self.assertIn('prepare-game-db.py renew-server-certificate',
                      (oracle / 'oteryn-game-db-certificate.service').read_text())
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.database_certificates(root, ca_days=365)
            cert = root / 'server/server.crt'
            key = root / 'server/server.key'
            ca = root / 'client/ca.crt'
            old_cert, old_key, old_ca = cert.read_bytes(), key.read_bytes(), ca.read_bytes()

            actual_run = DB.run
            reload_count = 0

            def run(*args):
                nonlocal reload_count
                if args[0] != 'docker':
                    return actual_run(*args)
                self.assertEqual(args, ('docker', 'kill', '--signal', 'HUP', DB.POSTGRES))
                reload_count += 1
                self.assertNotEqual(cert.read_bytes(), old_cert)
                if reload_count == 1:
                    raise subprocess.CalledProcessError(1, args)

            with patch.multiple(DB, ROOT=root, run=run), patch.object(DB.os, 'fchown'), \
                 patch.object(DB.subprocess, 'check_output', return_value='true\n') as inspect:
                with self.assertRaises(subprocess.CalledProcessError):
                    DB.renew_server_certificate()
                renewed = cert.read_bytes()
                self.assertTrue((root / 'postgres-tls-reload-pending').exists())
                DB.renew_server_certificate()
                DB.renew_server_certificate()
                self.assertEqual(inspect.call_count, 2)
            self.assertEqual(reload_count, 2)
            self.assertFalse((root / 'postgres-tls-reload-pending').exists())
            self.assertEqual(cert.read_bytes(), renewed)
            self.assertEqual(key.read_bytes(), old_key)
            self.assertEqual(ca.read_bytes(), old_ca)
            self.assertTrue(DB.valid_for(cert, DB.RENEW_BEFORE_DAYS))

    def test_legacy_game_database_ca_extension_preserves_trust_and_signer(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self.database_certificates(root, ca_days=30)
            ca = root / 'signer/ca.crt'
            client = root / 'client/ca.crt'
            key = root / 'signer/ca.key'
            old_key = key.read_bytes()
            old_client = root / 'old-ca.crt'
            shutil.copyfile(client, old_client)
            with patch.object(DB, 'ROOT', root):
                DB.extend_ca()
                self.assertEqual(ca.read_bytes(), client.read_bytes())
                self.assertNotEqual(client.read_bytes(), old_client.read_bytes())
                self.assertTrue(DB.valid_for(ca, 365))
                self.assertEqual(key.read_bytes(), old_key)
                DB.run('openssl', 'verify', '-CAfile', str(client), str(root / 'server/server.crt'))

                client.write_bytes(old_client.read_bytes())
                DB.extend_ca()
                self.assertEqual(ca.read_bytes(), client.read_bytes())

                with tempfile.TemporaryDirectory(dir=root) as work, patch.object(DB.os, 'fchown'):
                    leaf = DB.issue_server_certificate(ca.parent, root / 'server/server.key', Path(work))
                    DB.run('openssl', 'verify', '-CAfile', str(old_client), str(leaf))


class CustodyTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.base = self.root / 'game'
        (self.base / 'state').mkdir(parents=True)
        (self.base / 'node').mkdir()
        self.node = self.base / 'node/node.toml'
        self.node.write_text('[launch]\nauthorization_file = "old"\n')
        self.overrides = patch.multiple(SUP, ROOT=self.root, BASE=self.base, NODE=self.node, STOP=False)
        self.overrides.start()
        self.addCleanup(self.overrides.stop)
        # Unit tests run unprivileged; real UID/mode checks belong to host QA.
        self.ownership = patch.object(SUP.os, 'fchown')
        self.ownership.start()
        self.addCleanup(self.ownership.stop)

    def state(self, phase='authorizing'):
        return dict(cycle='a' * 32, phase=phase, previous='01a13fcf-b7f0-793a-af1c-8b8061a587d4',
                    launch='launch-retained.json')

    def result(self, text='', code=0):
        return subprocess.CompletedProcess([], code, text)

    def retained_ready(self):
        state = self.state('ready')
        state.update(node_id='01a13fcf-b7f0-793a-af1c-8b8061a587d5', revision='17')
        baseline = dict(previous=state['previous'], world_id=state['previous'], channel_id=state['node_id'],
                        node_identity='oracle-test')
        (self.root / 'migration-baseline.json').write_text(json.dumps(baseline))
        with self.node.open('a') as node:
            node.write(f'\n[scope]\nworld_id = "{baseline["world_id"]}"\nchannel_id = "{baseline["channel_id"]}"\n')
        SUP.save(state)
        return state

    def test_ready_cycle_survives_unconfirmed_inspection_and_recovers(self):
        state = self.retained_ready()
        receipt = self.root / 'current.json'
        retained = receipt.read_bytes()
        running = {'Id': 'game-id', 'Config': {'Labels': {'io.oteryn.launch-cycle': state['cycle']}},
                   'State': {'Running': True}}
        db_healthy = self.result('[{"State":{"Health":{"Status":"healthy"}}}]')
        offline = self.result('Cannot connect to the Docker daemon', code=1)
        missing = self.result(f'Error: No such container: {SUP.CONTAINER}', code=1)
        timeout = subprocess.TimeoutExpired(['docker', 'container', 'inspect', SUP.CONTAINER], 180)
        for unconfirmed in ([offline, offline], [missing, self.result('game-id\n')],
                            [timeout], [self.result('[]')], [self.result('[{"State":{"Running":null}}]')]):
            with self.subTest(unconfirmed=unconfirmed):
                SUP.STOP = False
                observations = [db_healthy, *unconfirmed, self.result(json.dumps([running]))]

                def poll(_):
                    self.assertEqual(receipt.read_bytes(), retained)
                    if invoke.call_count == len(observations):
                        SUP.request_stop()

                with patch.object(SUP, 'invoke', side_effect=observations) as invoke, \
                     patch.object(SUP, 'copy_certificate'), patch.object(SUP.signal, 'signal'), \
                     patch.object(SUP.time, 'sleep', side_effect=poll), \
                     patch.object(SUP, 'ops', side_effect=AssertionError('unexpected authorization request')) as ops, \
                     patch.dict(SUP.os.environ):
                    SUP.supervise()
                self.assertEqual(invoke.call_count, len(observations))
                self.assertEqual(receipt.read_bytes(), retained)
                self.assertFalse((self.root / 'reconciliation-required').exists())
                ops.assert_not_called()

    def test_ready_cycle_authorizes_replacement_only_after_confirmed_absence_or_stop(self):
        db_healthy = self.result('[{"State":{"Health":{"Status":"healthy"}}}]')
        offline = self.result('Cannot connect to the Docker daemon', code=1)
        missing = self.result(f'Error: No such container: {SUP.CONTAINER}', code=1)
        for stopped in (False, True):
            with self.subTest(stopped=stopped):
                SUP.STOP = False
                self.node.write_text('[launch]\nauthorization_file = "old"\n')
                state = self.retained_ready()
                receipt = self.root / 'current.json'
                retained = receipt.read_bytes()
                stopped_container = {'Id': 'game-id', 'Config': {'Labels': {'io.oteryn.launch-cycle': state['cycle']}},
                                     'State': {'Running': False}}
                confirmed = [self.result(json.dumps([stopped_container]))] if stopped else [missing, self.result()]
                observations = [db_healthy, offline, offline, *confirmed, *confirmed, self.result()]
                receipt_at_issue = []

                def poll(_):
                    if not receipt_at_issue:
                        self.assertEqual(receipt.read_bytes(), retained)
                    else:
                        SUP.request_stop()

                def issue(candidate, *args):
                    self.assertEqual(invoke.call_count, 3 + len(confirmed))
                    saved = json.loads(receipt.read_text())
                    receipt_at_issue.append(saved)
                    self.assertEqual(saved, candidate)
                    self.assertEqual(args[:2], ('authorization', 'issue'))
                    self.assertEqual(args[-2:], ('--supersedes', state['node_id']))
                    return self.result()

                with patch.object(SUP, 'invoke', side_effect=observations) as invoke, \
                     patch.object(SUP, 'copy_certificate'), patch.object(SUP.signal, 'signal'), \
                     patch.object(SUP.time, 'sleep', side_effect=poll), patch.dict(SUP.os.environ), \
                     patch.object(SUP, 'wait_registration', return_value=False), \
                     patch.object(SUP, 'ops', side_effect=issue) as ops:
                    SUP.supervise()
                ops.assert_called_once()
                invoke.assert_any_call(['docker', 'container', 'ls', '--all', '--quiet',
                                        '--filter', f'name=^/{SUP.CONTAINER}$'], check=False,
                                       timeout=SUP.PROBE_TIMEOUT)
                self.assertEqual(receipt_at_issue[0]['phase'], 'authorizing')
                self.assertNotEqual(receipt_at_issue[0]['cycle'], state['cycle'])
                self.assertEqual(json.loads(receipt.read_text())['phase'], 'starting')

    def test_lock_contender_never_stops_the_running_game(self):
        lock = self.root / 'lock'
        with lock.open('w') as owner:
            fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
            real_open = os.open

            def open_lock(_path, flags, mode):
                return real_open(lock, flags, mode)

            with patch.object(SUP.os, 'geteuid', return_value=0), \
                 patch.object(SUP.os, 'open', side_effect=open_lock), \
                 patch.object(Path, 'mkdir'), patch.object(SUP.subprocess, 'run') as docker, \
                 patch.object(SUP.sys, 'argv', ['game-supervisor.py']), \
                 self.assertRaises(SystemExit) as exit_code:
                runpy.run_path(SPEC.origin, run_name='__main__')
            self.assertEqual(exit_code.exception.code, 78)
            docker.assert_not_called()

    def test_locked_controller_stops_game_on_startup_failure(self):
        (self.root / 'reconciliation-required').touch()
        with patch.object(SUP.os, 'geteuid', return_value=0), \
             patch.object(SUP.sys, 'argv', ['game-supervisor.py']), \
             patch.object(SUP.subprocess, 'run', return_value=self.result()) as docker, \
             self.assertRaisesRegex(RuntimeError, 'retained operation'):
            SUP.main()
        self.assertEqual(docker.call_count, 2)
        self.assertEqual(docker.call_args_list[0].args[0], ['docker', 'stop', '-t', '60', SUP.CONTAINER])
        self.assertEqual(docker.call_args_list[1].args[0][-1], f'name=^/{SUP.CONTAINER}$')

    def test_shutdown_unconfirmed_is_retryable_under_the_controller_lock(self):
        lock = self.root / 'lock'
        (self.root / 'reconciliation-required').touch()
        for running in (self.result('game-id'), self.result(code=1)):
            with self.subTest(running=running):
                def docker(args, **_):
                    with lock.open('r') as contender, self.assertRaises(BlockingIOError):
                        fcntl.flock(contender, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    if args[1] == 'stop':
                        return self.result(code=1)
                    if running.returncode:
                        raise subprocess.CalledProcessError(running.returncode, args)
                    return running

                with patch.object(SUP.os, 'geteuid', return_value=0), \
                     patch.object(SUP.sys, 'argv', ['game-supervisor.py']), \
                     patch.object(SUP.subprocess, 'run', side_effect=docker):
                    self.assertEqual(SUP.exit_status(), 1)

        with patch.object(SUP.os, 'geteuid', return_value=0), \
             patch.object(SUP.sys, 'argv', ['game-supervisor.py']), \
             patch.object(SUP.subprocess, 'run', side_effect=[self.result(code=1), self.result()]):
            self.assertEqual(SUP.exit_status(), 78)

    def test_atomic_never_follows_destination_symlink(self):
        protected = self.root / 'protected'
        protected.write_bytes(b'retained')
        destination = self.root / 'destination'
        destination.symlink_to(protected)
        SUP.atomic(destination, b'new')
        self.assertEqual(protected.read_bytes(), b'retained')
        self.assertFalse(destination.is_symlink())
        self.assertEqual(destination.stat().st_mode & 0o777, 0o600)

    def test_atomic_refuses_symlink_parent(self):
        alias = self.root / 'alias'
        alias.symlink_to(self.base, target_is_directory=True)
        with self.assertRaises(OSError):
            SUP.atomic(alias / 'outside', b'bad')
        self.assertFalse((self.base / 'outside').exists())

    def test_retained_launch_is_reconciled_before_start(self):
        state = self.state()
        (self.base / 'state' / state['launch']).write_bytes(b'opaque retained authorization')
        with patch.object(SUP, 'ops', return_value=self.result()) as ops, \
             patch.object(SUP, 'inspect', return_value=None), \
             patch.object(SUP, 'invoke', return_value=self.result()), \
             patch.object(SUP, 'wait_registration', return_value=False):
            SUP.start(state, {})
        self.assertEqual(ops.call_args.args[1:3], ('authorization', 'reconcile'))
        self.assertEqual(state['phase'], 'starting')

    def test_uncertain_launch_never_starts_container(self):
        state = self.state()
        (self.base / 'state' / state['launch']).write_bytes(b'opaque retained authorization')
        with patch.object(SUP, 'ops', return_value=self.result(code=7)), \
             patch.object(SUP, 'invoke') as invoke:
            with self.assertRaises(RuntimeError):
                SUP.start(state, {})
        invoke.assert_not_called()
        self.assertTrue((self.root / 'reconciliation-required').exists())

    def test_registration_gap_stops_without_reminting(self):
        state = self.state('starting')
        current = {'Id': 'game-id', 'Config': {'Labels': {'io.oteryn.launch-cycle': state['cycle']}},
                   'State': {'Running': False}}
        with patch.object(SUP, 'inspect', return_value=current), \
             patch.object(SUP, 'invoke', return_value=self.result('event=registering node_id=uncertain')), \
             patch.object(SUP, 'ops') as ops:
            with self.assertRaises(RuntimeError):
                SUP.wait_registration(state)
        ops.assert_not_called()
        self.assertIn('registration gap', (self.root / 'reconciliation-required').read_text())

    def test_absent_assignment_is_not_accepted_or_replaced(self):
        state = self.state('assigning')
        state.update(node_id=state['previous'], revision='17')
        (self.base / 'state' / ('assign-oracle-' + state['cycle'] + '.json')).write_bytes(b'retained')
        with patch.object(SUP, 'ops', return_value=self.result('assignment=absent')) as ops:
            with self.assertRaises(RuntimeError):
                SUP.start(state, {})
        self.assertEqual(ops.call_count, 1)
        self.assertEqual(ops.call_args.args[1:3], ('assignment', 'reconcile'))

    def supervised_start(self, phase, inject, *, running=True, flag=False, fields=None, reused_name=False):
        state = self.retained_ready()
        state.update(phase=phase, **(fields or {}))
        SUP.save(state)
        if flag:
            self.marker(b'1\n')
        launch = self.base / 'state' / state['launch']
        request = self.base / 'state' / ('assign-oracle-' + state['cycle'] + '.json')
        receipt = self.root / 'current.json'
        timeline = []
        launched = phase != 'authorizing'

        def docker(args, **_):
            nonlocal launched
            saved = json.loads(receipt.read_text())
            if args[1] == 'stop':
                timeline.append('stop')
                return self.result()
            if args[1:4] == ['container', 'ls', '--quiet']:
                return self.result()
            if args[1] == 'inspect':
                key = 'database'
            elif args[1:3] == ['container', 'inspect']:
                key = 'inspect-' + saved['phase']
            elif args[1:3] == ['container', 'ls']:
                key = 'listing'
            elif args[1] == 'logs':
                key = 'logs-' + saved['phase']
            elif 'up' in args:
                key = 'compose'
                launched = True
                self.assertEqual(SUP.os.environ[SUP.STEP_WAIT_ENV], str(int(flag)))
            else:
                index = args.index('ops')
                key = '-'.join(args[index + 1:index + 3])
                file = launch if args[index + 1] == 'authorization' else request
                self.assertIn(file.name, args)
                if key.endswith(('-issue', '-replace')):
                    file.write_bytes(b'exact durable input')
                else:
                    self.assertEqual(file.read_bytes(), b'exact durable input')
            timeline.append(key)
            response = inject(key, timeline, launch, request)
            if response is not None:
                return response
            if key == 'database':
                return self.result('[{"State":{"Health":{"Status":"healthy"}}}]')
            if key.startswith('inspect-'):
                current = {'Id': 'game-id', 'Config': {'Labels': {
                    'io.oteryn.launch-cycle': state['cycle'] if launched else 'predecessor',
                }}, 'State': {'Running': running}}
                return self.result(json.dumps([current]))
            if key.startswith('logs-'):
                revision = 18 if reused_name and args[-1] != 'game-id' else 17
                return self.result(f'event=registered identity=test node_id={state["node_id"]}'
                                   f' registration_revision={revision}\nreadiness ready=true\n')
            return self.result()

        def poll(_):
            self.assertNotIn('stop', timeline)
            if json.loads(receipt.read_text())['phase'] == 'ready':
                SUP.request_stop()

        with patch.object(SUP.os, 'geteuid', return_value=0), patch.object(SUP, 'copy_certificate'), \
             patch.object(SUP.sys, 'argv', ['game-supervisor.py']), patch.dict(SUP.os.environ), \
             patch.object(SUP.signal, 'signal'), patch.object(SUP.time, 'sleep', side_effect=poll), \
             patch.object(SUP.subprocess, 'run', side_effect=docker):
            code = SUP.exit_status()
        saved = json.loads(receipt.read_text())
        self.assertEqual(saved['cycle'], state['cycle'])
        self.assertEqual(saved['node_id'], state['node_id'])
        self.assertEqual(timeline.count('stop'), 1)
        return code, saved, timeline

    def recover_start(self, phase, inject, **kwargs):
        code, saved, timeline = self.supervised_start(phase, inject, **kwargs)
        self.assertEqual(code, 0, timeline)
        self.assertEqual(saved['phase'], 'ready')
        self.assertEqual(saved['revision'], '17')
        self.assertFalse((self.root / 'reconciliation-required').exists())
        return timeline

    def timeout(self):
        raise subprocess.TimeoutExpired('docker', 5)

    def test_launch_registration_and_readiness_inspections_retry_in_place(self):
        def inject(key, timeline, *_):
            if (key == 'inspect-starting' and timeline.count(key) in (1, 3)
                    or key == 'inspect-assigning' and timeline.count(key) == 1):
                self.timeout()

        timeline = self.recover_start('starting', inject)
        self.assertGreaterEqual(timeline.count('inspect-starting'), 5)
        self.assertEqual(timeline.count('inspect-assigning'), 2)
        self.assertEqual(timeline.count('assignment-replace'), 1)
        self.assertNotIn('compose', timeline)

    def test_database_timeout_and_invalid_response_retry_within_startup_budget(self):
        def inject(key, timeline, *_):
            if key == 'database':
                if timeline.count(key) == 1:
                    self.timeout()
                if timeline.count(key) == 2:
                    return self.result('[]')

        timeline = self.recover_start('starting', inject)
        self.assertEqual(timeline[:3], ['database'] * 3)
        self.assertEqual(timeline.count('assignment-replace'), 1)

    def test_live_registration_and_readiness_log_errors_retain_phase(self):
        def inject(key, timeline, *_):
            if key == 'logs-starting' and timeline.count(key) == 1:
                self.timeout()
            if key == 'logs-assigning' and timeline.count(key) == 1:
                return self.result('readiness ready=true', code=1)

        timeline = self.recover_start('starting', inject)
        self.assertEqual(timeline.count('logs-starting'), 2)
        self.assertEqual(timeline.count('logs-assigning'), 2)
        self.assertEqual(timeline.count('assignment-replace'), 1)

    def test_unreadable_stopped_logs_do_not_create_a_registration_gap(self):
        def inject(key, timeline, *_):
            if key == 'logs-starting' and timeline.count(key) == 1:
                return self.result('Docker could not read logs', code=1)
            if key == 'assignment-replace':
                self.assertFalse((self.root / 'reconciliation-required').exists())

        code, saved, timeline = self.supervised_start('starting', inject, running=False)
        self.assertEqual(code, 78)
        self.assertEqual(timeline.count('logs-starting'), 2)
        self.assertIn('assignment-replace', timeline)
        self.assertEqual(saved['phase'], 'assigning')
        self.assertIn('stopped before readiness', (self.root / 'reconciliation-required').read_text())

    def test_lost_compose_response_uses_matching_container_with_flag_on_and_off(self):
        for flag in (False, True):
            with self.subTest(flag=flag):
                SUP.STOP = False
                self.node.write_text('[launch]\nauthorization_file = "old"\n')
                for file in (self.base / 'state').iterdir():
                    file.unlink()

                def inject(key, timeline, *_):
                    if key == 'compose':
                        self.timeout()
                    if key == 'inspect-starting' and 'compose' in timeline and timeline[-2] == 'compose':
                        self.timeout()

                timeline = self.recover_start('authorizing', inject, flag=flag)
                self.assertEqual(timeline.count('compose'), 1)
                self.assertEqual(timeline.count('authorization-issue'), 1)
                self.assertEqual(timeline.count('assignment-replace'), 1)

    def test_restart_observes_delayed_compose_without_recreating(self):
        def inject(key, timeline, *_):
            if key == 'inspect-starting' and timeline.count(key) <= 4:
                cycle = 'predecessor' if timeline.count(key) <= 2 else 'a' * 32
                return self.result(json.dumps([{'Id': 'game-id', 'Config': {'Labels': {
                    'io.oteryn.launch-cycle': cycle,
                }}, 'State': {'Running': False, 'Status': 'created'}}]))
            if key == 'logs-starting' and timeline.count(key) == 1:
                return self.result()

        timeline = self.recover_start('starting', inject, fields={'launch_attempted': True})
        self.assertNotIn('compose', timeline)
        self.assertEqual(timeline.count('logs-starting'), 2)

    def test_lost_ops_responses_wait_for_invocations_and_reconcile_exact_files(self):
        elapsed = 0

        def inject(key, timeline, *_):
            nonlocal elapsed
            if key in ('authorization-issue', 'assignment-replace') or (
                key.endswith('-reconcile') and timeline.count(key) == 1
            ):
                elapsed += 180
                self.timeout()
            if key == 'listing' and timeline[-2] != 'listing':
                return self.result('still-active-id')

        with patch.object(SUP.time, 'monotonic', side_effect=lambda: elapsed):
            timeline = self.recover_start('authorizing', inject)
        for mutate, reconcile in (('authorization-issue', 'authorization-reconcile'),
                                   ('assignment-replace', 'assignment-reconcile')):
            self.assertEqual(timeline.count(mutate), 1)
            self.assertEqual(timeline.count(reconcile), 2)
            start = timeline.index(mutate)
            self.assertEqual(timeline[start:start + 4], [mutate, 'listing', 'listing', reconcile])

    def test_reconcile_name_conflict_waits_for_existing_operation(self):
        def inject(key, timeline, _, request):
            if key == 'assignment-reconcile' and timeline.count(key) == 1:
                return self.result('container name already in use', code=1)
            if key == 'listing':
                request.write_bytes(b'exact durable input')
                if timeline.count(key) == 2:
                    return self.result('still-active-id')

        timeline = self.recover_start('assigning', inject, fields={'ops_attempted': True})
        self.assertEqual(timeline, ['database', 'inspect-assigning', 'listing', 'assignment-reconcile',
                                    'listing', 'listing', 'assignment-reconcile', 'inspect-assigning',
                                    'logs-assigning', 'stop'])

    def test_restarted_controller_waits_for_retained_ops_without_replacing(self):
        def inject(key, timeline, _, request):
            if key == 'listing' and timeline.count(key) == 1:
                return self.result('still-active-id')
            if key == 'listing':
                request.write_bytes(b'exact durable input')

        timeline = self.recover_start('assigning', inject, fields={'ops_attempted': True})
        self.assertEqual(timeline.count('assignment-reconcile'), 1)
        self.assertNotIn('assignment-replace', timeline)
        self.assertNotIn('compose', timeline)

    def test_lost_ops_without_durable_file_refuses_to_repeat_mutation(self):
        def inject(key, _timeline, launch, _request):
            if key == 'authorization-issue':
                launch.unlink()
                self.timeout()

        code, saved, timeline = self.supervised_start('authorizing', inject)
        self.assertEqual(code, 78)
        self.assertEqual(saved['phase'], 'authorizing')
        self.assertTrue(saved['ops_attempted'])
        self.assertEqual(timeline.count('authorization-issue'), 1)
        self.assertNotIn('compose', timeline)
        self.assertIn('authorization unresolved', (self.root / 'reconciliation-required').read_text())

    def test_wrong_readiness_cycle_cannot_publish_a_ready_receipt(self):
        def inject(key, *_):
            if key == 'inspect-assigning':
                return self.result('[{"Id":"wrong-id","Config":{"Labels":'
                                   '{"io.oteryn.launch-cycle":"wrong"}},"State":{"Running":true}}]')

        code, saved, timeline = self.supervised_start('starting', inject)
        self.assertEqual(code, 78)
        self.assertEqual(saved['phase'], 'assigning')
        self.assertNotIn('logs-assigning', timeline)
        self.assertIn('identity differs', (self.root / 'reconciliation-required').read_text())

    def test_receipt_read_is_bound_to_inspected_container_id(self):
        self.recover_start('starting', lambda *_: None, reused_name=True)


    def marker(self, data):
        (self.base / 'run').mkdir(exist_ok=True)
        (self.base / 'run/step-wait-receipts').write_bytes(data)

    def test_step_wait_marker_absent_keeps_default_off(self):
        self.assertEqual(SUP.step_wait_receipts(), '0')

    def test_step_wait_marker_enables_only_exact_one(self):
        for data, expected in [(b'1', '1'), (b'1\n', '1'), (b'0', '0'), (b'11', '0'),
                               (b'', '0'), (b' 1', '0'), (b'yes', '0'), (b'1' * 32, '0'),
                               (b'1\n\n', '0'), (b'\n1', '0'), (b'1\ngarbage', '0'),
                               (b'1\r\n', '0'), (b'1' + b'\n' * 4096, '0'),
                               (b'1\n' + b'x' * (1 << 20), '0')]:
            self.marker(data)
            self.assertEqual(SUP.step_wait_receipts(), expected, data)

    def test_step_wait_marker_refuses_symlink_and_directory(self):
        target = self.root / 'elsewhere'
        target.write_bytes(b'1')
        (self.base / 'run').mkdir()
        (self.base / 'run/step-wait-receipts').symlink_to(target)
        self.assertEqual(SUP.step_wait_receipts(), '0')
        (self.base / 'run/step-wait-receipts').unlink()
        (self.base / 'run/step-wait-receipts').mkdir()
        self.assertEqual(SUP.step_wait_receipts(), '0')

    def launch_environment(self):
        seen = {}

        def record(args, **_):
            if 'up' in args:
                seen['value'] = SUP.os.environ.get(SUP.STEP_WAIT_ENV)
            return self.result()
        with patch.dict(SUP.os.environ, {SUP.STEP_WAIT_ENV: 'stale'}), \
             patch.object(SUP, 'inspect', return_value=None), \
             patch.object(SUP, 'invoke', side_effect=record), \
             patch.object(SUP, 'wait_registration', return_value=False):
            SUP.start(self.state('starting'), {})
        return seen['value']

    def test_new_incarnation_exports_marker_state(self):
        self.assertEqual(self.launch_environment(), '0')
        self.marker(b'1')
        self.assertEqual(self.launch_environment(), '1')
        self.marker(b'0')
        self.assertEqual(self.launch_environment(), '0')

    def test_compose_passes_switch_to_game_only_default_off(self):
        text = Path(__file__).with_name('game-runtime.compose.yml').read_text()
        game, ops = text.split('\n  ops:\n')
        self.assertIn('      OTERYN_STEP_WAIT_RECEIPTS: ${OTERYN_STEP_WAIT_RECEIPTS:-0}\n', game)
        self.assertIn('      io.oteryn.step-wait-receipts: ${OTERYN_STEP_WAIT_RECEIPTS:-0}\n', game)
        self.assertNotIn('STEP_WAIT', ops)

if __name__ == '__main__':
    unittest.main()
