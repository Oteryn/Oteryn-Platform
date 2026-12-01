"""Focused custody/registration-gap tests; never contact a Docker daemon."""
import fcntl
import importlib.util
import json
import os
import runpy
import shlex
import shutil
import signal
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


class GameplayCertificateTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.root = root / 'controller'
        self.base = root / 'game'
        self.node = self.base / 'node/node.toml'
        caddy = root / 'caddy'
        source = caddy / 'acme/game.oteryn.com'
        secrets = self.node.parent / 'secrets'
        source.mkdir(parents=True)
        secrets.mkdir(parents=True)
        self.cert = source / 'game.oteryn.com.crt'
        self.key = source / 'game.oteryn.com.key'
        self.installed_cert = secrets / 'gameplay.crt'
        self.installed_key = secrets / 'gameplay.key'
        self.installed_cert.write_bytes(b'old cert')
        self.installed_key.write_bytes(b'old key')
        self.cert.write_bytes(b'new cert')
        self.key.write_bytes(b'new key')
        self.pending = self.root / 'certificate-restart-pending'
        self.running = 'old-container'
        self.restart_attempts = 0
        self.restart = self.replace_container

        for context in (
            patch.multiple(SUP, ROOT=self.root, BASE=self.base, NODE=self.node, CADDY_CERTIFICATES=caddy,
                           STOP=False),
            patch.object(SUP.os, 'geteuid', return_value=0),
            patch.object(SUP.os, 'fchown'),
            patch.object(SUP.subprocess, 'run', side_effect=self.run_command),
        ):
            context.start()
            self.addCleanup(context.stop)
        self.addCleanup(os.umask, os.umask(0o077))
        for signum in (signal.SIGTERM, signal.SIGINT):
            self.addCleanup(signal.signal, signum, signal.getsignal(signum))

    def replace_container(self):
        self.running = 'replacement-container'
        return 0

    def run_command(self, args, **kwargs):
        if args[0] == 'openssl':
            self.assertIn(args[-2:], [['-checkhost', 'game.oteryn.com'], ['-checkend', '0']])
            return subprocess.CompletedProcess(args, 0, '')
        if args == ['systemctl', 'try-restart', 'oteryn-game.service']:
            self.restart_attempts += 1
            return subprocess.CompletedProcess(args, self.restart(), '')
        if args == ['docker', 'inspect', 'oteryn-oracle-game-postgres-1']:
            value = [{'State': {'Health': {'Status': 'healthy'}}}]
            return subprocess.CompletedProcess(args, 0, json.dumps(value))
        if args == ['docker', 'inspect', SUP.CONTAINER]:
            value = [{'Config': {'Labels': {'io.oteryn.launch-cycle': 'retained'}},
                      'State': {'Running': bool(self.running)}}]
            return subprocess.CompletedProcess(args, 0, json.dumps(value))
        if args == ['docker', 'stop', '-t', '60', SUP.CONTAINER]:
            self.running = ''
            return subprocess.CompletedProcess(args, 0)
        self.assertEqual(args, ['docker', 'container', 'ls', '--quiet', '--filter', f'name=^/{SUP.CONTAINER}$'])
        value = self.running + '\n' if self.running else ''
        return subprocess.CompletedProcess(args, 0, value)

    def run_unit(self, unit):
        path = Path(__file__).with_name(unit)
        command = next(line.removeprefix('ExecStart=') for line in path.read_text().splitlines()
                       if line.startswith('ExecStart='))
        executable, script, *args = shlex.split(command)
        self.assertEqual(executable, '/usr/bin/python3')
        self.assertEqual(Path(script).name, Path(SPEC.origin).name)
        with patch.object(SUP.sys, 'argv', [script, *args]):
            return SUP.exit_status()

    def refresh(self):
        return self.run_unit('oteryn-game-certificate.service')

    def test_interrupted_refresh_retries_restart_after_both_files_match(self):
        atomic = SUP.atomic

        def interrupted_write(path, data, uid=0):
            atomic(path, data, uid)
            if path == self.installed_key:
                raise KeyboardInterrupt

        with patch.object(SUP, 'atomic', side_effect=interrupted_write), self.assertRaises(KeyboardInterrupt):
            self.refresh()
        self.assertEqual(self.installed_cert.read_bytes(), self.cert.read_bytes())
        self.assertEqual(self.installed_key.read_bytes(), self.key.read_bytes())
        self.assertEqual(self.restart_attempts, 0)

        self.assertEqual(self.refresh(), 0)
        self.assertEqual(self.running, 'replacement-container')
        self.assertFalse(self.pending.exists())
        self.assertEqual(self.refresh(), 0)
        self.assertEqual(self.restart_attempts, 1)

    def test_restart_refusal_retains_installed_certificate_for_retry(self):
        self.restart = lambda: 1
        self.assertEqual(self.refresh(), 78)
        self.assertEqual(self.running, 'old-container')
        self.restart = self.replace_container
        self.assertEqual(self.refresh(), 0)
        self.assertEqual(self.running, 'replacement-container')
        self.assertFalse(self.pending.exists())
        self.assertEqual(self.restart_attempts, 2)

    def test_restart_no_op_while_old_game_is_running_retains_pending(self):
        self.restart = lambda: 0
        self.assertEqual(self.refresh(), 78)
        self.assertTrue(self.pending.exists())
        self.restart = self.replace_container
        self.assertEqual(self.refresh(), 0)
        self.assertFalse(self.pending.exists())
        self.assertEqual(self.restart_attempts, 2)

    def test_partial_copy_and_source_rollback_replay_pending_restart(self):
        atomic = SUP.atomic

        def failed_key_write(path, data, uid=0):
            if path == self.installed_key:
                raise OSError('interrupted key publication')
            atomic(path, data, uid)

        with patch.object(SUP, 'atomic', side_effect=failed_key_write):
            self.assertEqual(self.refresh(), 78)
        self.assertEqual(self.installed_key.read_bytes(), b'old key')
        self.assertEqual(self.restart_attempts, 0)
        self.assertTrue(self.pending.exists())
        self.cert.write_bytes(b'old cert')
        self.key.write_bytes(b'old key')
        self.assertEqual(self.refresh(), 0)
        self.assertEqual(self.installed_cert.read_bytes(), b'old cert')
        self.assertEqual(self.running, 'replacement-container')
        self.assertFalse(self.pending.exists())

    def run_retained_controller(self):
        identity = '01a13fcf-b7f0-793a-af1c-8b8061a587d4'
        self.root.mkdir(exist_ok=True)
        (self.root / 'current.json').write_text(json.dumps(dict(cycle='retained', phase='ready')))
        (self.root / 'migration-baseline.json').write_text(json.dumps(
            dict(previous=identity, world_id=identity, channel_id=identity)))
        self.node.write_text(f'[scope]\nworld_id = "{identity}"\nchannel_id = "{identity}"\n')
        # Simulate the controller being interrupted after resuming its retained Game.
        with patch.object(SUP.time, 'sleep', side_effect=KeyboardInterrupt), \
             patch.object(SUP, 'stop_game'), self.assertRaises(KeyboardInterrupt):
            self.run_unit('oteryn-game.service')

    def test_startup_copy_for_retained_game_records_restart_for_refresh(self):
        self.run_retained_controller()
        self.assertEqual(self.installed_cert.read_bytes(), self.cert.read_bytes())
        self.assertEqual(self.refresh(), 0)
        self.assertEqual(self.running, 'replacement-container')
        self.assertFalse(self.pending.exists())

    def test_confirming_restart_preserves_concurrent_startup_update(self):
        def restart_during_startup():
            self.cert.write_bytes(b'newer cert')
            self.key.write_bytes(b'newer key')
            self.run_retained_controller()
            self.running = ''
            return 0

        self.restart = restart_during_startup
        self.assertEqual(self.refresh(), 0)
        self.assertEqual(self.installed_cert.read_bytes(), b'newer cert')
        self.assertTrue(self.pending.exists())
        # try-restart succeeds without starting an inactive unit.
        self.restart = lambda: 0
        self.assertEqual(self.refresh(), 0)
        self.assertEqual(self.running, '')
        self.assertFalse(self.pending.exists())
        self.assertEqual(self.refresh(), 0)
        self.assertEqual(self.restart_attempts, 2)

    def test_symlink_key_refuses_entire_update_without_restart(self):
        self.installed_key.unlink()
        self.installed_key.symlink_to(self.key)
        self.assertEqual(self.refresh(), 78)
        self.assertEqual(self.installed_cert.read_bytes(), b'old cert')
        self.assertEqual(self.key.read_bytes(), b'new key')
        self.assertEqual(self.restart_attempts, 0)
        self.assertFalse(self.pending.exists())

    def test_refresh_installs_only_the_validated_certificate_snapshot(self):
        def rotate_after_validation(args, **kwargs):
            result = self.run_command(args, **kwargs)
            if args[-2:] == ['-checkend', '0']:
                self.cert.write_bytes(b'a different, unvalidated certificate')
            return result

        with patch.object(SUP.subprocess, 'run', side_effect=rotate_after_validation):
            self.assertEqual(self.refresh(), 0)
        self.assertEqual(self.installed_cert.read_bytes(), b'new cert')
        self.assertEqual(self.running, 'replacement-container')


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
        for signum in (signal.SIGTERM, signal.SIGINT):
            self.addCleanup(signal.signal, signum, signal.getsignal(signum))

    def state(self, phase='authorizing'):
        return dict(cycle='a' * 32, phase=phase, previous='01a13fcf-b7f0-793a-af1c-8b8061a587d4',
                    launch='launch-retained.json')

    def result(self, text='', code=0):
        return subprocess.CompletedProcess([], code, text)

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

    def test_sigterm_during_database_probe_stops_game_under_controller_lock(self):
        state = self.state('ready')
        identity = state['previous']
        state['node_id'] = identity
        retained = self.root / 'current.json'
        original = json.dumps(state)
        retained.write_text(original)
        (self.root / 'migration-baseline.json').write_text(json.dumps(
            dict(previous=identity, world_id=identity, channel_id=identity),
        ))
        self.node.write_text(f'[scope]\nworld_id = "{identity}"\nchannel_id = "{identity}"\n')
        lock = self.root / 'lock'
        probe = ['docker', 'inspect', 'oteryn-oracle-game-postgres-1']
        stop = ['docker', 'stop', '-t', '60', SUP.CONTAINER]
        verify = ['docker', 'container', 'ls', '--quiet', '--filter', f'name=^/{SUP.CONTAINER}$']

        for health in ('starting', 'healthy', 'timed out'):
            with self.subTest(health=health):
                commands = []
                serving = True

                def docker(args, **kwargs):
                    nonlocal serving
                    commands.append(args)
                    with lock.open('r') as contender, self.assertRaises(BlockingIOError):
                        fcntl.flock(contender, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    if args == probe:
                        # Verify the handler before raising the real signal in this process.
                        self.assertIs(signal.getsignal(signal.SIGTERM), SUP.request_stop)
                        signal.raise_signal(signal.SIGTERM)
                        self.assertLess(kwargs['timeout'], 5)
                        if health == 'timed out':
                            raise subprocess.TimeoutExpired(args, kwargs['timeout'])
                        return self.result(json.dumps([{'State': {'Health': {'Status': health}}}]))
                    if args == stop:
                        serving = False
                        return self.result()
                    self.assertEqual(args, verify)
                    return self.result(b'game-id\n' if serving else b'')

                with patch.object(SUP, 'STOP', False), \
                     patch.object(SUP.os, 'geteuid', return_value=0), \
                     patch.object(SUP.sys, 'argv', ['game-supervisor.py']), \
                     patch.object(SUP.subprocess, 'run', side_effect=docker), \
                     patch.object(SUP, 'copy_certificate') as certificate, \
                     patch.object(SUP.time, 'sleep') as sleep:
                    SUP.main()
                self.assertEqual(commands, [probe, stop, verify])
                certificate.assert_not_called()
                sleep.assert_not_called()
                self.assertEqual(retained.read_text(), original)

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
        current = {'Config': {'Labels': {'io.oteryn.launch-cycle': state['cycle']}},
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
