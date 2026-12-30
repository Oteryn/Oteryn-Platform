"""Focused custody/registration-gap tests; never contact a Docker daemon."""
import fcntl
from contextlib import redirect_stderr
import importlib.util
import io
import json
import os
import runpy
import shutil
import signal
import socket
import ssl
import threading
from contextlib import contextmanager
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

SPEC = importlib.util.spec_from_file_location('oracle_supervisor', Path(__file__).with_name('game-supervisor.py'))
SUP = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(SUP)
REAL_INVOKE = SUP.invoke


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
            # A new database gets every role and the local rule that pg_basebackup needs.
            sql = (root / 'init/10-game-roles.sql').read_text()
            self.assertTrue(sql.startswith('\\set ON_ERROR_STOP on\n'))
            self.assertTrue(sql.endswith(DB.game_groups_sql()))
            for created in ('oteryn_game_owner', 'oteryn_game_runtime_login'):
                self.assertLess(sql.index('CREATE ROLE ' + created), sql.index(DB.game_groups_sql()))
            hba = (root / 'config/pg_hba.conf').read_text().splitlines()
            self.assertEqual([line for line in hba if 'replication' in line],
                             ['local replication postgres peer', 'host replication all all reject'])
            self.assertLess(hba.index('local replication postgres peer'), hba.index('local all all reject'))

    def test_game_groups_are_exactly_the_listed_ones_with_the_least_privilege(self):
        expected = {
            'oteryn_game_admin_read': 'INHERIT', 'oteryn_game_admin_sql_read': 'NOINHERIT',
            'oteryn_game_host_supervisor': 'NOINHERIT', 'oteryn_game_offline_admin': 'NOINHERIT',
            'oteryn_game_offline_executor': 'NOINHERIT', 'oteryn_game_analytics_spool_reader': 'NOINHERIT',
        }
        lines = []
        for role, inherit in expected.items():
            lines += [
                f"SELECT 'CREATE ROLE {role}' WHERE NOT EXISTS"
                f" (SELECT FROM pg_roles WHERE rolname = '{role}') \\gexec",
                f'ALTER ROLE {role} NOLOGIN {inherit} NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS;',
                f'GRANT {role} TO oteryn_game_owner WITH ADMIN TRUE, INHERIT FALSE, SET FALSE;',
            ]
        lines.append('GRANT SET ON PARAMETER log_parameter_max_length, log_statement, log_min_duration_statement'
                     ' TO oteryn_game_runtime_login;')
        self.assertEqual(DB.game_groups_sql().splitlines(), lines)

    def test_ensure_roles_updates_a_running_database_and_nothing_else(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            root.chmod(0o700)
            real = Path.lstat

            def owned_by_root(path):
                fields = list(real(path))
                fields[4] = 0
                return os.stat_result(fields)

            self.addCleanup(os.umask, os.umask(0o077))
            with patch.object(DB, 'ROOT', root), patch.object(DB.os, 'geteuid', return_value=0), \
                    patch.object(Path, 'lstat', owned_by_root), patch('sys.stdout', new=io.StringIO()), \
                    patch.object(DB.subprocess, 'run') as run:
                DB.main('ensure-roles')
            run.assert_called_once()
            command = run.call_args.args[0]
            self.assertEqual(command[:6], ['docker', 'exec', '-i', '--user', 'postgres', DB.POSTGRES])
            for option in ('ON_ERROR_STOP=1', '--single-transaction'):
                self.assertIn(option, command)
            self.assertEqual(run.call_args.kwargs['input'], DB.game_groups_sql())
            self.assertTrue(run.call_args.kwargs['check'])
            self.assertEqual({path.name for path in root.iterdir()}, {'postgres-tls.lock'})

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
                 patch.object(DB.subprocess, 'check_output', return_value='true\n') as inspect, \
                 patch.object(DB, 'verify_served_certificate') as verify:
                with self.assertRaises(subprocess.CalledProcessError):
                    DB.renew_server_certificate()
                renewed = cert.read_bytes()
                self.assertTrue((root / 'postgres-tls-reload-pending').exists())
                DB.renew_server_certificate()
                DB.renew_server_certificate()
                self.assertEqual(inspect.call_count, 3)
                self.assertEqual(verify.call_count, 2)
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
        self.controller_root = self.root / 'game-controller'
        self.controller_root.mkdir()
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

    def issue_gameplay_pair(self, name, hostname='game.oteryn.com', days=1):
        cert = self.root / (name + '.crt')
        key = cert.with_suffix('.key')
        request = cert.with_suffix('.csr')
        subprocess.run(
            ['openssl', 'req', '-new', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-nodes',
             '-subj', '/CN=' + hostname, '-addext', 'subjectAltName=DNS:' + hostname,
             '-keyout', str(key), '-out', str(request)], check=True, capture_output=True)
        subprocess.run(
            ['openssl', 'x509', '-req', '-in', str(request), '-signkey', str(key),
             '-days', str(days), '-copy_extensions', 'copy', '-out', str(cert)],
            check=True, capture_output=True)
        return cert

    def pair(self, cert):
        return cert.read_bytes(), cert.with_suffix('.key').read_bytes()

    def installed(self):
        return tuple(path.read_bytes() for path in self.targets)

    def install_pair(self, pair):
        for path, data in zip(self.targets, pair):
            path.write_bytes(data)

    def gameplay_certificates(self):
        self.cert = self.issue_gameplay_pair('renewed')
        self.previous = self.pair(self.issue_gameplay_pair('previous'))
        secrets = self.base / 'node/secrets'
        secrets.mkdir()
        self.targets = secrets / 'gameplay.crt', secrets / 'gameplay.key'
        self.install_pair(self.previous)
        return self.cert, secrets

    def refresh_entry_point(self, cert, invoke):
        previous_umask = os.umask(0o077)
        self.addCleanup(os.umask, previous_umask)

        def command(args, **kwargs):
            # Certificate validation runs real OpenSSL on the exact pair.
            if args[0] == 'openssl':
                return REAL_INVOKE(args, **kwargs)
            return invoke(args, **kwargs)

        self.enterContext(patch.object(SUP.os, 'geteuid', return_value=0))
        self.enterContext(patch.object(SUP.sys, 'argv', ['game-supervisor.py', '--refresh-certificate']))
        self.enterContext(patch.object(Path, 'glob', return_value=[cert]))
        self.enterContext(patch.object(SUP, 'invoke', side_effect=command))

    def test_legacy_acknowledged_certificate_upgrades_without_restart(self):
        cert, _ = self.gameplay_certificates()
        pair = self.pair(cert)
        self.install_pair(pair)
        SUP.atomic(self.root / 'certificate-refresh.json',
                   json.dumps(dict(generation='legacy', pending=False)).encode())
        restarts = []
        self.refresh_entry_point(cert, lambda args, **_: restarts.append(args))

        SUP.main()

        self.assertEqual(restarts, [])
        self.assertEqual(SUP.certificate_refresh_state(),
                         dict(generation='legacy:' + SUP.pair_digest(pair), pending=False))

    def test_legacy_pending_certificate_can_be_acknowledged(self):
        cert, _ = self.gameplay_certificates()
        pair = self.pair(cert)
        self.install_pair(pair)
        pending = dict(generation='legacy', pending=True)
        SUP.atomic(self.root / 'certificate-refresh.json', json.dumps(pending).encode())
        self.refresh_entry_point(cert, lambda *_args, **_kwargs: self.fail('unexpected restart'))

        with SUP.certificate_lock():
            self.assertEqual(SUP.copy_certificate(launch=True), 'legacy')
            SUP.acknowledge_certificate('other-generation')
            self.assertEqual(SUP.certificate_refresh_state(), pending)
            SUP.acknowledge_certificate('legacy')

        self.assertEqual(SUP.certificate_refresh_state(),
                         dict(generation='legacy:' + SUP.pair_digest(pair), pending=False))

    def test_certificate_refresh_retries_an_interrupted_restart(self):
        cert, secrets = self.gameplay_certificates()
        restarts = []

        def invoke(args, **_):
            if args[0] == 'systemctl':
                self.assertEqual(args, ['systemctl', 'try-restart', 'oteryn-game.service'])
                self.assertEqual((secrets / 'gameplay.crt').read_bytes(), cert.read_bytes())
                self.assertEqual((secrets / 'gameplay.key').read_bytes(), cert.with_suffix('.key').read_bytes())
                restarts.append(args)
                if len(restarts) == 1:
                    raise KeyboardInterrupt

        self.refresh_entry_point(cert, invoke)
        with self.assertRaises(KeyboardInterrupt):
            SUP.main()
        SUP.main()
        self.assertEqual(len(restarts), 2)
        # try-restart can return successfully before Game is ready, or do
        # nothing when the service is stopped.
        self.assertTrue(SUP.certificate_refresh_state()['pending'])

    def test_certificate_refresh_recovers_a_partial_copy(self):
        cert, secrets = self.gameplay_certificates()
        commands = []
        self.refresh_entry_point(cert, lambda args, **_: commands.append(args))
        atomic = SUP.atomic
        key = secrets / 'gameplay.key'

        def interrupt_key_write(path, data, uid=0):
            if path == key:
                raise KeyboardInterrupt
            atomic(path, data, uid)

        with patch.object(SUP, 'atomic', side_effect=interrupt_key_write), self.assertRaises(KeyboardInterrupt):
            SUP.main()
        self.assertTrue(SUP.certificate_refresh_state()['pending'])
        self.assertEqual((secrets / 'gameplay.crt').read_bytes(), cert.read_bytes())
        self.assertEqual(key.read_bytes(), self.previous[1])
        self.assertFalse(any(args[0] == 'systemctl' for args in commands))
        SUP.main()
        self.assertEqual(key.read_bytes(), cert.with_suffix('.key').read_bytes())
        self.assertEqual(commands[-1], ['systemctl', 'try-restart', 'oteryn-game.service'])

    def test_certificate_refresh_refuses_symlinked_key_before_install(self):
        cert, secrets = self.gameplay_certificates()
        key = cert.with_suffix('.key')
        key.unlink()
        key.symlink_to(secrets / 'gameplay.key')
        commands = []
        self.refresh_entry_point(cert, lambda args, **_: commands.append(args))
        with self.assertRaisesRegex(RuntimeError, 'certificate symlink refused'):
            SUP.main()
        self.assertEqual(self.installed(), self.previous)
        self.assertIsNone(SUP.certificate_refresh_state())
        self.assertEqual(commands, [])

    def test_certificate_refresh_acknowledges_the_ready_launch_generation(self):
        cert, secrets = self.gameplay_certificates()
        # Legacy installs can already have matching files with no load receipt.
        (secrets / 'gameplay.crt').write_bytes(cert.read_bytes())
        (secrets / 'gameplay.key').write_bytes(cert.with_suffix('.key').read_bytes())
        state = self.state('starting')
        identity = state['previous']
        (self.root / 'migration-baseline.json').write_text(
            json.dumps(dict(previous=identity, world_id=identity, channel_id=identity, node_identity='test')))
        self.node.write_text(f'[scope]\nworld_id = "{identity}"\nchannel_id = "{identity}"\n')
        SUP.save(state)
        current = {'Id': 'game-id', 'Config': {'Labels': {'io.oteryn.launch-cycle': state['cycle']}},
                   'State': {'Running': True}}
        restarts = []

        def invoke(args, **_):
            if args[0] == 'systemctl':
                restarts.append(args)
            if 'up' in args:
                self.assertTrue(SUP.certificate_refresh_state()['pending'])
            if args[:2] == ['docker', 'inspect']:
                return self.result('[{"State":{"Health":{"Status":"healthy"}}}]')
            if args[:2] == ['docker', 'logs']:
                self.assertTrue(SUP.certificate_refresh_state()['pending'])
                return self.result(f'event=registered node_id={identity} registration_revision=1\nreadiness ready=true')
            return self.result()

        self.refresh_entry_point(cert, invoke)
        SUP.main()
        pending = SUP.certificate_refresh_state()
        self.assertTrue(pending['pending'])
        with SUP.certificate_lock():
            SUP.acknowledge_certificate('stale-generation')
        self.assertEqual(SUP.certificate_refresh_state(), pending)

        with patch.object(SUP, 'inspect', side_effect=[None, None, current, current]), \
             patch.object(SUP, 'ops', return_value=self.result()), patch.object(SUP.signal, 'signal'), \
             patch.dict(SUP.os.environ), patch.object(SUP, 'pause', side_effect=SUP.request_stop):
            SUP.supervise()

        self.assertEqual(SUP.certificate_refresh_state(), dict(pending, pending=False))
        SUP.main()
        self.assertEqual(len(restarts), 1)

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

    @contextmanager
    def controller(self, docker):
        handlers = {sig: signal.getsignal(sig) for sig in (signal.SIGTERM, signal.SIGINT)}
        previous_umask = os.umask(0o077)
        try:
            with patch.object(SUP.os, 'geteuid', return_value=0), \
                 patch.object(SUP.sys, 'argv', ['game-supervisor.py']), \
                 patch.object(SUP.subprocess, 'run', side_effect=docker), \
                 patch.object(SUP, 'copy_certificate', return_value=None) as copy_certificate, \
                 patch.object(SUP, 'pause'), patch.dict(SUP.os.environ):
                yield copy_certificate
        finally:
            for sig, handler in handlers.items():
                signal.signal(sig, handler)
            os.umask(previous_umask)

    def test_sigterm_after_stopped_inspection_retains_ready_cycle(self):
        state = self.retained_ready()
        receipt = self.root / 'current.json'
        retained = receipt.read_bytes()
        node = self.node.read_bytes()
        stopped = {'Id': 'game-id', 'Config': {'Labels': {'io.oteryn.launch-cycle': state['cycle']}},
                   'State': {'Running': False}}
        effects = []

        def docker(args, **_):
            if args[:2] == ['docker', 'inspect']:
                return self.result('[{"State":{"Health":{"Status":"healthy"}}}]')
            if args[:3] == ['docker', 'container', 'inspect']:
                signal.raise_signal(signal.SIGTERM)
                return self.result(json.dumps([stopped]))
            if args[:2] == ['docker', 'compose']:
                effects.append(args)
            return self.result()

        with self.controller(docker):
            self.assertEqual(SUP.exit_status(), 0)
        self.assertEqual(receipt.read_bytes(), retained)
        self.assertEqual(self.node.read_bytes(), node)
        self.assertEqual(effects, [])
        self.assertFalse((self.root / 'reconciliation-required').exists())

    def test_sigterm_during_database_probe_skips_remaining_startup(self):
        state = self.retained_ready()
        receipt = (self.root / 'current.json').read_bytes()
        running = {'Id': 'game-id', 'Config': {'Labels': {'io.oteryn.launch-cycle': state['cycle']}},
                   'State': {'Running': True}}
        inspections = []

        def docker(args, **_):
            if 'inspect' in args:
                inspections.append(args)
                signal.raise_signal(signal.SIGTERM)
                if args[1] == 'inspect':
                    return self.result('[{"State":{"Health":{"Status":"healthy"}}}]')
                return self.result(json.dumps([running]))
            return self.result()

        with self.controller(docker) as copy_certificate:
            # Avoid terminating the test runner if a regression leaves SIGTERM unhandled at startup.
            signal.signal(signal.SIGTERM, lambda *_: None)
            self.assertEqual(SUP.exit_status(), 0)
        copy_certificate.assert_not_called()
        self.assertEqual(len(inspections), 1)
        self.assertEqual((self.root / 'current.json').read_bytes(), receipt)

    def test_sigterm_during_retained_launch_inspection_defers_compose(self):
        state = self.retained_ready()
        state.update(cycle='b' * 32, phase='starting')
        SUP.save(state)
        launch = self.base / 'state' / state['launch']
        launch.write_bytes(b'retained authorization')
        receipt = self.root / 'current.json'
        retained = receipt.read_bytes()
        inspections = 0
        effects = []

        def docker(args, **_):
            nonlocal inspections
            if args[:2] == ['docker', 'inspect']:
                return self.result('[{"State":{"Health":{"Status":"healthy"}}}]')
            if args[:3] == ['docker', 'container', 'inspect']:
                inspections += 1
                if inspections == 2:
                    signal.raise_signal(signal.SIGTERM)
                return self.result(code=1)
            if args[:2] == ['docker', 'compose']:
                effects.append(args)
            return self.result()

        with self.controller(docker):
            self.assertEqual(SUP.exit_status(), 0)
        self.assertEqual(inspections, 2)
        self.assertEqual(effects, [])
        self.assertEqual(receipt.read_bytes(), retained)
        self.assertEqual(launch.read_bytes(), b'retained authorization')
        self.assertFalse((self.root / 'reconciliation-required').exists())

    def test_shutdown_before_ops_invocation_leaves_no_attempt_marker(self):
        state = self.state('authorizing')
        SUP.save(state)
        receipt = self.root / 'current.json'
        calls = []
        persist = SUP.save

        def save(current):
            persist(current)
            if current.get('ops_attempted'):
                SUP.request_stop()

        def invoke(args, **_):
            calls.append(args)
            return self.result()

        resolve = (state['launch'], lambda: ['issue', '--file', state['launch']],
                   ['reconcile', '--file', state['launch']], 'launch authorization unresolved')
        with patch.multiple(SUP, STOP_DEADLINE=None), patch.object(SUP, 'save', side_effect=save), \
             patch.object(SUP, 'invoke', side_effect=invoke):
            with self.assertRaises(SUP.ShutdownRequested):
                SUP.resolve_ops(state, 'authorization', *resolve)
        self.assertEqual(calls, [])
        self.assertNotIn('ops_attempted', json.loads(receipt.read_text()))
        with patch.multiple(SUP, STOP=False, STOP_DEADLINE=None), patch.object(SUP, 'invoke', side_effect=invoke):
            self.assertTrue(SUP.resolve_ops(state, 'authorization', *resolve))
        self.assertEqual(len(calls), 1)
        self.assertIn('issue', calls[0])
        self.assertFalse((self.root / 'reconciliation-required').exists())

    def test_sigterm_defers_durable_operation_reconcile_to_next_start(self):
        ready = self.retained_ready()
        receipt = self.root / 'current.json'
        for operation, phase, action in [('authorization', 'authorizing', 'issue'),
                                         ('assignment', 'assigning', 'replace')]:
            with self.subTest(operation=operation):
                SUP.STOP = False
                state = dict(ready, phase=phase)
                SUP.save(state)
                retained = receipt.read_bytes()
                commands = []
                restarting = False
                flag = '--file' if operation == 'authorization' else '--request'
                running = {'Id': 'game-id', 'Config': {'Labels': {'io.oteryn.launch-cycle': state['cycle']}},
                           'State': {'Running': True}}

                def docker(args, **_):
                    if args[:2] == ['docker', 'inspect']:
                        return self.result('[{"State":{"Health":{"Status":"healthy"}}}]')
                    if args[:3] == ['docker', 'container', 'inspect']:
                        if restarting and (phase == 'assigning' or ['up'] in commands):
                            return self.result(json.dumps([running]))
                        return self.result(code=1)
                    if args[:2] == ['docker', 'logs']:
                        return self.result(f'event=registered node_id={state["node_id"]} '
                                           f'registration_revision={state["revision"]}\nreadiness ready=true\n')
                    if args[:2] == ['docker', 'compose']:
                        if 'up' in args:
                            commands.append(['up'])
                            return self.result()
                        index = args.index('ops')
                        command = args[index + 1:index + 3]
                        commands.append(command)
                        if command == [operation, action]:
                            request = self.base / 'state' / args[args.index(flag) + 1]
                            request.write_bytes(b'retained exact request')
                            signal.raise_signal(signal.SIGTERM)
                            return self.result(code=1)
                        if command == [operation, 'reconcile']:
                            request = self.base / 'state' / args[args.index(flag) + 1]
                            self.assertEqual(request.read_bytes(), b'retained exact request')
                    return self.result()

                with self.controller(docker):
                    status = SUP.exit_status()
                self.assertEqual(commands, [[operation, action]])
                self.assertEqual(status, 0)
                # Only the pre-invocation marker is added; the signal changes nothing else.
                self.assertEqual(json.loads(receipt.read_bytes()), dict(json.loads(retained), ops_attempted=True))
                self.assertFalse((self.root / 'reconciliation-required').exists())

                restarting = True
                with patch.multiple(SUP, STOP=False), self.controller(docker), \
                     patch.object(SUP, 'pause', side_effect=SUP.request_stop):
                    self.assertEqual(SUP.exit_status(), 0)
                expected = [[operation, action], [operation, 'reconcile']]
                if operation == 'authorization':
                    expected.extend([['up'], ['assignment', 'replace']])
                self.assertEqual(commands, expected)
                resumed = json.loads(receipt.read_bytes())
                self.assertEqual(resumed['cycle'], state['cycle'])
                self.assertEqual(resumed['phase'], 'ready')
                self.assertFalse((self.root / 'reconciliation-required').exists())

    def test_sigterm_retries_stop_and_verification_under_the_lock(self):
        state = self.retained_ready()
        receipt = (self.root / 'current.json').read_bytes()
        running = {'Id': 'game-id', 'Config': {'Labels': {'io.oteryn.launch-cycle': state['cycle']}},
                   'State': {'Running': True}}
        stop_attempts = []
        verifications = []

        def docker(args, **kwargs):
            if args[:2] == ['docker', 'inspect']:
                return self.result('[{"State":{"Health":{"Status":"healthy"}}}]')
            if args[:3] == ['docker', 'container', 'inspect']:
                signal.raise_signal(signal.SIGTERM)
                return self.result(json.dumps([running]))
            with (self.root / 'lock').open('r') as contender, self.assertRaises(BlockingIOError):
                fcntl.flock(contender, fcntl.LOCK_EX | fcntl.LOCK_NB)
            if args[:2] == ['docker', 'stop']:
                stop_attempts.append(args)
                if len(stop_attempts) == 1:
                    return self.result(code=1)
                running['State']['Running'] = False
                return self.result()
            self.assertEqual(args[:3], ['docker', 'container', 'ls'])
            self.assertTrue(kwargs['check'])
            verifications.append(args)
            if len(verifications) == 1:
                raise subprocess.CalledProcessError(1, args)
            return self.result('game-id' if running['State']['Running'] else '')

        with self.controller(docker):
            status = SUP.exit_status()
        self.assertEqual(len(stop_attempts), 2)
        self.assertEqual(len(verifications), 2)
        self.assertEqual(status, 0)
        self.assertFalse(running['State']['Running'])
        with (self.root / 'lock').open('r') as contender:
            fcntl.flock(contender, fcntl.LOCK_EX | fcntl.LOCK_NB)
        self.assertEqual((self.root / 'current.json').read_bytes(), receipt)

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
                     patch.object(SUP, 'pause', side_effect=poll), \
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
                     patch.object(SUP, 'copy_certificate', return_value=None), \
                     patch.object(SUP.signal, 'signal'), \
                     patch.object(SUP, 'pause', side_effect=poll), patch.dict(SUP.os.environ), \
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
                     patch.object(SUP, 'pause') as sleep:
                    SUP.main()
                self.assertEqual(commands, [probe, stop, verify])
                certificate.assert_not_called()
                sleep.assert_not_called()
                self.assertEqual(retained.read_text(), original)

    def test_service_restart_keeps_pending_game_migrations_fenced(self):
        actions = self.root / 'actions'
        actions.mkdir()
        pending = actions / 'game-pending.json'
        boot = Path('/proc/sys/kernel/random/boot_id').read_text().strip()
        identity = '01a13fcf-b7f0-793a-af1c-8b8061a587d4'
        (self.controller_root / 'migration-baseline.json').write_text(json.dumps(
            dict(previous=identity, world_id=identity, channel_id=identity)))
        (self.controller_root / 'current.json').write_text(json.dumps(self.state(phase='starting')))
        self.node.write_text(f'[scope]\nworld_id = "{identity}"\nchannel_id = "{identity}"\n')

        def command(args, **options):
            if args[:3] == ['docker', 'container', 'inspect']:
                return self.result(code=1)
            if args[:2] == ['docker', 'inspect']:
                return self.result('[{"State":{"Health":{"Status":"healthy"}}}]')
            if 'up' in args:
                SUP.request_stop()
            return self.result()

        for entry in ({'phase': 'prepared'}, {'phase': 'schema_unknown'}, {'phase': 'schema_known'},
                      {'phase': 'launching', 'launch_boot': 'previous', 'launch_deadline': 160},
                      {'phase': 'launching', 'launch_boot': boot, 'launch_deadline': 99},
                      {'phase': 'launching', 'launch_boot': boot, 'launch_deadline': 160},
                      {'phase': 'ready'}):
            with self.subTest(entry=entry):
                pending.write_text(json.dumps(entry))
                # Each service start begins from the same retained, not yet launched cycle.
                (self.controller_root / 'current.json').write_text(json.dumps(self.state(phase='starting')))
                allowed = entry['phase'] == 'ready' or entry.get('launch_boot') == boot and entry['launch_deadline'] > 100
                with patch.multiple(SUP, ROOT=self.controller_root, STOP=False, STOP_DEADLINE=None), \
                     patch.object(SUP.time, 'monotonic', return_value=100), \
                     patch.object(SUP, 'pause'), patch.object(SUP, 'signal'), \
                     patch.object(SUP, 'copy_certificate', return_value=None), \
                     patch.object(SUP, 'step_wait_receipts', return_value='0'), \
                     patch.object(SUP.os, 'geteuid', return_value=0), \
                     patch.object(SUP.sys, 'argv', ['game-supervisor.py']), \
                     patch.object(SUP.subprocess, 'run', side_effect=command) as docker, \
                     redirect_stderr(io.StringIO()) as output:
                    result = SUP.exit_status()
                self.assertEqual(result, 0 if allowed else 78, output.getvalue())
                self.assertEqual(any('up' in item.args[0] for item in docker.call_args_list), allowed)
                if not allowed:
                    self.assertIn('pending Game deployment requires explicit reconciliation', output.getvalue())
                self.assertEqual(json.loads(pending.read_text()), entry)

    def test_game_start_checks_pending_launch_deadline_at_docker_admission(self):
        actions = self.root / 'actions'
        actions.mkdir()
        pending = actions / 'game-pending.json'
        boot = Path('/proc/sys/kernel/random/boot_id').read_text().strip()
        pending.write_text(json.dumps({'phase': 'launching', 'launch_boot': boot, 'launch_deadline': 160}))
        with patch.object(SUP, 'ROOT', self.controller_root), patch.object(SUP, 'inspect', return_value=None), \
             patch.object(SUP, 'wait_registration', return_value=False), \
             patch.object(SUP, 'step_wait_receipts', return_value='false'), \
             patch.object(SUP, 'invoke', return_value=Mock(returncode=0)) as invoke:
            with patch.object(SUP.time, 'monotonic', return_value=160), \
                 self.assertRaisesRegex(RuntimeError, 'explicit reconciliation'):
                SUP.start(self.state(phase='starting'), {})
            invoke.assert_not_called()
            with patch.object(SUP.time, 'monotonic', return_value=159):
                SUP.start(self.state(phase='starting'), {})
            invoke.assert_called_once_with(SUP.COMPOSE + ['up', '-d', '--no-deps', '--force-recreate', 'game'],
                                           check=False)

    def test_shutdown_unconfirmed_is_retryable_under_the_controller_lock(self):
        lock = self.root / 'lock'
        (self.root / 'reconciliation-required').touch()
        for running in (self.result('game-id'), self.result(code=1)):
            with self.subTest(running=running):
                now = 0
                attempts = []

                def sleep(seconds):
                    nonlocal now
                    now += seconds

                def docker(args, *, timeout, **_):
                    with lock.open('r') as contender, self.assertRaises(BlockingIOError):
                        fcntl.flock(contender, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    self.assertLessEqual(now + timeout, SUP.SHUTDOWN_BUDGET)
                    sleep(timeout)
                    attempts.append(args)
                    if args[1] == 'stop':
                        return self.result(code=1)
                    if running.returncode:
                        raise subprocess.CalledProcessError(running.returncode, args)
                    return running

                with self.controller(docker), patch.object(SUP.time, 'monotonic', side_effect=lambda: now), \
                     patch.object(SUP, 'pause', side_effect=sleep):
                    self.assertEqual(SUP.exit_status(), 1)
                self.assertGreater(len(attempts), 2)
                self.assertEqual(now, SUP.SHUTDOWN_BUDGET)

        with patch.object(SUP.os, 'geteuid', return_value=0), \
             patch.object(SUP.sys, 'argv', ['game-supervisor.py']), \
             patch.object(SUP.subprocess, 'run', side_effect=[self.result(code=1), self.result()]):
            self.assertEqual(SUP.exit_status(), 78)

    def test_game_host_defaults_to_production_and_a_wrong_name_is_refused(self):
        def load(**environment):
            inherited = {key: value for key, value in os.environ.items() if key != 'OTERYN_EDGE_GAME_HOST'}
            spec = importlib.util.spec_from_file_location('configured_supervisor', SUP.__file__)
            module = importlib.util.module_from_spec(spec)
            with patch.dict(os.environ, inherited | environment, clear=True):
                spec.loader.exec_module(module)
            return module

        self.assertEqual(load().GAME_HOST, 'game.oteryn.com')
        configured = load(OTERYN_EDGE_GAME_HOST='test-game.oteryn.com')
        certificates = self.root / 'certificates'
        site = certificates / 'acme/test-game.oteryn.com'
        site.mkdir(parents=True)
        (certificates / 'acme/game.oteryn.com').mkdir()
        for suffix in ('crt', 'key'):
            (site / f'test-game.oteryn.com.{suffix}').write_text(suffix)
            (certificates / f'acme/game.oteryn.com/game.oteryn.com.{suffix}').write_text('production')
        with patch.object(configured, 'CERTIFICATES', certificates), \
                patch.object(configured, 'read_certificate_file', side_effect=Path.read_text):
            self.assertEqual(configured.caddy_pair(), ('crt', 'key'))
        for value in ('', 'localhost', '*', '../game.oteryn.com', 'Game.oteryn.com', 'game.oteryn.com '):
            module = load(OTERYN_EDGE_GAME_HOST=value)
            with self.subTest(value=value), patch.object(module.os, 'geteuid', return_value=0), \
                    patch.object(module, 'ROOT', self.root / 'supervisor'), \
                    patch.object(module, 'supervise') as supervise, patch.object(module, 'stop_game') as stop, \
                    patch.object(module, 'copy_certificate') as copy, patch('sys.stderr', new=io.StringIO()):
                for argument in ([], ['--refresh-certificate']):
                    with patch.object(module.sys, 'argv', ['game-supervisor.py', *argument]):
                        self.assertEqual(module.exit_status(), 78)
                supervise.assert_not_called()
                copy.assert_not_called()
                # A wrong name never blocks the shutdown.
                with patch.object(module.sys, 'argv', ['game-supervisor.py', '--ensure-stopped']):
                    self.assertEqual(module.exit_status(), 0)
                stop.assert_called_once_with()

    def test_the_second_node_shares_nothing_with_the_first(self):
        def load(**environment):
            inherited = {key: value for key, value in os.environ.items() if not key.startswith('OTERYN_')}
            spec = importlib.util.spec_from_file_location('second_supervisor', SUP.__file__)
            module = importlib.util.module_from_spec(spec)
            with patch.dict(os.environ, inherited | environment, clear=True):
                spec.loader.exec_module(module)
            return module

        first = load()
        self.assertEqual(
            (str(first.ROOT), str(first.BASE), str(first.NODE), first.CONTAINER, first.UNIT, first.COMPOSE),
            ('/opt/oteryn-oracle/state/game-controller', '/opt/oteryn-game', '/opt/oteryn-game/node/node.toml',
             'oteryn-oracle-runtime-game-1', 'oteryn-game.service',
             ['docker', 'compose', '-f', '/opt/oteryn-oracle/game-runtime.compose.yml']))
        names = dict(OTERYN_EDGE_GAME_HOST='test-game.oteryn.com', OTERYN_EDGE_GAME2_HOST='test-game-pvp.oteryn.com')
        second = load(OTERYN_GAME_INSTANCE='2', **names)
        self.assertEqual(
            (str(second.ROOT), str(second.BASE), str(second.NODE), second.CONTAINER, second.UNIT, second.GAME_HOST),
            ('/opt/oteryn-oracle/state/game-controller-2', '/opt/oteryn-game-2', '/opt/oteryn-game-2/node/node.toml',
             'oteryn-oracle-runtime-2-game-1', 'oteryn-game-2.service', 'test-game-pvp.oteryn.com'))
        self.assertEqual(second.COMPOSE, first.COMPOSE + ['-f', '/opt/oteryn-oracle/game-runtime-2.compose.yml'])
        self.assertEqual(load(**names).GAME_HOST, 'test-game.oteryn.com')
        with patch.object(second.os, 'geteuid', return_value=0), patch.object(second.os, 'umask'), \
                patch.object(second, 'ROOT', self.root / 'second'), \
                patch.object(second, 'copy_certificate', return_value='generation'), \
                patch.object(second, 'invoke') as invoke, \
                patch.object(second.sys, 'argv', ['game-supervisor.py', '--refresh-certificate']):
            second.main()
        invoke.assert_called_once_with(['systemctl', 'try-restart', 'oteryn-game-2.service'], timeout=300)

        # Neither an unknown instance nor a second node without its own name touches a node.
        for environment, arguments in (
                (dict(OTERYN_GAME_INSTANCE='3', **names), ([], ['--refresh-certificate'], ['--ensure-stopped'])),
                (dict(OTERYN_GAME_INSTANCE='2', OTERYN_EDGE_GAME_HOST='test-game.oteryn.com'),
                 ([], ['--refresh-certificate']))):
            module = load(**environment)
            for argument in arguments:
                with self.subTest(environment=environment, argument=argument), \
                        patch.object(module.os, 'geteuid', return_value=0), \
                        patch.object(module, 'ROOT', self.root / 'refused'), \
                        patch.object(module, 'supervise') as supervise, patch.object(module, 'stop_game') as stop, \
                        patch.object(module, 'copy_certificate') as copy, \
                        patch.object(module.sys, 'argv', ['game-supervisor.py', *argument]), \
                        patch('sys.stderr', new=io.StringIO()):
                    self.assertEqual(module.exit_status(), 78)
                    supervise.assert_not_called()
                    stop.assert_not_called()
                    copy.assert_not_called()

    def test_the_second_node_overlay_keeps_the_image_and_separates_the_rest(self):
        here = Path(__file__).parent
        clean = {key: value for key, value in os.environ.items() if not key.startswith('OTERYN_')}

        def config(*files):
            command = ['docker', 'compose']
            for file in files:
                command += ['-f', str(here / file)]
            return json.loads(subprocess.run([*command, '--profile', '*', 'config', '--format', 'json'],
                                             env=clean, check=True, capture_output=True, text=True).stdout)

        first = config('game-runtime.compose.yml')
        second = config('game-runtime.compose.yml', 'game-runtime-2.compose.yml')
        self.assertEqual((first['name'], second['name']), ('oteryn-oracle-runtime', 'oteryn-oracle-runtime-2'))
        self.assertEqual(int(second['services']['game']['mem_limit']), 6 << 30)
        self.assertNotIn('image:', (here / 'game-runtime-2.compose.yml').read_text())
        for service, one in first['services'].items():
            two = second['services'][service]
            changed = {key for key in one.keys() | two.keys() if one.get(key) != two.get(key)}
            self.assertEqual(changed, {'volumes', 'networks', 'mem_limit'} if service == 'game' else {'volumes'})
            sources = [{volume['source'] for volume in side['volumes']} for side in (one, two)]
            self.assertFalse(sources[0] & sources[1])
            self.assertEqual([volume['target'] for volume in one['volumes']],
                             [volume['target'] for volume in two['volumes']])
        for network in ('platform_private', 'game_private'):
            self.assertNotEqual(first['services']['game']['networks'][network],
                                second['services']['game']['networks'][network])

    def test_the_second_node_units_differ_only_in_the_instance_and_the_host_file(self):
        here = Path(__file__).parent
        added = {'Environment=OTERYN_GAME_INSTANCE=2', 'EnvironmentFile=/opt/oteryn-oracle/.env'}
        for name in ('.service', '-certificate.service', '-certificate.timer'):
            one, two = ([line for line in (here / (prefix + name)).read_text().splitlines()
                         if line and not line.startswith(('#', 'Description='))]
                        for prefix in ('oteryn-game', 'oteryn-game-2'))
            with self.subTest(name=name):
                self.assertEqual([line for line in two if line not in added], one)
                self.assertEqual(set(two) - set(one), added if name.endswith('.service') else set())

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
            SUP.start(state, {}, None)
        self.assertEqual(ops.call_args.args[1:3], ('authorization', 'reconcile'))
        self.assertEqual(state['phase'], 'starting')

    def test_uncertain_launch_never_starts_container(self):
        state = self.state()
        (self.base / 'state' / state['launch']).write_bytes(b'opaque retained authorization')
        with patch.object(SUP, 'ops', return_value=self.result(code=7)), \
             patch.object(SUP, 'invoke') as invoke:
            with self.assertRaises(RuntimeError):
                SUP.start(state, {}, None)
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
                SUP.start(state, {}, None)
        self.assertEqual(ops.call_count, 1)
        self.assertEqual(ops.call_args.args[1:3], ('assignment', 'reconcile'))

    def test_portal_wait_is_off_unless_a_listener_is_set(self):
        self.assertEqual(SUP.PORTAL_LISTENER, '')
        with patch.object(SUP, 'portal_answers') as answers:
            self.assertTrue(SUP.wait_portal())
        answers.assert_not_called()

    def test_launch_waits_for_the_portal_before_anything_is_spent(self):
        probes = []

        def answers():
            # The first launch authorization is issued only after the portal answered.
            probes.append((self.base / 'state' / 'launch-retained.json').exists())
            return len(probes) > 3

        with patch.object(SUP, 'PORTAL_LISTENER', '192.0.2.1:8443'), \
             patch.object(SUP, 'portal_answers', side_effect=answers), \
             redirect_stderr(io.StringIO()) as output:
            timeline = self.recover_start('authorizing', lambda *_: None)
        # Four probes before the authorization, one more before the container.
        self.assertEqual(probes, [False] * 4 + [True])
        self.assertEqual(timeline.count('authorization-issue'), 1)
        self.assertEqual(timeline.count('compose'), 1)
        self.assertEqual(output.getvalue(), 'oracle_game_waiting_for_portal: 192.0.2.1:8443\n')

    def test_an_absent_portal_ends_in_a_systemd_retry_without_spending_or_a_marker(self):
        for phase in ('authorizing', 'starting'):
            with self.subTest(phase=phase):
                SUP.STOP = False
                clock = iter(range(0, 100000, 10))
                self.node.write_text('[launch]\nauthorization_file = "old"\n')
                with patch.object(SUP, 'PORTAL_LISTENER', '192.0.2.1:8443'), \
                     patch.object(SUP, 'portal_answers', return_value=False) as answers, \
                     patch.object(SUP.time, 'monotonic', side_effect=lambda: next(clock)), \
                     redirect_stderr(io.StringIO()) as output:
                    code, saved, timeline = self.supervised_start(
                        phase, lambda key, *_: self.result('[]', code=1) if key == 'inspect-starting' else None)
                self.assertEqual(code, 1)
                self.assertLessEqual(answers.call_count, 13)
                self.assertGreater(answers.call_count, 2)
                self.assertEqual(saved['phase'], phase)
                self.assertFalse({'ops_attempted', 'launch_attempted'} & set(saved))
                self.assertFalse({'authorization-issue', 'compose'} & set(timeline))
                self.assertIn('authorization_file = "old"\n', self.node.read_text())
                self.assertFalse((self.root / 'reconciliation-required').exists())
                self.assertIn('does not answer; Game not launched, no launch authorization spent', output.getvalue())

        # The retained cycle continues once the portal is back.
        SUP.STOP = False
        self.node.write_text('[launch]\nauthorization_file = "old"\n')
        with patch.object(SUP, 'PORTAL_LISTENER', '192.0.2.1:8443'), \
             patch.object(SUP, 'portal_answers', return_value=True):
            timeline = self.recover_start('authorizing', lambda *_: None)
        self.assertEqual((timeline.count('authorization-issue'), timeline.count('compose')), (1, 1))

    def test_a_spent_launch_is_never_held_or_repeated_for_the_portal(self):
        with patch.object(SUP, 'PORTAL_LISTENER', '192.0.2.1:8443'), \
             patch.object(SUP, 'portal_answers') as answers:
            timeline = self.recover_start('starting', lambda *_: None, fields={'launch_attempted': True})
            self.assertNotIn('compose', timeline)
            SUP.STOP = False
            self.node.write_text('[launch]\nauthorization_file = "old"\n')
            self.recover_start('assigning', lambda *_: None)
        answers.assert_not_called()

    def test_stop_ends_the_wait_for_the_portal(self):
        with patch.object(SUP, 'PORTAL_LISTENER', '192.0.2.1:8443'), \
             patch.object(SUP, 'portal_answers', return_value=False), \
             patch.object(SUP, 'pause', side_effect=lambda _: SUP.request_stop()), \
             patch.object(SUP, 'ops') as ops, redirect_stderr(io.StringIO()):
            state = self.state()
            SUP.start(state, {}, None)
        ops.assert_not_called()
        self.assertEqual(state, self.state())

    def test_only_a_tls_answer_counts_as_a_portal(self):
        certificate = self.issue_gameplay_pair('portal', 'platform-internal.test.oteryn.internal')
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(certificate, certificate.with_suffix('.key'))
        # As in the portal, a client certificate is required; the probe has none.
        context.load_verify_locations(certificate)
        context.verify_mode = ssl.CERT_REQUIRED

        def serve(listener, tls):
            connection, _ = listener.accept()
            with connection:
                if tls:
                    try:
                        with context.wrap_socket(connection, server_side=True) as stream:
                            stream.recv(1)
                    except OSError:
                        pass

        for tls in (True, False):
            with self.subTest(tls=tls), socket.create_server(('127.0.0.1', 0)) as listener:
                thread = threading.Thread(target=serve, args=(listener, tls), daemon=True)
                thread.start()
                with patch.object(SUP, 'PORTAL_LISTENER', '127.0.0.1:%d' % listener.getsockname()[1]):
                    self.assertEqual(SUP.portal_answers(), tls)
                thread.join(10)
        with socket.create_server(('127.0.0.1', 0)) as closed:
            port = closed.getsockname()[1]
        with patch.object(SUP, 'PORTAL_LISTENER', f'127.0.0.1:{port}'):
            self.assertFalse(SUP.portal_answers())

    def test_a_malformed_portal_listener_is_refused_but_never_blocks_a_stop(self):
        for value in ('172.18.0.12', '172.18.0.12:', '172.18.0.12:0', '172.18.0.12:70000', '172.18.0.300:8443',
                      'platform:8443', 'https://172.18.0.12:8443', '172.18.0.12:8443 '):
            with self.subTest(value=value), patch.object(SUP, 'PORTAL_LISTENER', value), \
                    patch.object(SUP.os, 'geteuid', return_value=0), patch.object(SUP, 'supervise') as supervise, \
                    patch.object(SUP, 'stop_game'), redirect_stderr(io.StringIO()) as output:
                with patch.object(SUP.sys, 'argv', ['game-supervisor.py']):
                    self.assertEqual(SUP.exit_status(), 78)
                self.assertIn('OTERYN_GAME_PORTAL_LISTENER', output.getvalue())
                supervise.assert_not_called()
                with patch.object(SUP.sys, 'argv', ['game-supervisor.py', '--ensure-stopped']):
                    self.assertEqual(SUP.exit_status(), 0)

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

        with patch.object(SUP.os, 'geteuid', return_value=0), patch.object(SUP, 'copy_certificate', return_value=None), \
             patch.object(SUP.sys, 'argv', ['game-supervisor.py']), patch.dict(SUP.os.environ), \
             patch.object(SUP.signal, 'signal'), patch.object(SUP, 'pause', side_effect=poll), \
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


    def test_sigterm_before_compose_refuses_launch(self):
        with patch.object(SUP, 'inspect', side_effect=lambda: SUP.request_stop()), \
             patch.object(SUP, 'invoke') as invoke:
            SUP.start(self.state('starting'), {})
        invoke.assert_not_called()

    def test_sigterm_during_compose_stops_container_before_unlock(self):
        state = self.state('starting')
        scope = dict(previous=state['previous'], world_id=state['previous'],
                     channel_id=state['previous'])
        (self.root / 'migration-baseline.json').write_text(json.dumps(scope))
        self.node.write_text(f"[scope]\nworld_id = '{scope['world_id']}'\n"
                             f"channel_id = '{scope['channel_id']}'\n")
        SUP.save(state)
        events = []
        running = False

        def invoke(args, **_):
            nonlocal running
            if args[0:2] == ['docker', 'inspect']:
                return self.result('[{"State":{"Health":{"Status":"healthy"}}}]')
            if 'up' in args:
                events.append('launch')
                handlers[signal.SIGTERM](signal.SIGTERM, None)
                running = True
                return self.result()
            raise AssertionError(args)

        def run(args, **_):
            nonlocal running
            with (self.root / 'lock').open('r+') as contender:
                with self.assertRaises(BlockingIOError):
                    SUP.fcntl.flock(contender, SUP.fcntl.LOCK_EX | SUP.fcntl.LOCK_NB)
            if args[1] == 'stop':
                self.assertEqual(args, ['docker', 'stop', '-t', '60', SUP.CONTAINER])
                events.append('stop')
                running = False
                return self.result()
            self.assertEqual(args[1:3], ['container', 'ls'])
            events.append('verify')
            return self.result('container' if running else '')

        handlers = {}
        with patch.object(SUP.os, 'geteuid', return_value=0), \
             patch.object(SUP.sys, 'argv', ['game-supervisor.py']), \
             patch.object(SUP.signal, 'signal', side_effect=handlers.__setitem__), \
             patch.object(SUP, 'copy_certificate', return_value=None), \
             patch.object(SUP, 'inspect', return_value=None), \
             patch.object(SUP, 'invoke', side_effect=invoke), \
             patch.object(SUP.subprocess, 'run', side_effect=run), \
             patch.object(SUP, 'pause'):
            SUP.main()
        self.assertFalse(running)
        self.assertEqual(events, ['launch', 'stop', 'verify'])

    def test_shutdown_reports_a_container_still_running(self):
        now = 0

        def sleep(seconds):
            nonlocal now
            now += seconds

        def docker(args, *, timeout, **_):
            sleep(timeout)
            return self.result(code=1) if args[1] == 'stop' else self.result('container')

        with patch.object(SUP.subprocess, 'run', side_effect=docker), \
             patch.object(SUP.time, 'monotonic', side_effect=lambda: now), \
             patch.object(SUP, 'pause', side_effect=sleep):
            with self.assertRaisesRegex(RuntimeError, 'still running'):
                SUP.stop_game()
        self.assertEqual(now, SUP.SHUTDOWN_BUDGET)

    def simulate_service(self, state, current=None):
        """Run the supervisor service against a fake Docker that launches with the installed pair."""
        identity = state['previous']
        (self.root / 'migration-baseline.json').write_text(
            json.dumps(dict(previous=identity, world_id=identity, channel_id=identity, node_identity='test')))
        self.node.write_text(f'[scope]\nworld_id = "{identity}"\nchannel_id = "{identity}"\n'
                             '[launch]\nauthorization_file = "old"\n')
        SUP.save(state)
        self.current = current
        self.commands = []
        self.started_pairs = []
        actual_run = subprocess.run

        def container(cycle, running):
            return {'Id': 'game-' + cycle, 'Config': {'Labels': {'io.oteryn.launch-cycle': cycle}},
                    'State': {'Running': running, 'Status': 'running' if running else 'exited'}}

        def docker(args, **kwargs):
            if args[0] != 'docker':
                return actual_run(args, **kwargs)
            self.commands.append(args)
            running = bool(self.current and self.current['State']['Running'])
            if args[:3] == ['docker', 'container', 'inspect']:
                if self.current is None:
                    return self.result(code=1)
                return self.result(json.dumps([self.current]))
            if args[:2] == ['docker', 'inspect']:
                return self.result('[{"State":{"Health":{"Status":"healthy"}}}]')
            if args[:3] == ['docker', 'container', 'ls']:
                game = args[-1] == f'name=^/{SUP.CONTAINER}$'
                listed = game and self.current is not None and ('--all' in args or running)
                return self.result(self.current['Id'] if listed else '')
            if args[:2] == ['docker', 'logs']:
                if running:
                    return self.result(f'event=registered node_id={identity} registration_revision=1\n'
                                       'readiness ready=true')
                return self.result()
            if args[:2] == ['docker', 'stop']:
                if running:
                    self.current = container(self.current['Config']['Labels']['io.oteryn.launch-cycle'], False)
                return self.result()
            if args[:2] == ['docker', 'compose'] and 'up' in args:
                self.started_pairs.append(self.installed())
                self.current = container(SUP.os.environ['OTERYN_GAME_CYCLE'], True)
            return self.result()

        with patch.object(SUP.os, 'geteuid', return_value=0), \
             patch.object(SUP.sys, 'argv', ['game-supervisor.py']), \
             patch.object(Path, 'glob', return_value=[self.cert]), \
             patch.object(SUP.subprocess, 'run', side_effect=docker), \
             patch.object(SUP.signal, 'signal'), patch.dict(SUP.os.environ), \
             patch.object(SUP, 'pause', side_effect=SUP.request_stop), \
             patch.multiple(SUP, STOP=False, STOP_DEADLINE=None), \
             redirect_stderr(io.StringIO()):
            return SUP.exit_status()

    def exited(self, state):
        return {'Id': 'game-' + state['cycle'], 'Config': {'Labels': {'io.oteryn.launch-cycle': state['cycle']}},
                'State': {'Running': False, 'Status': 'exited'}}

    def ready_state(self):
        state = self.state('ready')
        state['node_id'] = state['previous']
        return state

    def retained(self):
        return json.loads((self.root / 'current.json').read_text())

    def test_fallback_does_not_acknowledge_a_generation_for_other_bytes(self):
        source, _ = self.gameplay_certificates()
        with patch.object(Path, 'glob', return_value=[source]):
            pending = SUP.copy_certificate()
            self.install_pair(self.previous)
            source.with_suffix('.key').unlink()
            fallback = SUP.copy_certificate(launch=True)
            self.assertNotEqual(fallback, pending)
            SUP.acknowledge_certificate(pending)
            self.assertTrue(SUP.certificate_refresh_state()['pending'])
            SUP.acknowledge_certificate(fallback)
            self.assertFalse(SUP.certificate_refresh_state()['pending'])

    def test_retained_stopped_assignment_requires_exact_reconciliation(self):
        state = self.retained_ready()
        state.update(phase='assigning', ops_attempted=True)
        for result, expected in (('assignment=confirmed', 'authorizing'),
                                 ('assignment=absent', 'assigning')):
            with self.subTest(result=result), patch.object(SUP, 'STOP', False):
                SUP.save(state)
                request = 'assign-oracle-' + state['cycle'] + '.json'
                (self.base / 'state' / request).touch()
                current = {'Id': 'game-id', 'State': {'Running': False, 'Status': 'exited'},
                           'Config': {'Labels': {'io.oteryn.launch-cycle': state['cycle']}}}
                with patch.object(SUP, 'inspect', return_value=current), \
                     patch.object(SUP, 'wait_database', return_value=True), \
                     patch.object(SUP, 'wait_ops', return_value=True), \
                     patch.object(SUP, 'copy_certificate', return_value=None), \
                     patch.object(SUP, 'ops', return_value=self.result(result)) as ops, \
                     patch.object(SUP, 'pause', side_effect=SUP.request_stop):
                    if expected == 'assigning':
                        with self.assertRaisesRegex(RuntimeError, 'assignment/report unresolved'):
                            SUP.supervise()
                    else:
                        SUP.supervise()
                self.assertEqual(ops.call_args.args[1:3], ('assignment', 'reconcile'))
                self.assertIn(request, ops.call_args.args)
                saved = json.loads((self.root / 'current.json').read_text())
                self.assertEqual(saved['phase'], expected)
                if expected == 'authorizing':
                    self.assertNotEqual(saved['cycle'], state['cycle'])
                    self.assertEqual(saved['previous'], state['node_id'])

    def test_stop_hook_verifies_shutdown_without_entering_supervision(self):
        with patch.object(SUP.os, 'geteuid', return_value=0), \
             patch.object(SUP.sys, 'argv', ['game-supervisor.py', '--ensure-stopped']), \
             patch.object(SUP, 'stop_game') as stop, \
             patch.object(SUP, 'supervise') as supervise:
            self.assertEqual(SUP.exit_status(), 0)
            stop.assert_called_once_with()
            supervise.assert_not_called()

    def test_stop_hook_after_crash_leaves_retained_worker_for_restart(self):
        state = self.state('assigning')
        state['ops_attempted'] = True
        SUP.save(state)
        worker = SUP.ops_name(state, 'assignment')
        active = True

        def docker(args, **_):
            nonlocal active
            if args[1] == 'stop' and worker in args:
                active = False
            return self.result()

        with patch.object(SUP.os, 'geteuid', return_value=0), \
             patch.object(SUP.sys, 'argv', ['game-supervisor.py', '--ensure-stopped']), \
             patch.object(SUP.subprocess, 'run', side_effect=docker):
            self.assertEqual(SUP.exit_status(), 0)

        def complete_worker(key, timeline, _, request):
            if key == 'listing' and active:
                if timeline.count(key) == 1:
                    return self.result('still-active-id')
                request.write_bytes(b'exact durable input')

        timeline = self.recover_start('assigning', complete_worker, fields={'ops_attempted': True})
        self.assertEqual(timeline.count('listing'), 2)
        self.assertEqual(timeline.count('assignment-reconcile'), 1)
        self.assertNotIn('assignment-replace', timeline)
        self.assertNotIn('compose', timeline)

    def test_stop_hook_refuses_lock_contention_and_unknown_arguments(self):
        for args in (['--ensure-stopped'], ['--ensure-stopped', 'extra']):
            with self.subTest(args=args), (self.root / 'lock').open('w') as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                with patch.object(SUP.os, 'geteuid', return_value=0), \
                     patch.object(SUP.sys, 'argv', ['game-supervisor.py', *args]), \
                     patch.object(SUP, 'stop_game') as stop, \
                     patch.object(SUP, 'supervise') as supervise:
                    self.assertEqual(SUP.exit_status(), 78)
                    stop.assert_not_called()
                    supervise.assert_not_called()
                    if len(args) > 1:
                        fcntl.flock(lock, fcntl.LOCK_UN)
                        self.assertEqual(SUP.exit_status(), 78)
                        stop.assert_not_called()
                        supervise.assert_not_called()

    def test_timer_refuses_mixed_pair_and_accepts_completed_caddy_renewal(self):
        cert, _ = self.gameplay_certificates()
        renewed = self.pair(cert)
        cert.write_bytes(self.previous[0])
        restarts = []
        self.refresh_entry_point(cert, lambda args, **_: restarts.append(args))
        with self.assertRaisesRegex(RuntimeError, 'could not be loaded together'):
            SUP.main()
        self.assertEqual(self.installed(), self.previous)
        self.assertIsNone(SUP.certificate_refresh_state())
        self.assertEqual(restarts, [])

        cert.write_bytes(renewed[0])
        SUP.main()
        self.assertEqual(self.installed(), renewed)
        self.assertTrue(SUP.certificate_refresh_state()['pending'])

    def test_timer_refuses_a_matched_pair_for_the_wrong_hostname(self):
        self.gameplay_certificates()
        wrong = self.issue_gameplay_pair('wrong', hostname='other.example')
        restarts = []
        self.refresh_entry_point(wrong, lambda args, **_: restarts.append(args))
        with self.assertRaisesRegex(RuntimeError, 'hostname or validity'):
            SUP.main()
        self.assertEqual(self.installed(), self.previous)
        self.assertIsNone(SUP.certificate_refresh_state())
        self.assertEqual(restarts, [])

    def test_launch_uses_installed_pair_when_caddy_key_is_missing_or_mixed(self):
        cert, _ = self.gameplay_certificates()
        renewed = self.pair(cert)
        cert.with_suffix('.key').unlink()
        state = self.ready_state()
        for invalid_key in (None, self.previous[1]):
            with self.subTest(invalid_key_present=invalid_key is not None):
                if invalid_key:
                    cert.with_suffix('.key').write_bytes(invalid_key)
                self.assertEqual(self.simulate_service(state, self.exited(state)), 0)
                self.assertEqual(self.started_pairs, [self.previous])
                self.assertEqual(self.installed(), self.previous)
                self.assertEqual(self.retained()['phase'], 'ready')
                self.assertFalse(SUP.certificate_refresh_state()['pending'])
        cert.with_suffix('.key').write_bytes(renewed[1])
        self.assertEqual(self.simulate_service(state, self.exited(state)), 0)
        self.assertEqual(self.started_pairs, [renewed])

    def test_launch_retries_without_minting_when_both_sources_are_unusable(self):
        cert, _ = self.gameplay_certificates()
        renewed = self.pair(cert)
        cert.with_suffix('.key').unlink()
        self.install_pair(self.pair(self.issue_gameplay_pair('expired', days=0)))
        state = self.ready_state()
        self.assertEqual(self.simulate_service(state, self.exited(state)), 1)
        retained = self.retained()
        self.assertEqual(retained['phase'], 'authorizing')
        self.assertFalse(any('authorization' in args for args in self.commands))
        self.assertFalse((self.root / 'reconciliation-required').exists())
        self.assertIsNone(SUP.certificate_refresh_state())
        cert.with_suffix('.key').write_bytes(renewed[1])
        self.assertEqual(self.simulate_service(retained, self.current), 0)
        self.assertEqual(self.retained()['cycle'], retained['cycle'])
        self.assertEqual(self.started_pairs, [renewed])

    def test_certificate_restart_retries_until_renewed_incarnation_is_ready(self):
        source, _ = self.gameplay_certificates()
        renewed = self.pair(source)
        restarts = 0

        def invoke(args, **kwargs):
            nonlocal restarts
            if args[0] == 'openssl':
                return REAL_INVOKE(args, **kwargs)
            if args[0] == 'systemctl':
                self.assertEqual(args, ['systemctl', 'try-restart', 'oteryn-game.service'])
                restarts += 1
                self.assertEqual(self.installed(), renewed)
                if restarts == 1:
                    raise RuntimeError('restart failed')
            return self.result('readiness ready=true')

        def registered(state):
            state.update(phase='assigning', node_id=state['previous'], revision='1')
            return True

        with patch.object(Path, 'glob', return_value=[source]), \
             patch.object(SUP.os, 'geteuid', return_value=0), \
             patch.object(SUP.sys, 'argv', ['game-supervisor.py', '--refresh-certificate']), \
             patch.object(SUP, 'invoke', side_effect=invoke), \
             patch.object(SUP, 'inspect', side_effect=[None, {'Id': 'game-id', 'State': {'Running': True},
                                                             'Config': {'Labels': {'io.oteryn.launch-cycle': 'a' * 32}}}]), \
             patch.object(SUP, 'wait_registration', side_effect=registered), \
             patch.object(SUP, 'ops', return_value=self.result()):
            with self.assertRaisesRegex(RuntimeError, 'restart failed'):
                SUP.main()
            SUP.main()
            self.assertEqual(restarts, 2)
            pending = SUP.certificate_refresh_state()
            self.assertTrue(pending['pending'])
            state = self.state('starting')
            with SUP.certificate_lock():
                SUP.start(state, dict(node_identity='oracle', world_id='world', channel_id='channel'),
                          pending['generation'])
            SUP.main()
        self.assertEqual(restarts, 2)
        self.assertEqual(SUP.certificate_refresh_state(), dict(pending, pending=False))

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
            SUP.start(self.state('starting'), {}, None)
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

    def test_compose_passes_the_premium_file_to_game_only_when_it_exists(self):
        source = Path(__file__).with_name('game-runtime.compose.yml').read_text()
        self.assertEqual(source.count('/opt/oteryn-oracle/game-premium.env'), 1)
        premium = self.root / 'game-premium.env'
        compose = self.root / 'game-runtime.compose.yml'
        compose.write_text(source.replace('/opt/oteryn-oracle/game-premium.env', str(premium)))

        def environments():
            clean = {key: value for key, value in os.environ.items() if not key.startswith('OTERYN_')}
            services = json.loads(subprocess.run(
                ['docker', 'compose', '-f', str(compose), '--profile', '*', 'config', '--format', 'json'],
                env=clean, check=True, capture_output=True, text=True).stdout)['services']
            return services['game']['environment'], services['ops'].get('environment')

        before = environments()
        self.assertEqual(before, ({'OTERYN_STEP_WAIT_RECEIPTS': '0'}, None))
        # Any name with the prefix arrives as written; the example names no real setting.
        premium.write_text('# comment\nOTERYN_PREMIUM_EXAMPLE=/srv/oteryn/game/a $b\nOTERYN_STEP_WAIT_RECEIPTS=1\n')
        game, ops = environments()
        self.assertEqual(game, {**before[0], 'OTERYN_PREMIUM_EXAMPLE': '/srv/oteryn/game/a $$b'})
        self.assertIsNone(ops)

if __name__ == '__main__':
    unittest.main()
