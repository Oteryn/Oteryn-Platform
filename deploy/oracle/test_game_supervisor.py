"""Focused custody/registration-gap tests; never contact a Docker daemon."""
import fcntl
import hashlib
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
    maxDiff = 0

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

    def gameplay_certificates(self):
        self.cert = self.issue_gameplay_pair('renewed')
        previous = self.issue_gameplay_pair('previous')
        secrets = self.base / 'node/secrets'
        secrets.mkdir()
        self.targets = secrets / 'gameplay.crt', secrets / 'gameplay.key'
        self.install_pair(self.pair(previous))
        return self.cert, secrets

    def pair(self, cert):
        return cert.read_bytes(), cert.with_suffix('.key').read_bytes()

    def installed(self):
        return tuple(path.read_bytes() for path in self.targets)

    def install_pair(self, pair):
        for path, data in zip(self.targets, pair):
            path.write_bytes(data)

    def refresh_entry_point(self, cert, command=None):
        previous_umask = os.umask(0o077)
        self.addCleanup(os.umask, previous_umask)
        def invoke(args, **kwargs):
            if args[0] == 'openssl':
                return REAL_INVOKE(args, **kwargs)
            return command(args) if command else self.result()

        self.enterContext(patch.object(SUP.os, 'geteuid', return_value=0))
        self.enterContext(patch.object(SUP.sys, 'argv', ['game-supervisor.py', '--refresh-certificate']))
        self.enterContext(patch.object(Path, 'glob', return_value=[cert]))
        self.enterContext(patch.object(SUP, 'invoke', side_effect=invoke))

    def container(self, cycle, status='created', *, identity='retained-id', marker='0'):
        zero = '0001-01-01T00:00:00Z'
        timestamp = '2026-12-01T00:00:00Z'
        return {'Id': identity, 'Config': {'Labels': {'io.oteryn.launch-cycle': cycle,
                                                      'io.oteryn.step-wait-receipts': marker}},
                'State': {'Status': status, 'Running': status == 'running',
                          'StartedAt': zero if status == 'created' else timestamp,
                          'FinishedAt': timestamp if status == 'exited' else zero, 'Error': ''}}

    def simulate_service(self, state, current=None, *, command=None, stop=None):
        identity = state['previous']
        (self.root / 'migration-baseline.json').write_text(
            json.dumps(dict(previous=identity, world_id=identity, channel_id=identity, node_identity='test')))
        self.node.write_text(f'[scope]\nworld_id = "{identity}"\nchannel_id = "{identity}"\n'
                             '[launch]\nauthorization_file = "old"\n')
        SUP.save(state)
        self.current = current
        self.commands = []
        self.started_pairs = []
        # This can be nested inside the timer harness. Use OpenSSL for both paths.
        actual_run = subprocess.run

        def docker(args, **kwargs):
            if args[0] != 'docker':
                return actual_run(args, **kwargs)
            self.commands.append(args)
            if command:
                response = command(args)
                if response is not None:
                    return response
            if args == ['docker', 'inspect', SUP.CONTAINER]:
                if self.current is None:
                    return self.result(f'[]\nerror: no such object: {SUP.CONTAINER}\n', 1)
                return self.result(json.dumps([self.current]))
            if args[:2] == ['docker', 'inspect']:
                return self.result('[{"State":{"Health":{"Status":"healthy"}}}]')
            if args[:2] == ['docker', 'logs']:
                if self.current and self.current['State']['Running']:
                    return self.result(f'event=registered node_id={identity} registration_revision=1\n'
                                       'readiness ready=true')
                return self.result()
            if args[:2] == ['docker', 'stop']:
                if stop:
                    response = stop()
                    if response is not None:
                        return response
                if self.current and self.current['State']['Running']:
                    labels = self.current['Config']['Labels']
                    self.current = self.container(labels['io.oteryn.launch-cycle'], 'exited',
                                                  identity=self.current['Id'],
                                                  marker=labels['io.oteryn.step-wait-receipts'])
                return self.result()
            if args[:3] == ['docker', 'container', 'ls']:
                return self.result(b'game-id' if self.current and self.current['State']['Running'] else b'')
            if args[:2] == ['docker', 'start']:
                self.assertEqual(args[2], self.current['Id'])
                self.started_pairs.append(self.installed())
                labels = self.current['Config']['Labels']
                self.current = self.container(labels['io.oteryn.launch-cycle'], 'running',
                                              identity=args[2], marker=labels['io.oteryn.step-wait-receipts'])
            if args[:2] == ['docker', 'compose'] and ('create' in args or 'up' in args):
                cycle = SUP.os.environ['OTERYN_GAME_CYCLE']
                marker = SUP.os.environ[SUP.STEP_WAIT_ENV]
                self.current = self.container(cycle, marker=marker, identity=cycle)
                if 'up' in args:
                    self.started_pairs.append(self.installed())
                    self.current = self.container(cycle, 'running', marker=marker, identity=cycle)
            return self.result()

        with patch.object(SUP.os, 'geteuid', return_value=0), \
             patch.object(SUP.sys, 'argv', ['game-supervisor.py']), \
             patch.object(Path, 'glob', return_value=[self.cert]), \
             patch.object(SUP, 'invoke', side_effect=REAL_INVOKE), \
             patch.object(SUP.subprocess, 'run', side_effect=docker), \
             patch.object(SUP.signal, 'signal'), patch.dict(SUP.os.environ), \
             patch.object(SUP.time, 'sleep', side_effect=SUP.request_stop):
            SUP.STOP = False
            return SUP.exit_status()

    def retained(self):
        return json.loads((self.root / 'current.json').read_text())

    def ready_state(self):
        state = self.state('ready')
        state['node_id'] = state['previous']
        return state

    def test_certificate_refresh_retries_an_interrupted_restart(self):
        cert, _ = self.gameplay_certificates()
        self.refresh_entry_point(cert)
        SUP.main()
        pending = SUP.certificate_refresh_state()
        self.assertEqual(self.installed(), self.pair(cert))
        self.assertTrue(pending['pending'])
        state = self.ready_state()

        def interrupted_stop():
            raise KeyboardInterrupt

        with self.assertRaises(KeyboardInterrupt):
            self.simulate_service(state, self.container(state['cycle'], 'running'), stop=interrupted_stop)
        self.assertEqual(SUP.certificate_refresh_state(), pending)
        self.assertEqual(self.simulate_service(state, self.current), 0)
        self.assertEqual(self.started_pairs, [self.pair(cert)])
        self.assertEqual(SUP.certificate_refresh_state(), dict(pending, pending=False))

    def test_certificate_refresh_recovers_a_partial_copy(self):
        cert, _ = self.gameplay_certificates()
        commands = []
        self.refresh_entry_point(cert, commands.append)
        atomic = SUP.atomic
        key = self.targets[1]
        old_key = key.read_bytes()

        def interrupt_key_write(path, data, uid=0):
            if path == key:
                raise KeyboardInterrupt
            atomic(path, data, uid)

        with patch.object(SUP, 'atomic', side_effect=interrupt_key_write), self.assertRaises(KeyboardInterrupt):
            SUP.main()
        pending = SUP.certificate_refresh_state()
        self.assertTrue(pending['pending'])
        self.assertEqual(self.targets[0].read_bytes(), cert.read_bytes())
        self.assertEqual(key.read_bytes(), old_key)
        self.assertEqual(commands, [])
        state = self.ready_state()
        self.assertEqual(self.simulate_service(state, self.container(state['cycle'], 'running')), 0)
        self.assertEqual(self.retained(), state)
        self.assertEqual(self.started_pairs, [])
        self.assertEqual(SUP.certificate_refresh_state(), pending)
        SUP.main()
        self.assertEqual(key.read_bytes(), cert.with_suffix('.key').read_bytes())
        self.assertEqual(SUP.certificate_refresh_state(), pending)
        self.assertEqual(self.simulate_service(state, self.container(state['cycle'], 'running')), 0)
        self.assertEqual(SUP.certificate_refresh_state(), dict(pending, pending=False))

    def test_certificate_refresh_refuses_symlinked_key_before_install(self):
        cert, _ = self.gameplay_certificates()
        previous = self.installed()
        key = cert.with_suffix('.key')
        key.unlink()
        key.symlink_to(self.targets[1])
        commands = []
        self.refresh_entry_point(cert, commands.append)
        with self.assertRaisesRegex(RuntimeError, 'certificate symlink refused'):
            SUP.main()
        self.assertEqual(self.installed(), previous)
        self.assertIsNone(SUP.certificate_refresh_state())
        self.assertEqual(commands, [])

    def test_certificate_refresh_acknowledges_the_ready_launch_generation(self):
        cert, _ = self.gameplay_certificates()
        self.install_pair(self.pair(cert))
        restarts = []
        self.refresh_entry_point(cert, restarts.append)
        SUP.main()
        pending = SUP.certificate_refresh_state()
        self.assertTrue(pending['pending'])
        with SUP.certificate_lock():
            SUP.acknowledge_certificate('stale-generation')
        self.assertEqual(SUP.certificate_refresh_state(), pending)

        state = self.state('starting')

        def queued_restart(args):
            if args == ['docker', 'inspect', SUP.CONTAINER] and restarts and self.current:
                self.current = self.container(state['cycle'], 'exited')
            if args[:2] == ['docker', 'start'] or 'up' in args:
                self.assertTrue(SUP.certificate_refresh_state()['pending'])

        self.assertEqual(self.simulate_service(state, command=queued_restart), 0)
        self.assertEqual(self.retained()['phase'], 'ready')
        self.assertFalse((self.root / 'reconciliation-required').exists())
        self.assertEqual(SUP.certificate_refresh_state(), dict(pending, pending=False))
        SUP.main()
        self.assertEqual(restarts, [])

    def test_timer_refuses_mixed_pair_and_accepts_completed_caddy_renewal(self):
        cert, _ = self.gameplay_certificates()
        previous = self.installed()
        renewed = self.pair(cert)
        cert.write_bytes(previous[0])
        restarts = []
        self.refresh_entry_point(cert, restarts.append)
        with self.assertRaisesRegex(RuntimeError, 'could not be loaded together'):
            SUP.main()
        self.assertEqual(self.installed(), previous)
        self.assertIsNone(SUP.certificate_refresh_state())
        self.assertEqual(restarts, [])

        cert.write_bytes(renewed[0])
        SUP.main()
        self.assertEqual(self.installed(), renewed)
        self.assertTrue(SUP.certificate_refresh_state()['pending'])

    def test_launch_uses_installed_pair_when_caddy_key_is_missing_or_mixed(self):
        cert, _ = self.gameplay_certificates()
        previous = self.installed()
        renewed = self.pair(cert)
        cert.with_suffix('.key').unlink()
        state = self.ready_state()
        for invalid_key in (None, previous[1]):
            with self.subTest(invalid_key_present=invalid_key is not None):
                if invalid_key:
                    cert.with_suffix('.key').write_bytes(invalid_key)
                self.assertEqual(self.simulate_service(state, self.container(state['cycle'], 'exited')), 0)
                self.assertEqual(self.started_pairs, [previous])
                self.assertEqual(self.installed(), previous)
                self.assertEqual(self.retained()['phase'], 'ready')
                self.assertFalse(SUP.certificate_refresh_state()['pending'])
        cert.with_suffix('.key').write_bytes(renewed[1])
        self.assertEqual(self.simulate_service(state, self.container(state['cycle'], 'exited')), 0)
        self.assertEqual(self.started_pairs, [renewed])

    def test_launch_retries_without_minting_when_both_sources_are_unusable(self):
        cert, _ = self.gameplay_certificates()
        renewed = self.pair(cert)
        cert.with_suffix('.key').unlink()
        self.install_pair(self.pair(self.issue_gameplay_pair('expired', days=0)))
        state = self.ready_state()
        self.assertEqual(self.simulate_service(state, self.container(state['cycle'], 'exited')), 1)
        retained = self.retained()
        self.assertEqual(retained['phase'], 'authorizing')
        self.assertFalse(any('authorization' in args for args in self.commands))
        self.assertFalse((self.root / 'reconciliation-required').exists())
        self.assertIsNone(SUP.certificate_refresh_state())
        cert.with_suffix('.key').write_bytes(renewed[1])
        self.assertEqual(self.simulate_service(retained, self.current), 0)
        self.assertEqual(self.retained()['cycle'], retained['cycle'])
        self.assertEqual(self.started_pairs, [renewed])

    def test_inflight_registration_and_assignment_resume_without_caddy(self):
        cert, _ = self.gameplay_certificates()
        cert.with_suffix('.key').unlink()
        for phase in ('starting', 'assigning'):
            with self.subTest(phase=phase):
                state = self.state(phase)
                state.update(node_id=state['previous'], revision='1', launch_container_id='retained-id')
                self.assertEqual(self.simulate_service(state, self.container(state['cycle'], 'running')), 0)
                self.assertEqual(self.retained()['phase'], 'ready')
                self.assertEqual(self.retained()['cycle'], state['cycle'])
                self.assertFalse(any('authorization' in args for args in self.commands))
                self.assertEqual(self.started_pairs, [])
                self.assertIsNone(SUP.certificate_refresh_state())

    def test_timer_refuses_a_matched_pair_for_the_wrong_hostname(self):
        self.gameplay_certificates()
        previous = self.installed()
        wrong = self.issue_gameplay_pair('wrong', hostname='other.example')
        self.refresh_entry_point(wrong)
        with self.assertRaisesRegex(RuntimeError, 'hostname or validity'):
            SUP.main()
        self.assertEqual(self.installed(), previous)
        self.assertIsNone(SUP.certificate_refresh_state())

    def test_launch_resumes_a_created_container_without_replaying_authorization(self):
        cert, _ = self.gameplay_certificates()
        state = self.state('starting')
        # A pre-split controller had saved this field before compose up.
        state['certificate_generation'] = 'legacy-unbound'
        existing = self.container(state['cycle'], marker='1')
        self.assertEqual(self.simulate_service(state, existing), 0)
        self.assertIn(['docker', 'start', existing['Id']], self.commands)
        self.assertFalse(any('authorization' in args or 'create' in args or 'up' in args
                             for args in self.commands))
        self.assertEqual(self.started_pairs, [self.pair(cert)])
        self.assertEqual(self.retained()['phase'], 'ready')
        self.assertEqual(self.retained()['launch_container_id'], existing['Id'])
        self.assertEqual(self.current['Config']['Labels']['io.oteryn.step-wait-receipts'], '1')
        self.assertFalse(SUP.certificate_refresh_state()['pending'])

    def test_launch_resumes_after_interrupted_compose_create(self):
        cert, _ = self.gameplay_certificates()
        state = self.state('starting')

        def power_loss(args):
            if 'create' in args:
                self.current = self.container(state['cycle'])
                raise KeyboardInterrupt

        with self.assertRaises(KeyboardInterrupt):
            self.simulate_service(state, command=power_loss)
        self.assertEqual(self.retained(), state)
        self.assertEqual(self.simulate_service(self.retained(), self.current), 0)
        self.assertEqual(self.started_pairs, [self.pair(cert)])
        self.assertNotIn('create', [arg for args in self.commands for arg in args])
        self.assertEqual(self.retained()['phase'], 'ready')
        self.assertFalse(SUP.certificate_refresh_state()['pending'])

    def test_launch_fences_stopped_or_uncertain_retained_containers(self):
        self.gameplay_certificates()
        for case in ('exited', 'start-dispatched', 'different-id', 'missing'):
            with self.subTest(case=case):
                state = self.state('starting')
                current = self.container(state['cycle'], 'exited' if case == 'exited' else 'created')
                if case != 'exited':
                    state['launch_container_id'] = 'different-id' if case == 'different-id' else current['Id']
                if case == 'missing':
                    current = None
                self.assertEqual(self.simulate_service(state, current), 78)
                self.assertTrue((self.root / 'reconciliation-required').exists())
                self.assertFalse(any('authorization' in args or 'create' in args or 'up' in args or
                                     args[:2] == ['docker', 'start'] for args in self.commands))
                (self.root / 'reconciliation-required').unlink()

    def test_inspect_failure_does_not_create_or_start_a_container(self):
        self.gameplay_certificates()

        def engine_unavailable(args):
            if args == ['docker', 'inspect', SUP.CONTAINER]:
                return self.result('Cannot connect to the Docker daemon', 1)

        self.assertEqual(self.simulate_service(self.state('starting'), command=engine_unavailable), 1)
        self.assertFalse(any('create' in args or 'up' in args or args[:2] == ['docker', 'start']
                             for args in self.commands))
        self.assertFalse((self.root / 'reconciliation-required').exists())

    def test_timer_reactivates_pair_after_rollback_and_reupgrade(self):
        cert, _ = self.gameplay_certificates()
        renewed = self.pair(cert)
        previous = self.installed()
        self.install_pair(renewed)
        self.refresh_entry_point(cert)
        # The retained file can be a bound receipt for A or an older receipt without a digest.
        for bound in (True, False):
            with self.subTest(bound=bound):
                receipt = dict(generation='retained-a', pending=False)
                if bound:
                    receipt['generation'] += ':' + hashlib.sha256(
                        b''.join(hashlib.sha256(data).digest() for data in previous)).hexdigest()
                (self.root / 'certificate-refresh.json').write_text(json.dumps(receipt))
                SUP.main()
                pending = SUP.certificate_refresh_state()
                self.assertTrue(pending['pending'])
                self.assertNotEqual(pending['generation'], receipt['generation'])
                self.assertEqual(pending.keys(), receipt.keys())
                state = self.ready_state()
                self.assertEqual(self.simulate_service(state, self.container(state['cycle'], 'running')), 0)
                self.assertEqual(self.started_pairs, [renewed])
                self.assertEqual(SUP.certificate_refresh_state(), dict(pending, pending=False))

    def test_resumed_ready_receipt_does_not_acknowledge_a_newer_pair(self):
        cert, _ = self.gameplay_certificates()
        self.refresh_entry_point(cert)
        SUP.main()
        earlier = SUP.certificate_refresh_state()
        other = self.issue_gameplay_pair('newer')
        for target, data in zip((cert, cert.with_suffix('.key')), self.pair(other)):
            target.write_bytes(data)
        SUP.main()
        pending = SUP.certificate_refresh_state()
        state = self.ready_state()
        state['certificate_generation'] = earlier['generation']
        self.assertEqual(self.simulate_service(state, self.container(state['cycle'], 'running')), 0)
        self.assertEqual(self.started_pairs, [self.pair(other)])
        self.assertEqual(SUP.certificate_refresh_state(), dict(pending, pending=False))

    def test_resumed_ready_receipt_acknowledges_without_stopping_for_refresh(self):
        cert, _ = self.gameplay_certificates()
        self.refresh_entry_point(cert)
        SUP.main()
        pending = SUP.certificate_refresh_state()
        state = self.ready_state()
        state['certificate_generation'] = pending['generation']
        self.assertEqual(self.simulate_service(state, self.container(state['cycle'], 'running')), 0)
        self.assertEqual(self.started_pairs, [])
        self.assertEqual(self.retained(), state)
        self.assertEqual(SUP.certificate_refresh_state(), dict(pending, pending=False))

    def test_assignment_refuses_readiness_from_a_different_container(self):
        self.gameplay_certificates()
        state = self.state('assigning')
        state.update(node_id=state['previous'], revision='1', launch_container_id='original-id')
        self.assertEqual(self.simulate_service(state, self.container(state['cycle'], 'running')), 78)
        self.assertEqual(self.retained()['phase'], 'assigning')
        self.assertFalse(any('assignment' in args for args in self.commands))
        self.assertTrue((self.root / 'reconciliation-required').exists())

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
        self.gameplay_certificates()
        state = self.state()
        (self.base / 'state' / state['launch']).write_bytes(b'opaque retained authorization')
        self.assertEqual(self.simulate_service(state), 0)
        authorization = [(i, args) for i, args in enumerate(self.commands) if 'authorization' in args]
        self.assertEqual(len(authorization), 1)
        index, command = authorization[0]
        self.assertEqual(command[-4:], ['authorization', 'reconcile', '--file', state['launch']])
        start = self.commands.index(['docker', 'start', self.retained()['launch_container_id']])
        self.assertLess(index, start)
        self.assertEqual(self.retained()['phase'], 'ready')

    def test_uncertain_launch_never_starts_container(self):
        self.gameplay_certificates()
        state = self.state()
        (self.base / 'state' / state['launch']).write_bytes(b'opaque retained authorization')

        def fail_reconcile(args):
            if 'authorization' in args:
                return self.result(code=7)

        self.assertEqual(self.simulate_service(state, command=fail_reconcile), 78)
        self.assertEqual(self.started_pairs, [])
        self.assertFalse(any('create' in args or 'up' in args for args in self.commands))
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
        with patch.object(SUP, 'inspect', return_value=self.container(state['cycle'], 'running')), \
             patch.object(SUP, 'ops', return_value=self.result('assignment=absent')) as ops:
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
        with patch.dict(SUP.os.environ, {SUP.STEP_WAIT_ENV: 'stale'}):
            self.assertEqual(self.simulate_service(self.state('starting')), 0)
        return self.current['Config']['Labels']['io.oteryn.step-wait-receipts']

    def test_new_incarnation_exports_marker_state(self):
        self.gameplay_certificates()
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
