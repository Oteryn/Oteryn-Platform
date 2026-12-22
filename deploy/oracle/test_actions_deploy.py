import fcntl
import hashlib
from contextlib import nullcontext
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import importlib
import importlib.util
import inspect
from pathlib import Path
import unittest
import json
import tempfile
import subprocess
import os
import stat
import tarfile
from threading import Thread
import zipfile
from unittest.mock import call, Mock, patch

spec = importlib.util.spec_from_file_location('oracle_deploy', Path(__file__).with_name('actions-deploy.py'))
deploy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(deploy)


def github_evidence(component, sha, path, *, main_sha=None, attempt=1):
    repo = deploy.REPOS[component]
    repository = {'full_name': 'Oteryn/' + repo}
    return {
        repo + '/branches/main': {'protected': True, 'commit': {'sha': main_sha or sha}},
        repo + '/commits/' + sha + '/check-runs?per_page=100': {
            'check_runs': [{'id': 1, 'name': component + '-gate', 'head_sha': sha,
                            'app': {'slug': 'github-actions'}, 'conclusion': 'success'}]},
        repo + '/actions/runs/100': {
            'head_sha': sha, 'head_branch': 'main', 'event': 'workflow_dispatch',
            'path': '.github/workflows/oracle-operations.yml', 'status': 'in_progress',
            'run_attempt': attempt, 'display_title': 'Oracle deploy ' + sha,
            'repository': repository, 'head_repository': repository},
        repo + '/actions/runs/100/attempts/1/jobs': {
            'jobs': [{'name': 'operate', 'status': 'in_progress',
                      'runner_name': 'oteryn-oracle-' + component}]},
    }[path]


class SourceArtifactPermissions(unittest.TestCase):
    def test_private_operator_umask_does_not_make_public_build_inputs_unreadable(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            origin = root / 'origin'
            origin.mkdir()
            def git(*args):
                return subprocess.check_output(['git', '-c', 'core.hooksPath=/dev/null', *args], cwd=origin, stderr=subprocess.DEVNULL, text=True).strip()
            git('init', '-b', 'main')
            (origin / 'artisan').write_text('<?php echo "application";')
            (origin / 'artisan').chmod(0o755)
            (origin / 'app.php').write_text('<?php echo "source";')
            git('add', 'artisan', 'app.php')
            git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid', 'commit', '-m', 'public fixture')
            sha = git('rev-parse', 'HEAD')
            original_run = deploy.run
            def local_transport(args, **kwargs):
                # Only replace the public transport with an isolated Git fixture;
                # exercise the real clone, fetch, checkout and process umask.
                args = [origin.as_uri() if arg == 'https://github.com/Oteryn/Oteryn-Platform.git' else arg for arg in args]
                return original_run(args, **kwargs)
            previous = os.umask(0o077)
            try:
                with patch.object(deploy, 'BUILD', root / 'build'), patch.object(deploy, 'run', side_effect=local_transport):
                    checkout = deploy.source('platform', sha)
                self.assertEqual(stat.S_IMODE((checkout / 'artisan').stat().st_mode), 0o755)
                self.assertEqual(stat.S_IMODE((checkout / 'app.php').stat().st_mode), 0o644)
                self.assertEqual(stat.S_IMODE(checkout.stat().st_mode), 0o755)
                private = root / 'private-after'
                private.write_text('operator state')
                self.assertEqual(stat.S_IMODE(private.stat().st_mode), 0o600)
            finally:
                os.umask(previous)


class AuthorityBoundary(unittest.TestCase):
    def test_receipt_cannot_accept_a_different_healthy_image(self):
        sha = 'a' * 40
        with tempfile.TemporaryDirectory() as temporary:
            state = Path(temporary)
            (state / 'game-current.json').write_text(json.dumps({'sha': sha, 'phase': 'ready', 'image': 'expected'}))
            with patch.object(deploy, 'STATE', state), patch.object(deploy, 'inspect', return_value={'Image': 'other'}):
                with self.assertRaisesRegex(ValueError, 'runtime images'):
                    deploy.verify_current_release('game', sha)

    def test_game_refuses_migration_while_old_container_is_running(self):
        sha = 'a' * 40
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            controller = root / 'state/game-controller'
            controller.mkdir(parents=True)
            (controller / 'current.json').write_text('{"cycle":"old-cycle","phase":"ready"}')
            (root / 'game-runtime.compose.yml').write_text('    image: oteryn-game:old\n' * 2)
            calls = []
            image = {'Architecture': 'arm64', 'Id': 'new-id', 'Config': {'Labels': {'org.opencontainers.image.revision': sha}}}
            loaded = ('oteryn-game:' + sha + '-arm64', image)
            def command(args, **_):
                calls.append(args)
                if args[-1] == 'https://api.github.com/rate_limit':
                    return '{"resources":{"core":{"remaining":60}}}'
                if args[:2] == ['systemctl', 'show']:
                    return 'inactive\n'
                if args[:2] == ['docker', 'inspect']:
                    return '[{"State":{"Running":true},"Config":{"Labels":{"io.oteryn.launch-cycle":"old-cycle"}}}]'
            with patch.object(deploy, 'ROOT', root), patch.object(deploy, 'STATE', root), patch.object(deploy, 'load_image', return_value=loaded), patch.object(deploy, 'status'), patch.object(deploy, 'atomic'), patch.object(deploy, 'journal'), patch.object(deploy, 'run', side_effect=command), patch.object(deploy, 'reauthorize'):
                with self.assertRaisesRegex(ValueError, 'still running'):
                    deploy.game_deploy(sha, 100, 1, 7, None)
            self.assertFalse(any('migrate' in args for args in calls))

    def test_game_control_holds_schema_create_only_while_migrate_runs(self):
        for failure in (None, subprocess.CalledProcessError(1, ['migrate'])):
            with self.subTest(failure=failure):
                calls = []
                def command(args, **kwargs):
                    calls.append(args)
                    if failure is not None and 'migrate' in args:
                        raise failure
                with tempfile.TemporaryDirectory() as temporary, patch.object(deploy, 'ROOT', Path(temporary)), \
                        patch.object(deploy, 'run', side_effect=command):
                    if failure is None:
                        deploy.game_migrate(Path(temporary) / 'override.json')
                    else:
                        with self.assertRaises(subprocess.CalledProcessError):
                            deploy.game_migrate(Path(temporary) / 'override.json')
                self.assertEqual([args[-1] if 'psql' in args else 'migrate' for args in calls],
                                 ['GRANT CREATE ON SCHEMA public TO oteryn_game_control', 'migrate',
                                  'REVOKE CREATE ON SCHEMA public FROM oteryn_game_control'])
                self.assertTrue(all(args[:3] == ['docker', 'compose', '-f'] for args in calls))

    def test_component_cannot_select_another_component_or_general_shell(self):
        for component, command in [('other', 'status'), ('game', 'bash'),
                                   ('game', 'status; id'), ('game', 'deploy ' + 'a' * 40 + ' extra'),
                                   # Nothing is built on the host; only an image artifact is accepted.
                                   ('game', 'deploy ' + 'a' * 40 + ' 100 1'),
                                   ('game', 'deploy-image ' + 'a' * 40 + ' 100 1'),
                                   ('game', 'deploy-image ' + 'a' * 40 + ' 100 1 0'),
                                   ('platform', 'deploy ' + 'a' * 40 + ' 100 1'),
                                   ('platform', 'deploy-signup-legal-v1 ' + 'a' * 40 + ' 100 1'),
                                   ('platform', 'deploy-image ' + 'a' * 40 + ' 100 1'),
                                   ('platform', 'deploy-image ' + 'a' * 40 + ' 100 1 0'),
                                   ('platform', 'deploy ../../main'), ('game', 'deploy ' + 'A' * 40)]:
            with self.subTest(component=component, command=command), self.assertRaises(ValueError):
                deploy.parse(component, command)

    def test_platform_deploy_accepts_the_current_workflow_command(self):
        sha = 'a' * 40
        workflow = Path(__file__).resolve().parents[2] / '.github/workflows/oracle-operations.yml'
        self.assertIn('command="deploy-image $SOURCE_SHA $GITHUB_RUN_ID $GITHUB_RUN_ATTEMPT $ARTIFACT_ID"', workflow.read_text())
        for component in ('platform', 'game'):
            self.assertEqual(deploy.parse(component, f'deploy-image {sha} 100 1 7'), ('deploy', sha, 100, 1, 7))
        self.assertEqual(deploy.parse('platform', 'status'), ('status', None, None, None, None))
        for command in (f'deploy-image-v2 {sha} 100 1 7',
                        f'deploy-image {sha} 0 1 7',
                        f'deploy-image {sha} 100 1 7 extra'):
            with self.assertRaises(ValueError):
                deploy.parse('platform', command)

    def test_exact_current_main_and_aggregate_success_are_independent(self):
        sha = 'a' * 40
        good = {'id': 10, 'name': 'game-gate', 'head_sha': sha,
                'app': {'slug': 'github-actions'}, 'conclusion': 'success'}
        # Change exactly one authority fact per negative case.
        cases = [({'protected': False, 'commit': {'sha': sha}}, [good]), ({'protected': True, 'commit': {'sha': 'b' * 40}}, [good]),
                 ({'protected': True, 'commit': {'sha': sha}}, []),
                 ({'protected': True, 'commit': {'sha': sha}}, [dict(good, head_sha='b' * 40)]),
                 ({'protected': True, 'commit': {'sha': sha}}, [dict(good, app={'slug': 'other'})]),
                 ({'protected': True, 'commit': {'sha': sha}}, [dict(good, conclusion='failure')]),
                 ({'protected': True, 'commit': {'sha': sha}}, [good, dict(good, id=11, conclusion=None)])]
        for main, checks in cases:
            with self.subTest(main=main, checks=checks), patch.object(deploy, 'api', side_effect=[main, {'check_runs': checks}]), self.assertRaises(ValueError):
                deploy.qualify('game', sha)
        with patch.object(deploy, 'api', side_effect=[{'protected': True, 'commit': {'sha': sha}}, {'check_runs': [good]}]):
            deploy.qualify('game', sha)

    def test_running_container_must_match_retained_incarnation(self):
        with patch.object(deploy, 'ROOT') as root, patch.object(deploy, 'run'), patch.object(deploy, 'inspect') as inspect:
            root.__truediv__.return_value.read_text.return_value = '{"phase":"ready","cycle":"expected"}'
            root.__truediv__.return_value.exists.return_value = False
            inspect.return_value = {'State': {'Running': True}, 'Config': {'Labels': {'io.oteryn.launch-cycle': 'other'}}}
            with self.assertRaisesRegex(ValueError, 'incarnation'):
                deploy.status('game')

    def test_key_cannot_bypass_workflow_or_environment_release(self):
        sha = 'a' * 40
        workflow = {'head_sha': sha, 'head_branch': 'main', 'event': 'workflow_dispatch',
                    'path': '.github/workflows/oracle-operations.yml', 'status': 'in_progress',
                    'run_attempt': 1, 'display_title': 'Oracle deploy ' + sha,
                    'repository': {'full_name': 'Oteryn/Oteryn-Game'},
                    'head_repository': {'full_name': 'Oteryn/Oteryn-Game'}}
        job = {'name': 'operate', 'status': 'in_progress', 'runner_name': 'oteryn-oracle-game'}
        for field, value in [('head_sha', 'b' * 40), ('head_branch', 'other'),
                             ('event', 'pull_request'), ('path', '.github/workflows/other.yml'),
                             ('status', 'completed'), ('run_attempt', 2),
                             ('display_title', 'Oracle status '),
                             ('head_repository', {'full_name': 'other/repo'})]:
            with self.subTest(field=field), patch.object(deploy, 'api', return_value=dict(workflow, **{field: value})), self.assertRaises(ValueError):
                deploy.qualify_workflow('game', sha, 100, 1)
        for changed_job in [dict(job, status='waiting'), dict(job, runner_name='other')]:
            with patch.object(deploy, 'api', side_effect=[workflow, {'jobs': [changed_job]}]), self.assertRaises(ValueError):
                deploy.qualify_workflow('game', sha, 100, 1)
        with patch.object(deploy, 'api', side_effect=[workflow, {'jobs': [job]}]):
            deploy.qualify_workflow('game', sha, 100, 1)


class RustDeployment(unittest.TestCase):
    def test_edge_passes_its_verified_client_as_one_trusted_proxy_hop(self):
        edge = (Path(__file__).with_name('Caddyfile')).read_text()
        self.assertIn('trusted_proxies_strict', edge)
        self.assertIn('header_up X-Forwarded-For {client_ip}', edge)
        self.assertIn('TRUSTED_PROXIES: 172.18.0.10', Path(__file__).with_name('public-platform.compose.yml').read_text())

    def test_gateway_composition_reaches_the_rust_loopback_issuer(self):
        checkout = Path(__file__).resolve().parents[2]
        config = (checkout / 'deploy/oracle/public-platform.compose.yml').read_text()
        edge = (checkout / 'deploy/oracle/Caddyfile').read_text()
        self.assertIn('network_mode: service:platform', config)
        self.assertIn('PORTAL_NATIVE_ADMISSION_BIND: 127.0.0.1:8091', config)
        self.assertIn('OTERYN_PLATFORM_BASE_URL: http://127.0.0.1:8091', config)
        self.assertIn('GATEWAY_LISTEN_ADDR: 0.0.0.0:8081', config)
        self.assertIn('reverse_proxy platform:8081', edge)
        self.assertIn('rewrite @native_ticket /api/v1/game-auth/tickets', edge)


LIVE_COMPOSE = '''name: oteryn-portal
x-portal: &portal
  image: oteryn-portal:0123abcd-arm64
  env_file: [portal.env]
services:
  portal-pg:
    image: postgres:18.6-bookworm
  portal:
    <<: *portal
    command: serve
  portal-worker:
    <<: *portal
    command: worker
  portal-gateway:
    image: oteryn-portal:0123abcd-arm64
    network_mode: service:portal
    command: gateway
networks:
  oteryn-oracle_private:
    external: true
'''
LIVE_GATEWAY = 'GATEWAY_LISTEN_ADDR=0.0.0.0:8081\nGATEWAY_VERSION=portal-rs-0123abcd\n'


class LivePortalDeployment(unittest.TestCase):
    sha = 'fedcba98' + 'a' * 32
    STREAM = object()

    def host(self, temporary, gateway=LIVE_GATEWAY):
        root = Path(temporary)
        portal = root / 'opt-oteryn-portal'
        portal.mkdir()
        (portal / 'compose.yml').write_text(LIVE_COMPOSE)
        (portal / 'compose.yml').chmod(0o640)
        (portal / 'gateway.env').write_text(gateway)
        (portal / 'gateway.env').chmod(0o600)
        state = root / 'state'
        state.mkdir()
        return portal, state

    def deploy(self, portal, state, *, fail=None, reauthorize=None, ready=None, probe=None,
               fail_backup=False, fail_restore=False, fail_activation=False, leftover='', through_main=False,
               save_base=None, restore_base=None, on_migration=None, asset_status=None,
               main_qualify=False, capacity=lambda: 60, http=None, resolve_worker=False,
               migrate=None, snapshot=lambda: 'f', requested_sha=None, window_open=True):
        calls = []
        running = True
        now = 0
        def sleep(delay):
            nonlocal now
            now += delay

        release_ready = deploy.wait_platform
        marker = state / 'edge-marker'
        compose = ['docker', 'compose', '-p', 'oteryn-portal', '-f', str(portal / 'compose.yml')]
        worker_config = compose + ['config', '--format', 'json', 'portal-worker']
        real_check_output = subprocess.check_output

        def worker_environment(args, **kwargs):
            calls.append((args, kwargs))
            self.assertEqual(args, worker_config)
            if resolve_worker:
                return real_check_output(args, **kwargs)
            return '{"services":{"portal-worker":{}}}'

        def command(args, **kwargs):
            nonlocal running
            calls.append((args, kwargs))
            if args[:len(compose)] == compose:
                if 'stop' in args:
                    running = False
                if 'up' in args:
                    running = True
            if migrate and args == self.migrate(compose):
                migrate(args)
            if on_migration and args[-2:] == ['portal', 'migrate']:
                on_migration()
            if args[:len(compose)] == compose and args[-2:] == ['portal', 'check-image']:
                override, offline = (Path(args[i]) for i in (len(compose) + 1, len(compose) + 3))
                self.assertEqual(json.loads(override.read_text()),
                                 {'services': {'portal': {'image': deploy.portal_image(self.sha)}}})
                self.assertIn('networks: !reset []', offline.read_text())
                self.assertIn('network_mode: none', offline.read_text())
            if fail and args[-len(fail):] == fail:
                raise subprocess.CalledProcessError(1, args)
            if args[-1] == 'https://api.github.com/rate_limit':
                return json.dumps({'resources': {'core': {'remaining': capacity()}}})
            if http and args[0] == 'curl':
                return http(args[-1])
            if args[0] == 'curl' and asset_status is not None:
                return asset_status(args[-1], runtime_image())
            if kwargs.get('output'):
                return ''

        def runtime_image():
            return 'new-id' if deploy.portal_image(self.sha) in (portal / 'compose.yml').read_text() else 'old-id'

        def container(name):
            info = self.containers(image=runtime_image())(name)
            info['State']['Running'] = running
            info['HostConfig'] = {'RestartPolicy': {'Name': 'unless-stopped'}}
            return info

        def backup(path, publish):
            calls.append((['backup'], {}))
            self.assertFalse(running, 'physical backup started with writers running')
            if fail_backup:
                raise ValueError('backup failed')
            if save_base is not None:
                save_base(path, publish)
            else:
                path.write_text('original restore point')

        def restore(path, run, inspect):
            calls.append((['restore', path.name], {}))
            self.assertFalse(running, 'database restore started with writers running')
            if fail_restore:
                raise ValueError('restore failed')
            if restore_base is not None:
                restore_base(path)

        def edge_preflight(run, *, in_maintenance=False):
            if marker.is_file() != in_maintenance:
                raise ValueError('unexpected maintenance marker state')

        def edge(run, enabled):
            calls.append((['edge', enabled], {}))
            if enabled:
                marker.touch()
            elif fail_activation:
                raise ValueError('edge activation failed')
            else:
                marker.unlink()

        image = {'Architecture': 'arm64', 'Id': 'new-id',
                 'Config': {'Labels': {'org.opencontainers.image.revision': self.sha}}}

        def readiness_inspect(kind, name, deadline):
            if kind == 'image':
                return image
            if not http:
                return container(name)
            candidate = deploy.portal_image(self.sha) in (portal / 'compose.yml').read_text()
            return {'Id': name, 'Image': 'new-id' if candidate else 'old-id', 'RestartCount': 0,
                    'State': {'Running': running, 'StartedAt': 'start'},
                    'NetworkSettings': {'Networks': {deploy.PORTAL_NETWORK: {'IPAddress': '172.18.0.42'}}}}

        def readiness(image_id, **kwargs):
            authorize = kwargs.pop('authorize', None)
            deadline = kwargs.pop('deadline', None)
            if ready:
                ready(image_id, **kwargs)
            else:
                calls.append((['ready', image_id], kwargs))
            if authorize:
                authorize(deadline)

        database = Mock(container='postgres-id')
        database.backup.side_effect = backup
        database.restore.side_effect = restore
        database.sql.side_effect = lambda run, statement: snapshot()
        with patch.object(deploy, 'PORTAL', portal), patch.object(deploy, 'STATE', state), \
             patch.object(deploy, 'run', side_effect=command), \
             patch.object(deploy.maintenance.subprocess, 'check_output', side_effect=worker_environment), \
             patch.object(deploy, 'inspect', side_effect=container), \
             patch.object(deploy, 'inspect_with_deadline', side_effect=readiness_inspect), \
             patch.object(deploy, 'inspect_image', side_effect=lambda tag: image if tag == deploy.portal_image(self.sha)
                          else {'Id': 'old-id'}), \
             patch.object(deploy, 'portal_ready', side_effect=probe or (lambda: calls.append((['probe'], {})))), \
             patch.multiple(deploy, contract=Mock(return_value='portal-rs-1'),
                            load_portal_image=lambda *args: calls.append((['load', *args], {}))), \
             patch.object(deploy.maintenance, 'PostgresRestorePoint', return_value=database), \
             patch.object(deploy.maintenance, 'edge_preflight', side_effect=edge_preflight), \
             patch.object(deploy.maintenance, 'edge_maintenance', side_effect=edge), \
             patch.object(deploy.maintenance, 'await_window'), \
             patch.object(deploy.maintenance, 'window_open', return_value=window_open), \
             patch.object(deploy, 'migration_container', wraps=deploy.migration_container,
                          side_effect=['', leftover] if leftover else None), \
             patch.object(deploy, 'reauthorize', side_effect=reauthorize), \
             (nullcontext() if http else patch.object(deploy.time, 'monotonic', side_effect=lambda: now)), \
             patch.object(deploy.time, 'sleep', side_effect=None if http else sleep), \
             patch.object(deploy, 'wait_platform', side_effect=(
                 release_ready if asset_status is not None or http else readiness)):
            try:
                if through_main:
                    command = f'deploy-image {requested_sha} 100 1 7' if requested_sha else None
                    self.run_main(main_qualify=main_qualify, command=command)
                else:
                    deploy.platform_deploy(Path('/archive'), self.sha, 100, 1, 7, self.STREAM)
            except BaseException as error:
                error.calls = calls
                raise
        return calls, compose

    def run_main(self, *, main_qualify=False, command=None):
        with patch.object(deploy.os, 'geteuid', return_value=0), \
             patch.dict(os.environ, {'SSH_ORIGINAL_COMMAND': command or f'deploy-image {self.sha} 100 1 7'}), \
             patch.object(deploy.sys, 'argv', ['actions-deploy.py', 'platform']), \
             (nullcontext() if main_qualify else patch.object(deploy, 'qualify')), \
             patch.object(deploy, 'source', return_value=Path('/archive')):
            deploy.main()

    def migrate(self, compose):
        return compose + ['run', '--rm', '-T', '--no-deps', '--name', deploy.PORTAL_MIGRATION, 'portal', 'migrate']

    def up(self, compose, *roles):
        return compose + ['up', '-d', '--no-deps', '--no-build', '--pull', 'never', *roles]

    def test_release_checks_retained_worker_sender_before_stopping_writers(self):
        for enabled, sender, allowed in (
            ('true', None, False),
            ('true', ' ', False),
            ('true', 'security@example.invalid', True),
            ('false', None, True),
        ):
            with self.subTest(enabled=enabled, sender=sender), tempfile.TemporaryDirectory() as temporary:
                portal, state = self.host(temporary)
                settings = f'OTERYN_ACCOUNT_EMAIL_CHANGE={enabled}\nOTERYN_MAIL_FROM=portal@example.invalid\n'
                if sender is not None:
                    settings += f'OTERYN_SMTP_FROM="{sender}"\n'
                env_file = portal / 'portal.env'
                env_file.touch(mode=0o600)
                env_file.write_text(settings)
                if allowed:
                    with self.assertRaises(subprocess.CalledProcessError) as raised:
                        self.deploy(portal, state, fail=['never', 'portal-worker'], resolve_worker=True)
                    argv = [args for args, _ in raised.exception.calls]
                    config = next(args for args in argv if args[-4:] ==
                                  ['config', '--format', 'json', 'portal-worker'])
                    self.assertLess(argv.index(config), argv.index(['edge', True]))
                    self.assertIn(['restore', self.sha + '-platform.base.tar'], argv)
                    worker = json.loads(subprocess.check_output(config, text=True))['services']['portal-worker']
                    self.assertEqual(worker['image'], 'oteryn-portal:0123abcd-arm64')
                    self.assertEqual(worker['environment'].get('OTERYN_SMTP_FROM'), sender)
                else:
                    with self.assertRaisesRegex(ValueError, 'OTERYN_SMTP_FROM') as raised:
                        self.deploy(portal, state, resolve_worker=True)
                    self.assertFalse(any(args == ['edge', True] or 'stop' in args or 'up' in args
                                         for args, _ in raised.exception.calls))
                    self.assertEqual((portal / 'compose.yml').read_text(), LIVE_COMPOSE)
                    self.assertFalse((state / 'platform-pending.json').exists())
                self.assertEqual(env_file.read_text(), settings)

    def test_release_rewrites_both_image_lines_then_migrates_and_starts_the_roles(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            calls, compose = self.deploy(portal, state)
            argv = [args for args, _ in calls]
            self.assertEqual(argv[0], ['load', self.sha, 100, 1, 7, self.STREAM])
            self.assertFalse(any('build' in args for args in argv))
            self.assertEqual(argv[1], ['docker', 'run', '--rm', '--network', 'none',
                                      'oteryn-portal:fedcba98-arm64', 'check-image'])
            migrate = argv.index(self.migrate(compose))
            up = argv.index(self.up(compose, 'portal', 'portal-gateway'))
            worker = argv.index(self.up(compose, 'portal-worker'))
            stopped = argv.index(compose + ['stop', '--timeout', '45', *deploy.PORTAL_APPS])
            self.assertLess(argv.index(['edge', True]), stopped)
            self.assertLess(stopped, argv.index(['backup']))
            check = ['run', '--rm', '-T', '--no-deps', 'portal', 'check-signup-legal']
            checks = [index for index, args in enumerate(argv) if args[-len(check):] == check]
            self.assertEqual(len(checks), 2)
            self.assertEqual(argv[checks[0]][:len(compose) + 1], compose + ['-f'])
            self.assertLess(checks[0], argv.index(['backup']))
            self.assertLess(migrate, checks[1])
            self.assertLess(checks[1], up)
            self.assertLess(argv.index(['probe']), argv.index(['backup']))
            self.assertLess(argv.index(['backup']), migrate)
            self.assertLess(migrate, up)
            self.assertLess(up, calls.index((['ready', 'new-id'], {'with_worker': False})))
            self.assertLess(calls.index((['ready', 'new-id'], {'with_worker': False})), worker)
            self.assertLess(worker, calls.index((['ready', 'new-id'], {})))
            self.assertLess(calls.index((['ready', 'new-id'], {})), argv.index(['edge', False]))
            self.assertEqual(len([a for a in argv if 'up' in a]), 2)
            self.assertFalse(any(a[0] == 'restore' for a in argv))
            self.assertNotIn(str(portal / 'src'), ' '.join(' '.join(map(str, a)) for a in argv))
            compose_text = (portal / 'compose.yml').read_text()
            self.assertEqual(compose_text, LIVE_COMPOSE.replace('oteryn-portal:0123abcd-arm64', 'oteryn-portal:fedcba98-arm64'))
            self.assertIn('image: postgres:18.6-bookworm', compose_text)
            self.assertEqual((portal / 'gateway.env').read_text(), LIVE_GATEWAY.replace('portal-rs-0123abcd', 'portal-rs-fedcba98'))
            self.assertEqual(stat.S_IMODE((portal / 'compose.yml').stat().st_mode), 0o640)
            self.assertEqual(stat.S_IMODE((portal / 'gateway.env').stat().st_mode), 0o600)
            self.assertEqual((state / (self.sha + '-portal.compose.before')).read_text(), LIVE_COMPOSE)
            self.assertEqual((state / (self.sha + '-portal.gateway.before')).read_text(), LIVE_GATEWAY)
            self.assertFalse((state / 'platform-pending.json').exists())
            current = json.loads((state / 'platform-current.json').read_text())
            self.assertEqual(current, {'component': 'platform', 'sha': self.sha, 'phase': 'ready',
                                       'schema': 'portal-rs-1', 'previous_image': 'old-id', 'platform_image': 'new-id',
                                       'database': 'postgres-id', 'backup': self.sha + '-platform.base.tar',
                                       'restore_required': False})
            self.assertEqual(json.loads((state / (self.sha + '-platform.json')).read_text()),
                             {'component': 'platform', 'sha': self.sha, 'ready': True})
            self.assertEqual(sorted(p.name for p in portal.iterdir()), ['compose.yml', 'gateway.env'])

    def test_candidate_with_unstaged_legal_editions_cannot_replace_the_running_release(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            check = ['run', '--rm', '-T', '--no-deps', 'portal', 'check-signup-legal']
            with self.assertRaises(subprocess.CalledProcessError) as raised:
                self.deploy(portal, state, fail=check)
            argv = [args for args, _ in raised.exception.calls]
            self.assertEqual(argv[-1][-len(check):], check)
            self.assertFalse(any('backup' in args or 'migrate' in args or 'up' in args for args in argv))
            self.assertEqual((portal / 'compose.yml').read_text(), LIVE_COMPOSE)
            self.assertEqual((portal / 'gateway.env').read_text(), LIVE_GATEWAY)
            self.assertEqual(list(state.iterdir()), [])

    def test_effective_web_assets_are_checked_before_maintenance(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            with self.assertRaises(subprocess.CalledProcessError) as raised:
                self.deploy(portal, state, fail=['portal', 'check-image'])
            argv = [args for args, _ in raised.exception.calls]
            self.assertEqual(argv[-1][-2:], ['portal', 'check-image'])
            self.assertFalse(any(args[0] == 'edge' or 'stop' in args or 'migrate' in args for args in argv))
            self.assertEqual((portal / 'compose.yml').read_text(), LIVE_COMPOSE)
            self.assertEqual((portal / 'gateway.env').read_text(), LIVE_GATEWAY)
            self.assertEqual(list(state.iterdir()), [])

    def test_served_assets_gate_activation_before_and_after_worker_start(self):
        for missing in (None, 'candidate', 'worker_started'):
            with self.subTest(missing=missing), tempfile.TemporaryDirectory() as temporary:
                portal, state = self.host(temporary)
                asset_requests = []

                def asset_status(url, image):
                    if image == 'new-id' and url.endswith('/static/css/tokens.css'):
                        asset_requests.append(url)
                        if missing == 'candidate' or (missing == 'worker_started' and len(asset_requests) >= 3):
                            return '404'
                    return '200'

                if missing is None:
                    calls, _ = self.deploy(portal, state, asset_status=asset_status)
                    # Two stable samples per phase, plus the fresh cutover sample after authorization.
                    self.assertEqual(len(asset_requests), 5)
                    self.assertIn((['edge', False], {}), calls)
                    self.assertTrue((state / (self.sha + '-platform.json')).is_file())
                else:
                    with self.assertRaisesRegex(ValueError, 'deadline') as raised:
                        self.deploy(portal, state, asset_status=asset_status)
                    self.assertIn('/static/css/tokens.css', str(raised.exception.__cause__))
                    argv = [args for args, _ in raised.exception.calls]
                    worker_up = self.up(deploy.portal_compose()[:-1] + [str(portal / 'compose.yml')], 'portal-worker')
                    self.assertEqual(worker_up in argv, missing == 'worker_started')
                    self.assertEqual(json.loads((state / 'platform-pending.json').read_text())['phase'], 'rolled_back')
                    self.assertFalse((state / 'platform-current.json').exists())

    def test_rollback_leaves_maintenance_on_when_restored_assets_are_missing(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            with self.assertRaisesRegex(ValueError, 'deadline') as raised:
                self.deploy(portal, state, fail=['portal', 'migrate'], asset_status=lambda url, image:
                            '404' if image == 'old-id' and url.endswith('/static/passkeys.js') else '200')
            self.assertIn('/static/passkeys.js', str(raised.exception.__cause__))
            argv = [args for args, _ in raised.exception.calls]
            self.assertIn(['restore', self.sha + '-platform.base.tar'], argv)
            self.assertNotIn(['edge', False], argv)
            self.assertEqual((portal / 'compose.yml').read_text(), LIVE_COMPOSE)
            self.assertEqual(json.loads((state / 'platform-pending.json').read_text())['phase'], 'database_restored')

    def test_failed_image_check_stops_before_any_deployment_effects(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            check = ['check-image']
            with self.assertRaises(subprocess.CalledProcessError) as raised:
                self.deploy(portal, state, fail=check)
            argv = [args for args, _ in raised.exception.calls]
            self.assertEqual(len(argv), 2)
            self.assertEqual(argv[-1][-len(check):], check)
            self.assertEqual((portal / 'compose.yml').read_text(), LIVE_COMPOSE)
            self.assertEqual((portal / 'gateway.env').read_text(), LIVE_GATEWAY)
            self.assertEqual(list(state.iterdir()), [])

    def test_rollback_stops_interrupted_compose_replacement_with_missing_canonical_name(self):
        replacement = 'a' * 64
        compose = deploy.portal_compose()

        def command(args, **kwargs):
            if 'ps' in args and 'label=com.docker.compose.service=portal-worker' in args:
                return replacement + '\n'
            if kwargs.get('output'):
                return ''

        with patch.object(deploy, 'run', side_effect=command) as run, \
                patch.object(deploy, 'inspect', side_effect=[
                    {'State': {'Running': True}}, {'State': {'Running': False}},
                ]) as inspect:
            deploy.stop_platform(compose)
        self.assertIn(call(['docker', 'stop', '--time', '45', replacement], timeout=60),
                      run.call_args_list)
        self.assertEqual(inspect.call_args_list, [call(replacement), call(replacement)])

    def test_stop_fails_closed_if_docker_cannot_list_project_roles(self):
        error = subprocess.CalledProcessError(1, ['docker', 'ps'])
        with patch.object(deploy, 'run', side_effect=[None, error]), \
                patch.object(deploy, 'inspect') as inspect, self.assertRaises(subprocess.CalledProcessError):
            deploy.stop_platform(deploy.portal_compose())
        inspect.assert_not_called()

    def test_failed_migration_restores_the_previous_release_and_requires_reconciliation(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            with self.assertRaises(subprocess.CalledProcessError) as raised:
                self.deploy(portal, state, fail=['portal', 'migrate'])
            argv = [args for args, _ in raised.exception.calls]
            compose = deploy.portal_compose()
            compose[-1] = str(portal / 'compose.yml')
            self.assertEqual((portal / 'compose.yml').read_text(), LIVE_COMPOSE)
            self.assertEqual((portal / 'gateway.env').read_text(), LIVE_GATEWAY)
            self.assertEqual(stat.S_IMODE((portal / 'compose.yml').stat().st_mode), 0o640)
            migration = argv.index(self.migrate(compose))
            restore = argv.index(['restore', self.sha + '-platform.base.tar'])
            restart = argv.index(self.up(compose, *deploy.PORTAL_APPS))
            self.assertLess(migration, restore)
            self.assertLess(restore, restart)
            self.assertEqual(argv[restart + 1:], [['ready', 'old-id'], ['edge', False]])
            self.assertFalse(any('pg_restore' in a or 'dropdb' in a or 'down' in a for a in argv))
            self.assertEqual(json.loads((state / 'platform-pending.json').read_text())['phase'], 'rolled_back')
            self.assertFalse((state / 'platform-current.json').exists())
            with patch.object(deploy, 'STATE', state), self.assertRaisesRegex(ValueError, 'reconciliation'):
                deploy.status('platform')

    def test_invalid_deploy_backup_never_reaches_spool_or_migration(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            spool = Path(temporary) / 'spool'
            spool.mkdir()
            offsite = importlib.import_module('offsite-backup')

            def malformed(destination, publish):
                archive = state / 'staged.tar'
                with tarfile.open(archive, 'w') as stream:
                    member = tarfile.TarInfo('../unexpected')
                    stream.addfile(member)
                publish(archive, destination)

            with patch.object(offsite, 'spool', return_value=spool), \
                    self.assertRaisesRegex(offsite.BackupError, 'invalid member') as raised:
                self.deploy(portal, state, save_base=malformed)
            argv = [args for args, _ in raised.exception.calls]
            self.assertFalse(any('migrate' in args or args[0] == 'restore' for args in argv))
            self.assertFalse(list((spool / 'base').iterdir()))
            self.assertEqual((portal / 'compose.yml').read_text(), LIVE_COMPOSE)
            self.assertEqual(json.loads((state / 'platform-pending.json').read_text())['phase'], 'rolled_back')

    def test_display_name_snapshot_pauses_oracle_deploy_and_resumes_after_operator_choice(self):
        # The database boundary models the migrator's committed snapshot and
        # nonzero exit. Deliberately use generic stderr and exit status.
        snapshot = {}
        canonical = {}

        def migrate(args):
            if not snapshot:
                snapshot.update(account='Staff name', profile='Owner name', choice=None)
            if snapshot['choice'] is None:
                raise subprocess.CalledProcessError(1, args, output='migration failed')
            canonical['name'] = snapshot[snapshot['choice']]
            snapshot.clear()

        fixture = dict(through_main=True, migrate=migrate, snapshot=lambda: 't' if snapshot else 'f')
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            pending = state / 'platform-pending.json'
            backup = state / (self.sha + '-platform.base.tar')
            for newly_staged in (True, False):
                with self.assertRaisesRegex(ValueError, 'display-name reconciliation required') as raised:
                    self.deploy(portal, state, **fixture)
                argv = [args for args, _ in raised.exception.calls]
                self.assertFalse(any('up' in args or args[0] == 'restore' or args == ['edge', False]
                                     for args in argv))
                self.assertEqual(['backup'] in argv, newly_staged)
                self.assertTrue((state / 'edge-marker').is_file())
                self.assertEqual(json.loads(pending.read_text())['phase'], 'reconciling_display_names')
                self.assertEqual(snapshot, {'account': 'Staff name', 'profile': 'Owner name', 'choice': None})
                self.assertFalse((state / 'platform-current.json').exists())
            snapshot['choice'] = 'profile'
            pending.with_suffix('.json.actions-next').write_text('interrupted journal update')
            calls, compose = self.deploy(portal, state, **fixture)
            argv = [args for args, _ in calls]
            self.assertFalse(any(args[0] in ('backup', 'restore') or 'build' in args for args in argv))
            self.assertEqual(backup.read_text(), 'original restore point')
            self.assertEqual(canonical, {'name': 'Owner name'})
            self.assertLess(argv.index(self.migrate(compose)), argv.index(self.up(compose, 'portal-worker')))
            self.assertLess(argv.index(self.up(compose, 'portal-worker')), argv.index(['edge', False]))
            self.assertFalse(pending.exists())
            self.assertEqual(json.loads((state / 'platform-current.json').read_text())['phase'], 'ready')
            self.assertTrue((state / (self.sha + '-platform.json')).is_file())

    def test_display_name_resume_refuses_other_release_expired_approval_and_changed_config(self):
        def refuse_migration(args):
            raise subprocess.CalledProcessError(1, args)

        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            fixture = dict(through_main=True, migrate=refuse_migration, snapshot=lambda: 't')
            with self.assertRaisesRegex(ValueError, 'display-name reconciliation required'):
                self.deploy(portal, state, **fixture)
            pending = state / 'platform-pending.json'
            original = pending.read_text()
            with (state / 'deployment.lock').open('a') as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                with self.assertRaises(BlockingIOError):
                    self.deploy(portal, state, **fixture)

            def expire(*args):
                raise ValueError('workflow expired')

            for options, reason in (({'requested_sha': 'b' * 40}, 'explicit reconciliation'),
                                    ({'reauthorize': expire}, 'workflow expired'),
                                    ({'window_open': False}, 'window closed'),
                                    ({'snapshot': lambda: 'f'}, 'snapshot is missing')):
                with self.subTest(reason=reason), self.assertRaisesRegex(ValueError, reason) as raised:
                    self.deploy(portal, state, **(fixture | options))
                self.assertFalse(any('migrate' in args or 'up' in args or args[0] == 'restore'
                                     for args, _ in raised.exception.calls))
                self.assertEqual(pending.read_text(), original)
            with (portal / 'compose.yml').open('a') as compose:
                compose.write('# drift\n')
            with self.assertRaisesRegex(ValueError, 'configuration differs'):
                self.deploy(portal, state, **fixture)
            self.assertEqual(pending.read_text(), original)

    def test_interrupted_display_name_migration_resumes_only_with_a_frozen_snapshot(self):
        def interrupt(args):
            raise subprocess.TimeoutExpired(args, 300)

        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            with self.assertRaises(subprocess.TimeoutExpired) as raised:
                self.deploy(portal, state, through_main=True, migrate=interrupt)
            self.assertFalse(any(args[0] == 'restore' for args, _ in raised.exception.calls))
            pending = state / 'platform-pending.json'
            self.assertEqual(json.loads(pending.read_text())['phase'], 'migrating')
            with self.assertRaisesRegex(ValueError, 'snapshot is missing'):
                self.deploy(portal, state, through_main=True)
            calls, _ = self.deploy(portal, state, through_main=True, snapshot=lambda: 't')
            self.assertFalse(any(args[0] in ('backup', 'restore') for args, _ in calls))
            self.assertFalse(pending.exists())

    def test_failed_readiness_after_display_name_resume_restores_original_backup(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            with self.assertRaisesRegex(ValueError, 'display-name reconciliation required'):
                self.deploy(portal, state, through_main=True, fail=['portal', 'migrate'], snapshot=lambda: 't')

            def unready(image_id, **kwargs):
                if image_id == 'new-id':
                    raise ValueError('candidate unready')

            with self.assertRaisesRegex(ValueError, 'candidate unready') as raised:
                self.deploy(portal, state, through_main=True, ready=unready, snapshot=lambda: 't')
            argv = [args for args, _ in raised.exception.calls]
            self.assertNotIn(['backup'], argv)
            restore = argv.index(['restore', self.sha + '-platform.base.tar'])
            compose = deploy.portal_compose()[:-1] + [str(portal / 'compose.yml')]
            self.assertIn(self.up(compose, *deploy.PORTAL_APPS), argv[restore + 1:])
            self.assertLess(restore, argv.index(['edge', False]))
            self.assertEqual((portal / 'compose.yml').read_text(), LIVE_COMPOSE)
            self.assertEqual(json.loads((state / 'platform-pending.json').read_text())['phase'], 'rolled_back')
            self.assertFalse((state / (self.sha + '-platform.json')).exists())

    def test_failed_readiness_restores_the_previous_release(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)

            def unready(image_id, **kwargs):
                if image_id == 'new-id' and not kwargs:
                    raise ValueError('deployment readiness deadline exceeded')

            with self.assertRaisesRegex(ValueError, 'deadline') as raised:
                self.deploy(portal, state, ready=unready, leftover='timed-out-migration')
            argv = [args for args, _ in raised.exception.calls]
            restore = argv.index(['restore', self.sha + '-platform.base.tar'])
            self.assertEqual(argv[restore - 1], ['docker', 'rm', '-f', 'timed-out-migration'])
            role_checks = argv[restore - 4:restore - 1]
            self.assertEqual([args[-1] for args in role_checks],
                             ['label=com.docker.compose.service=' + role for role in deploy.PORTAL_APPS])
            self.assertIn('stop', argv[restore - 5])
            self.assertEqual((portal / 'compose.yml').read_text(), LIVE_COMPOSE)
            self.assertEqual((portal / 'gateway.env').read_text(), LIVE_GATEWAY)
            self.assertEqual(json.loads((state / 'platform-pending.json').read_text())['phase'], 'rolled_back')

    def test_canceled_workflow_after_backup_changes_neither_schema_nor_release(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            with self.assertRaisesRegex(ValueError, 'canceled') as raised:
                self.deploy(portal, state, reauthorize=[None, None, ValueError('workflow canceled')])
            argv = [args for args, _ in raised.exception.calls]
            self.assertIn(['backup'], argv)
            self.assertFalse(any('migrate' in a or 'restore' in a for a in argv))
            self.assertEqual(argv[-2:], [['ready', 'old-id'], ['edge', False]])
            self.assertEqual((portal / 'compose.yml').read_text(), LIVE_COMPOSE)
            self.assertFalse((state / 'platform-current.json').exists())
            self.assertEqual(json.loads((state / 'platform-pending.json').read_text())['phase'], 'rolled_back')

    def test_activation_reauthorizes_after_worker_readiness(self):
        repo = deploy.REPOS['platform']
        repository = {'full_name': 'Oteryn/' + repo}
        branch = repo + '/branches/main'
        checks = repo + '/commits/' + self.sha + '/check-runs?per_page=100'
        workflow = repo + '/actions/runs/100'
        jobs = workflow + '/attempts/1/jobs'
        reauthorize = deploy.reauthorize
        for main_sha, attempt, refusal in (
            (self.sha, 1, None),
            ('b' * 40, 1, 'source must equal current protected main'),
            (self.sha, 2, 'deployment requires its exact active protected workflow request'),
        ):
            with self.subTest(main_sha=main_sha, attempt=attempt), tempfile.TemporaryDirectory() as temporary:
                portal, state = self.host(temporary)
                pending = state / 'platform-pending.json'
                receipt = state / (self.sha + '-platform.json')
                current = state / 'platform-current.json'
                previous = json.dumps({'sha': '0123abcd' + '0' * 32, 'phase': 'ready'})
                current.write_text(previous)
                candidate_ready = False
                activation_checks = []
                predecessor_ready = []

                def ready(image_id, *, with_worker=True, predecessor=False):
                    nonlocal candidate_ready
                    if image_id == 'new-id' and with_worker:
                        candidate_ready = True
                    if predecessor:
                        predecessor_ready.append(image_id)

                def api(path, **kwargs):
                    if candidate_ready:
                        self.assertEqual(json.loads(pending.read_text())['phase'], 'migrated')
                        activation_checks.append(path)
                    return {
                        branch: {'protected': True, 'commit': {'sha': main_sha if candidate_ready else self.sha}},
                        checks: {'check_runs': [{'id': 1, 'name': 'platform-gate', 'head_sha': self.sha,
                                                'app': {'slug': 'github-actions'}, 'conclusion': 'success'}]},
                        workflow: {'head_sha': self.sha, 'head_branch': 'main', 'event': 'workflow_dispatch',
                                   'path': '.github/workflows/oracle-operations.yml', 'status': 'in_progress',
                                   'run_attempt': attempt if candidate_ready else 1,
                                   'display_title': 'Oracle deploy ' + self.sha,
                                   'repository': repository, 'head_repository': repository},
                        jobs: {'jobs': [{'name': 'operate', 'status': 'in_progress',
                                         'runner_name': 'oteryn-oracle-platform'}]},
                    }[path]

                with patch.object(deploy, 'api', side_effect=api):
                    if refusal:
                        with self.assertRaisesRegex(ValueError, refusal) as raised:
                            self.deploy(portal, state, reauthorize=reauthorize, ready=ready)
                        argv = [args for args, _ in raised.exception.calls]
                        self.assertIn(['restore', self.sha + '-platform.base.tar'], argv)
                        self.assertNotIn(['edge', False], argv[:-1])
                        self.assertEqual(argv[-1], ['edge', False])
                        self.assertEqual(predecessor_ready, ['old-id'])
                        self.assertEqual((portal / 'compose.yml').read_text(), LIVE_COMPOSE)
                        self.assertEqual(current.read_text(), previous)
                        self.assertFalse(receipt.exists())
                        self.assertEqual(json.loads(pending.read_text())['phase'], 'rolled_back')
                    else:
                        calls, _ = self.deploy(portal, state, reauthorize=reauthorize, ready=ready)
                        self.assertEqual(activation_checks, [checks, workflow, jobs, branch])
                        self.assertEqual(calls[-1][0], ['edge', False])
                        self.assertEqual(json.loads(current.read_text())['sha'], self.sha)
                        self.assertTrue(json.loads(receipt.read_text())['ready'])
                        self.assertFalse(pending.exists())

    def test_cutover_rejects_main_advanced_during_workflow_lookup(self):
        self.check_cutover_change('main')

    def test_cutover_rejects_unready_candidate_after_github_lookup(self):
        self.check_cutover_change('/readyz')
        self.check_cutover_change('/en/register')
        self.check_cutover_change('/pl/register')

    def test_cutover_authorization_and_fresh_probe_share_readiness_deadline(self):
        self.check_cutover_change('deadline')

    def test_cutover_restores_predecessor_if_shared_quota_is_consumed_after_preflight(self):
        self.check_cutover_change('quota')

    def test_platform_cutover_expires_while_activation_intent_is_written(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            now = 100
            journal = deploy.journal

            def slow_intent(component, sha, phase, **facts):
                nonlocal now
                journal(component, sha, phase, **facts)
                if phase == 'activating':
                    now += 60

            with patch.object(deploy, 'journal', side_effect=slow_intent), \
                 patch.object(deploy.time, 'monotonic', side_effect=lambda: now), \
                 self.assertRaisesRegex(ValueError, 'deadline') as raised:
                self.deploy(portal, state, through_main=True, http=lambda _: '200')
            argv = [args for args, _ in raised.exception.calls]
            self.assertIn(['restore', self.sha + '-platform.base.tar'], argv)
            self.assertNotIn(['edge', False], argv[:-1])
            self.assertEqual(argv[-1], ['edge', False])
            self.assertEqual(json.loads((state / 'platform-pending.json').read_text())['phase'], 'rolled_back')
            self.assertFalse((state / (self.sha + '-platform.json')).exists())

    def check_cutover_change(self, change):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            predecessor = {'sha': '0123abcd' + '0' * 32, 'phase': 'ready'}
            current = state / 'platform-current.json'
            current.write_text(json.dumps(predecessor))
            samples = 0
            changed = False
            now = 100
            deadlines = []

            def http(url):
                nonlocal samples
                if url.endswith('/pl/register'):
                    samples += 1
                candidate = LIVE_COMPOSE != (portal / 'compose.yml').read_text()
                return '503' if changed and candidate and url.endswith(change) else '200'

            def api(path, *, deadline=None):
                nonlocal changed, now
                if deadline is not None:
                    deadlines.append(deadline)
                if samples >= 4 and path.endswith('/jobs'):
                    changed = True
                    if change == 'deadline':
                        now += 60
                    if change == 'quota':
                        raise subprocess.CalledProcessError(22, ['curl'])
                return github_evidence('platform', self.sha, path,
                                       main_sha='b' * 40 if changed and change == 'main' else self.sha)

            reauthorize = deploy.reauthorize
            error_type = ValueError
            if change == 'main':
                refusal = 'current protected main'
            elif change == 'deadline':
                refusal = 'deadline'
            elif change == 'quota':
                error_type, refusal = subprocess.CalledProcessError, 'exit status 22'
            else:
                refusal = 'HTTP readiness probe failed: ' + change
            with patch.object(deploy, 'api', side_effect=api), \
                 patch.object(deploy.time, 'monotonic', side_effect=lambda: now), \
                 self.assertRaisesRegex(error_type, refusal) as raised:
                self.deploy(portal, state, reauthorize=reauthorize, through_main=True, http=http)
            self.assertTrue(changed)
            self.assertEqual(set(deadlines), {160})
            argv = [args for args, _ in raised.exception.calls]
            self.assertIn(['restore', self.sha + '-platform.base.tar'], argv)
            self.assertNotIn(['edge', False], argv[:-1])
            self.assertEqual(argv[-1], ['edge', False])
            self.assertEqual(json.loads(current.read_text()), predecessor)
            self.assertEqual(json.loads((state / 'platform-pending.json').read_text())['phase'], 'rolled_back')
            self.assertFalse((state / (self.sha + '-platform.json')).exists())

    def test_api_capacity_is_checked_before_any_platform_outage(self):
        reauthorize = deploy.reauthorize
        for available in (24, 26):
            with self.subTest(available=available), tempfile.TemporaryDirectory() as temporary:
                portal, state = self.host(temporary)
                quota = available
                preflight = []

                def api(path, **kwargs):
                    nonlocal quota
                    if quota == 0:
                        raise ValueError('API exhausted')
                    quota -= 1
                    return github_evidence('platform', self.sha, path)

                def capacity():
                    preflight.append(quota)
                    return quota

                with patch.object(deploy, 'api', side_effect=api):
                    if available == 24:
                        with self.assertRaisesRegex(ValueError, 'insufficient GitHub API quota') as raised:
                            self.deploy(portal, state, reauthorize=reauthorize, through_main=True,
                                        main_qualify=True, capacity=capacity)
                        argv = [args for args, _ in raised.exception.calls]
                        self.assertNotIn(['edge', True], argv)
                        self.assertNotIn(['backup'], argv)
                        self.assertEqual((portal / 'compose.yml').read_text(), LIVE_COMPOSE)
                        self.assertFalse((state / 'platform-pending.json').exists())
                    else:
                        self.deploy(portal, state, reauthorize=reauthorize, through_main=True,
                                    main_qualify=True, capacity=capacity, http=lambda _: '200')
                        self.assertTrue(json.loads((state / (self.sha + '-platform.json')).read_text())['ready'])
                        self.assertEqual(quota, 0)
                self.assertEqual(preflight, [available - 14])

    def test_interrupted_fenced_activation_blocks_status_and_deploy_replay(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            pending = state / 'platform-pending.json'
            with self.assertRaisesRegex(ValueError, 'activation failed'):
                self.deploy(portal, state, fail_activation=True, through_main=True)
            self.assertTrue((state / 'edge-marker').exists())
            retained = pending.read_text()
            self.assertEqual(json.loads(retained)['phase'], 'activating')
            with patch.object(deploy, 'STATE', state), patch.object(deploy, 'api') as api, \
                 patch.object(deploy.maintenance, 'edge_maintenance') as edge:
                with self.assertRaisesRegex(ValueError, 'explicit reconciliation'):
                    self.run_main()
                with self.assertRaisesRegex(ValueError, 'requires reconciliation'):
                    self.run_main(command='status')
            api.assert_not_called()
            edge.assert_not_called()
            self.assertEqual(pending.read_text(), retained)
            self.assertFalse((state / (self.sha + '-platform.json')).exists())

    def test_failed_backup_refuses_migration_and_restarts_the_unmodified_predecessor(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            with self.assertRaisesRegex(ValueError, 'backup failed') as raised:
                self.deploy(portal, state, fail_backup=True)
            argv = [args for args, _ in raised.exception.calls]
            self.assertFalse(any('migrate' in a or 'restore' in a for a in argv))
            self.assertEqual(argv[-2:], [['ready', 'old-id'], ['edge', False]])

    def test_failed_restore_leaves_writers_stopped_and_maintenance_enabled(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            with self.assertRaisesRegex(ValueError, 'restore failed') as raised:
                self.deploy(portal, state, fail=['portal', 'migrate'], fail_restore=True)
            argv = [args for args, _ in raised.exception.calls]
            self.assertFalse(any('up' in a for a in argv))
            self.assertNotIn(['edge', False], argv)
            self.assertEqual(json.loads((state / 'platform-pending.json').read_text())['phase'], 'recovering')

    def test_uncertain_edge_activation_requires_forward_reconciliation(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            with self.assertRaisesRegex(ValueError, 'activation failed') as raised:
                self.deploy(portal, state, fail_activation=True)
            argv = [args for args, _ in raised.exception.calls]
            self.assertFalse(any('restore' in a for a in argv))
            self.assertEqual(argv[-2:], [['ready', 'new-id'], ['edge', False]])
            self.assertEqual(json.loads((state / 'platform-pending.json').read_text())['phase'], 'activating')
            self.assertFalse((state / 'platform-current.json').exists())

    def test_unexpected_live_layout_is_refused_before_backup(self):
        layouts = [(LIVE_COMPOSE.replace('    image: oteryn-portal:0123abcd-arm64\n', '    image: other:1\n'), LIVE_GATEWAY),
                   (LIVE_COMPOSE + '  extra:\n    image: oteryn-portal:0123abcd-arm64\n', LIVE_GATEWAY),
                   (LIVE_COMPOSE, LIVE_GATEWAY + 'GATEWAY_VERSION=again\n')]
        for compose_text, gateway in layouts:
            with self.subTest(compose=compose_text, gateway=gateway), tempfile.TemporaryDirectory() as temporary:
                portal, state = self.host(temporary, gateway)
                (portal / 'compose.yml').write_text(compose_text)
                with self.assertRaisesRegex(ValueError, 'expected') as raised:
                    self.deploy(portal, state)
                self.assertNotIn(['backup'], [args for args, _ in raised.exception.calls])
                self.assertEqual((portal / 'compose.yml').read_text(), compose_text)
                self.assertEqual(list(state.iterdir()), [])

    def test_unprobeable_running_release_is_refused_before_backup(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            def unreachable():
                raise ValueError('portal readiness probe failed')
            with self.assertRaisesRegex(ValueError, 'readiness probe') as raised:
                self.deploy(portal, state, probe=unreachable)
            argv = [args for args, _ in raised.exception.calls]
            self.assertNotIn(['backup'], argv)
            self.assertFalse(any('migrate' in a or 'up' in a for a in argv))
            self.assertEqual((portal / 'compose.yml').read_text(), LIVE_COMPOSE)
            self.assertEqual(list(state.iterdir()), [])

    def test_gateway_without_a_version_line_is_left_unchanged(self):
        gateway = 'GATEWAY_LISTEN_ADDR=0.0.0.0:8081\n'
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary, gateway)
            self.deploy(portal, state)
            self.assertEqual((portal / 'gateway.env').read_text(), gateway)
            self.assertFalse((state / (self.sha + '-portal.gateway.before')).exists())

    def test_image_without_the_qualified_revision_is_refused_before_effects(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            calls = []
            image = {'Architecture': 'arm64', 'Id': 'new-id', 'Config': {'Labels': {}}}
            with patch.object(deploy, 'PORTAL', portal), patch.object(deploy, 'STATE', state), \
                 patch.object(deploy, 'run', side_effect=lambda args, **kw: calls.append(args)), \
                 patch.object(deploy, 'inspect_image', return_value=image), \
                 patch.object(deploy, 'contract', return_value='portal-rs-1'), \
                 patch.object(deploy, 'load_portal_image', side_effect=lambda *args: calls.append(args)), \
                 patch.object(deploy.maintenance, 'PostgresRestorePoint') as backup, patch.object(deploy, 'reauthorize'):
                with self.assertRaisesRegex(ValueError, 'provenance'):
                    deploy.platform_deploy(Path('/archive'), self.sha, 100, 1, 7, self.STREAM)
            backup.assert_not_called()
            self.assertEqual(len(calls), 1)

    def containers(self, *, image='new-id', worker_image=None, worker_state=None):
        def container(name, **kwargs):
            info = {'Id': name, 'State': {'Running': True, 'StartedAt': '2026-11-29T00:00:00Z'},
                    'Image': image, 'RestartCount': 0,
                    'NetworkSettings': {'Networks': {'oteryn-oracle_private': {'IPAddress': '172.18.0.42'}}}}
            if 'worker' in name:
                if worker_image:
                    info['Image'] = worker_image
                if worker_state:
                    info['State'] = worker_state
            return info
        return container

    def status(self, state, *, revision=None, allow_pending=False, **containers):
        opened = []
        def command(args, **kwargs):
            if args[0] == 'curl':
                opened.append(args[-1])
                return '200'
            self.assertEqual(args[:2], ['docker', 'exec'])
            self.assertEqual(args[3:5], ['/app/oteryn-portal', 'check-readiness'])
        labels = {'Config': {'Labels': {'org.opencontainers.image.revision': revision or self.sha}}}
        def inspect_with_deadline(kind, name, deadline):
            return labels if kind == 'image' else self.containers(**containers)(name)

        with patch.object(deploy, 'STATE', state), patch.object(deploy, 'inspect_with_deadline', side_effect=inspect_with_deadline), \
             patch.object(deploy, 'run', side_effect=command):
            deploy.status('platform', allow_pending=allow_pending)
        return opened

    def test_status_requires_the_recorded_release_in_every_role_and_a_ready_portal(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = Path(temporary)
            with self.assertRaisesRegex(ValueError, 'no runner-deployed'):
                self.status(state)
            (state / 'platform-current.json').write_text(json.dumps({'sha': self.sha, 'phase': 'ready'}))
            self.assertEqual(self.status(state), [
                'http://172.18.0.42:8080/readyz',
                'http://172.18.0.42:8080/en/register',
                'http://172.18.0.42:8080/pl/register',
                *('http://172.18.0.42:8080' + path for path in deploy.STATIC_PATHS),
                'http://172.18.0.42:8081/health',
            ])
            for kwargs, message in [({'revision': 'b' * 40}, 'recorded release'),
                                    ({'worker_image': 'other-id'}, 'different images'),
                                    ({'worker_state': {'Running': False}}, 'worker'),
                                    ({'worker_state': {'Running': True, 'Restarting': True}}, 'worker'),
                                    ({'worker_state': {'Running': True, 'Health': {'Status': 'unhealthy'}}}, 'worker')]:
                with self.subTest(**kwargs), self.assertRaisesRegex(ValueError, message):
                    self.status(state, **kwargs)
            (state / 'platform-pending.json').write_text(json.dumps({'sha': 'c' * 40}))
            with self.assertRaisesRegex(ValueError, 'reconciliation'):
                self.status(state)
            # During a release, readiness is measured against the pending revision.
            self.status(state, revision='c' * 40, allow_pending=True)

    def test_live_http_readiness_refuses_either_unavailable_signup_locale(self):
        statuses = {}
        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(statuses.get(self.path, 200))
                self.end_headers()

            def log_message(self, *args):
                pass

        with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
            thread = Thread(target=server.serve_forever)
            thread.start()
            networks = {'NetworkSettings': {'Networks': {
                deploy.PORTAL_NETWORK: {'IPAddress': '127.0.0.1'},
            }}}
            try:
                with patch.object(deploy, 'inspect', return_value=networks), \
                     patch.object(deploy, 'PORTAL_HTTP_PORT', server.server_port):
                    deploy.portal_ready(signup=True)
                    for path in ['/en/register', '/pl/register']:
                        statuses[path] = 503
                        deploy.portal_ready()
                        with self.assertRaisesRegex(ValueError, path):
                            deploy.portal_ready(signup=True)
                        statuses.clear()
            finally:
                server.shutdown()
                thread.join()

    def test_unreachable_portal_is_not_ready(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = Path(temporary)
            (state / 'platform-current.json').write_text(json.dumps({'sha': self.sha}))
            def inspect_with_deadline(kind, name, deadline):
                if kind == 'image':
                    return {'Config': {'Labels': {'org.opencontainers.image.revision': self.sha}}}
                return self.containers()(name)

            with patch.object(deploy, 'STATE', state), patch.object(deploy, 'inspect_with_deadline', side_effect=inspect_with_deadline), \
                 patch.object(deploy, 'run', side_effect=lambda args, **kw: '000' if args[0] == 'curl' else None):
                with self.assertRaisesRegex(ValueError, 'readiness probe'):
                    deploy.status('platform')

    def test_readiness_needs_two_stable_samples_of_the_new_image(self):
        with patch.object(deploy, 'platform_status', side_effect=[[0], [1], [1]]) as status, \
             patch.object(deploy.time, 'sleep') as sleep:
            deploy.wait_platform('new-id')
        self.assertEqual(sleep.call_count, 2)
        self.assertEqual(status.call_count, 3)
        self.assertTrue(all(call.kwargs == {'image_id': 'new-id', 'with_worker': True} for call in status.call_args_list))
        self.assertEqual(len({call.args[1] for call in status.call_args_list}), 1)

        now = 0
        def sleep(delay):
            nonlocal now
            now += delay

        with patch.object(deploy, 'platform_status', side_effect=ValueError('running image differs')), \
             patch.object(deploy.time, 'monotonic', side_effect=lambda: now), \
             patch.object(deploy.time, 'sleep', side_effect=sleep):
            with self.assertRaisesRegex(ValueError, 'deadline') as expired:
                deploy.wait_platform('new-id')
        self.assertEqual(now, deploy.RELEASE_TIMEOUT)
        self.assertRegex(str(expired.exception.__cause__), 'running image differs')

    def test_release_receipt_uses_the_bounded_platform_probe_without_another_retry_loop(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            with patch.object(deploy, 'status') as status:
                calls, _ = self.deploy(portal, state, through_main=True)
            status.assert_not_called()
            self.assertEqual([(args, options) for args, options in calls if args[0] == 'ready'], [
                (['ready', 'new-id'], {'with_worker': False}),
                (['ready', 'new-id'], {}),
            ])
            self.assertEqual(json.loads((state / 'platform-current.json').read_text())['phase'], 'ready')
            self.assertFalse((state / 'platform-pending.json').exists())

    def test_maintenance_probes_candidate_before_worker_and_restored_predecessor(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = Path(temporary)
            (state / 'platform-pending.json').write_text(json.dumps({'sha': self.sha}))
            labels = {'Config': {'Labels': {deploy.REVISION: self.sha}}}
            inspect_container = self.containers()
            calls = []
            def inspect_with_deadline(kind, name, deadline):
                calls.append(('inspect', kind, name))
                return labels if kind == 'image' else inspect_container(name)

            def command(args, **kwargs):
                calls.append(tuple(args))
                if args[0] == 'curl':
                    return '200'

            with patch.object(deploy, 'STATE', state), patch.object(deploy, 'inspect_with_deadline', side_effect=inspect_with_deadline), \
                 patch.object(deploy, 'run', side_effect=command), patch.object(deploy.time, 'sleep'):
                deploy.wait_platform('new-id', with_worker=False)
                self.assertFalse(any(deploy.PORTAL_CONTAINERS['portal-worker'] in call for call in calls))
                self.assertEqual([call[5:] for call in calls if 'check-readiness' in call], [
                    ('serve', '--require-signup'), ('gateway',),
                    ('serve', '--require-signup'), ('gateway',),
                ])

                calls.clear()
                (state / 'platform-pending.json').unlink()
                deploy.wait_platform('new-id', predecessor=True)
                self.assertEqual(sum(call == ('inspect', 'container', deploy.PORTAL_CONTAINERS['portal-worker'])
                                     for call in calls), 2)
                self.assertFalse(any('check-readiness' in call for call in calls))
                self.assertEqual([call[-1] for call in calls if call[0] == 'curl'], [
                    'http://172.18.0.42:8080' + path
                    for _ in range(2) for path in ('/readyz', *deploy.STATIC_PATHS)
                ])

    def test_lost_response_retry_rechecks_served_assets_without_redeploying(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            self.deploy(portal, state, through_main=True)
            paths = [state / 'platform-current.json', state / (self.sha + '-platform.json')]
            receipts = [path.read_bytes() for path in paths]
            containers = self.containers()
            labels = {'Config': {'Labels': {deploy.REVISION: self.sha}}}

            def inspect_platform(kind, name, deadline):
                return labels if kind == 'image' else containers(name)

            def command(args, **kwargs):
                if args[0] == 'curl':
                    return '404' if missing and args[-1].endswith('/static/thais/home.js') else '200'
                self.assertEqual(args[:2], ['docker', 'exec'])

            with patch.object(deploy, 'STATE', state), patch.object(deploy, 'inspect', side_effect=containers), \
                 patch.object(deploy, 'inspect_with_deadline', side_effect=inspect_platform), \
                 patch.object(deploy, 'run', side_effect=command), patch.object(deploy, 'reauthorize') as authorize:
                missing = False
                self.run_main()
                missing = True
                with self.assertRaisesRegex(ValueError, '/static/thais/home.js'):
                    self.run_main()
                self.assertEqual(authorize.call_count, 2)
            self.assertEqual([path.read_bytes() for path in paths], receipts)
            self.assertFalse((state / 'platform-pending.json').exists())

    def test_receipt_compares_every_portal_role_with_the_retained_image(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = Path(temporary)
            (state / 'platform-current.json').write_text(json.dumps({'sha': self.sha, 'phase': 'ready', 'platform_image': 'new-id'}))
            seen = []
            def container(name):
                seen.append(name)
                return {'Image': 'other-id' if 'gateway' in name else 'new-id'}
            with patch.object(deploy, 'STATE', state), patch.object(deploy, 'inspect', side_effect=container):
                with self.assertRaisesRegex(ValueError, 'runtime images'):
                    deploy.verify_current_release('platform', self.sha)
            self.assertIn('oteryn-portal-portal-gateway-1', seen)

    def test_portal_image_build_stage_has_the_standalone_build_inputs(self):
        checkout = Path(__file__).resolve().parents[2]
        def inputs(path):
            stage = (checkout / path).read_text().split(' AS build\n', 1)[1].split('\nFROM ', 1)[0]
            return [line for line in stage.splitlines() if line.startswith('COPY ')]
        standalone = inputs('portal-rs/Dockerfile')
        self.assertTrue(standalone)
        # A source file embedded at compile time must reach both build stages.
        self.assertEqual(inputs('deploy/oracle/portal.Dockerfile'), standalone)

    def test_portal_image_recipe_matches_the_live_runtime_and_its_inputs_exist(self):
        checkout = Path(__file__).resolve().parents[2]
        recipe = (checkout / 'deploy/oracle/portal.Dockerfile').read_text()
        context = checkout / 'portal-rs'
        for line in recipe.splitlines():
            if line.startswith('COPY ') and '--from=' not in line:
                for source in line.split()[1:-1]:
                    if not source.startswith('--'):
                        self.assertTrue((context / source).exists(), source)
        for expected in ('FROM ubuntu:26.04', 'useradd -r -u 10001 portal', 'WORKDIR /app',
                         'COPY --from=build /out/oteryn-portal /app/oteryn-portal', 'static /app/static',
                         'migrations /app/migrations', 'USER portal', 'EXPOSE 8080 8091',
                         'ENV OTERYN_ORACLE_DEPLOY_IMAGE=1',
                         'ENTRYPOINT ["/app/oteryn-portal"]',
                         'grep -aFq -- "$OTERYN_BUILD_COMMIT" /out/oteryn-portal'):
            self.assertIn(expected, recipe)
        builder = (checkout / 'portal-rs/Dockerfile').read_text().split(' AS build', 1)[0].rsplit('FROM ', 1)[1]
        self.assertIn('FROM ' + builder + ' AS build', recipe)
        ignored = (context / '.dockerignore').read_text().split()
        self.assertFalse({'static', 'migrations', 'bin', 'crates', 'templates'} & set(ignored))


class GameWorldBundleBuild(unittest.TestCase):
    def test_archive_index_includes_new_compiler_inputs(self):
        dockerfile = Path(__file__).with_name('game.Dockerfile').read_text()
        stage = dockerfile.split(' AS world-bundle-build\n', 1)[1].split('\nFROM ', 1)[0]
        recipe = stage.replace('\\\n', '').split('RUN ', 1)[1].split('&& cargo build', 1)[0]
        recipe = recipe.strip().removesuffix('&&')
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            # The old allowlist can be staged successfully, but omits compiler inputs.
            paths = ('content/world/index.json', 'content/houses/index.json',
                     'content/creatures/definitions/index.json', 'content/items/definitions/index.json',
                     'content/npcs/definitions/index.json', 'content/dialogues/definitions/index.json',
                     'content/services/index.json', 'tools/world-bundle-compiler/Cargo.toml',
                     'crates/world-bundle/Cargo.toml', 'Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml')
            layer = 'content/encounters/world-changes/layers.json'
            for name in (*paths, layer, '.gitignore'):
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(layer + '\n' if name == '.gitignore' else '{}\n')
            subprocess.run(['sh', '-ec', recipe], cwd=root, check=True, capture_output=True)
            tracked = subprocess.check_output(['git', 'ls-files'], cwd=root, text=True).splitlines()
            self.assertIn(layer, tracked)


class GameImageArtifact(unittest.TestCase):
    SHA = 'b' * 40
    TAG = 'oteryn-game:' + 'b' * 40 + '-arm64'

    def artifact_zip(self, directory, *, manifest=None, members=None):
        layout = Path(directory) / 'layout.tar'
        with tarfile.open(layout, 'w') as archive:
            data = json.dumps(manifest if manifest is not None else [{'RepoTags': [self.TAG], 'Layers': []}]).encode()
            info = tarfile.TarInfo('manifest.json')
            info.size = len(data)
            archive.addfile(info, io.BytesIO(data))
        buffer = io.BytesIO()
        with zipfile.ZipFile(buffer, 'w') as archive:
            for name in members or ['image.tar']:
                archive.write(layout, name)
        return buffer.getvalue()

    def metadata(self, payload, **changes):
        record = {'id': 7, 'name': 'oteryn-game-image-' + self.SHA, 'expired': False,
                  'digest': 'sha256:' + hashlib.sha256(payload).hexdigest(),
                  'workflow_run': {'id': 100, 'head_sha': self.SHA}}
        record.update(changes)
        return record

    def load(self, payload, metadata, image=None):
        image = image or {'RepoTags': [self.TAG], 'Architecture': 'arm64', 'Id': 'sha256:new',
                          'Config': {'Labels': {'org.opencontainers.image.revision': self.SHA}}}
        calls = []
        with tempfile.TemporaryDirectory() as temporary:
            state = Path(temporary)
            try:
                with patch.object(deploy, 'STATE', state), patch.object(deploy, 'api', return_value=metadata), \
                     patch.object(deploy, 'run', side_effect=lambda args, **kw: calls.append(args)), \
                     patch.object(deploy, 'inspect_image', return_value=image):
                    return deploy.load_image(self.SHA, 100, 7, io.BytesIO(payload)), calls
            finally:
                # No transferred bytes stay on the host, whatever the outcome.
                self.assertEqual(sorted(path.name for path in state.iterdir()), [])
                self.last_calls = calls

    def test_qualified_artifact_is_loaded_without_any_build(self):
        with tempfile.TemporaryDirectory() as temporary:
            payload = self.artifact_zip(temporary)
        (image, info), calls = self.load(payload, self.metadata(payload))
        self.assertEqual(image, self.TAG)
        self.assertEqual(info['Id'], 'sha256:new')
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][:3], ['docker', 'load', '--input'])
        self.assertFalse(any('build' in args for args in calls))

    def refused(self, payload, metadata, pattern, image=None):
        with self.assertRaisesRegex(ValueError, pattern):
            self.load(payload, metadata, image)
        return self.last_calls

    def test_digest_mismatch_is_refused_before_docker(self):
        with tempfile.TemporaryDirectory() as temporary:
            payload = self.artifact_zip(temporary)
        calls = self.refused(payload, self.metadata(payload, digest='sha256:' + '0' * 64), 'qualified run upload')
        self.assertEqual(calls, [])

    def test_artifact_of_another_run_or_commit_is_refused(self):
        with tempfile.TemporaryDirectory() as temporary:
            payload = self.artifact_zip(temporary)
        for workflow in ({'id': 101, 'head_sha': self.SHA}, {'id': 100, 'head_sha': 'c' * 40}, {}):
            with self.subTest(workflow=workflow):
                self.assertEqual(self.refused(payload, self.metadata(payload, workflow_run=workflow), 'qualified run upload'), [])

    def test_expired_misnamed_or_other_artifact_is_refused(self):
        with tempfile.TemporaryDirectory() as temporary:
            payload = self.artifact_zip(temporary)
        for change in ({'expired': True}, {'name': 'oteryn-game-image-' + 'c' * 40}, {'id': 8}):
            with self.subTest(change=change):
                self.assertEqual(self.refused(payload, self.metadata(payload, **change), 'qualified run upload'), [])

    def test_oversized_stream_is_refused_and_removed(self):
        payload = b'x' * 64
        with patch.object(deploy, 'IMAGE_ZIP_LIMIT', 63), patch.object(deploy, 'CHUNK', 16):
            self.assertEqual(self.refused(payload, self.metadata(payload), 'size limit'), [])

    def test_unpacked_size_is_bounded(self):
        with tempfile.TemporaryDirectory() as temporary:
            payload = self.artifact_zip(temporary)
        with patch.object(deploy, 'IMAGE_TAR_LIMIT', 100):
            self.assertEqual(self.refused(payload, self.metadata(payload), 'image.tar|size limit'), [])

    def test_archive_must_hold_only_image_tar(self):
        with tempfile.TemporaryDirectory() as temporary:
            for members in (['other.tar'], ['image.tar', 'extra.tar']):
                with self.subTest(members=members):
                    payload = self.artifact_zip(temporary, members=members)
                    self.assertEqual(self.refused(payload, self.metadata(payload), 'only image.tar'), [])

    def test_foreign_or_extra_tags_never_reach_docker_load(self):
        with tempfile.TemporaryDirectory() as temporary:
            for manifest in ([{'RepoTags': ['oteryn-portal:x-arm64']}],
                             [{'RepoTags': [self.TAG, 'postgres:18.6-bookworm']}],
                             [{'RepoTags': [self.TAG]}, {'RepoTags': ['oteryn-portal:x-arm64']}], {}):
                with self.subTest(manifest=manifest):
                    payload = self.artifact_zip(temporary, manifest=manifest)
                    self.assertEqual(self.refused(payload, self.metadata(payload), 'qualified tag'), [])

    def test_wrong_architecture_or_revision_is_refused_after_load(self):
        with tempfile.TemporaryDirectory() as temporary:
            payload = self.artifact_zip(temporary)
        good = {'RepoTags': [self.TAG], 'Architecture': 'arm64', 'Id': 'sha256:new',
                'Config': {'Labels': {'org.opencontainers.image.revision': self.SHA}}}
        for image in (dict(good, Architecture='amd64'),
                      dict(good, Config={'Labels': {'org.opencontainers.image.revision': 'c' * 40}}),
                      dict(good, Config={'Labels': None}),
                      dict(good, RepoTags=['oteryn-game:other-arm64'])):
            with self.subTest(image=image):
                self.refused(payload, self.metadata(payload), 'provenance', image)

    def test_forced_command_streams_stdin_into_the_game_release(self):
        sha = 'a' * 40
        with tempfile.TemporaryDirectory() as temporary:
            state = Path(temporary)
            with patch.object(deploy, 'STATE', state), patch.object(deploy.os, 'geteuid', return_value=0), \
                 patch.dict(os.environ, {'SSH_ORIGINAL_COMMAND': 'deploy-image ' + sha + ' 100 1 7'}), \
                 patch.object(deploy.sys, 'argv', ['actions-deploy.py', 'game']), \
                 patch.object(deploy, 'reauthorize'), patch.object(deploy, 'source') as source, \
                 patch.object(deploy, 'game_deploy', side_effect=ValueError('stop')) as release:
                with self.assertRaisesRegex(ValueError, 'stop'):
                    deploy.main()
            source.assert_not_called()
            release.assert_called_once_with(sha, 100, 1, 7, deploy.sys.stdin.buffer)

    def test_game_reauthorizes_after_migration_before_swap_and_start(self):
        for superseded in (False, True):
            with self.subTest(superseded=superseded):
                self.check_game_cutover(superseded=superseded, capacity=8)

    def test_game_checks_future_api_capacity_before_stopping(self):
        self.check_game_cutover(superseded=False, capacity=7)

    def check_game_cutover(self, *, superseded, capacity):
        sha = 'a' * 40
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            state = root / 'state/actions'
            controller = root / 'state/game-controller'
            controller.mkdir(parents=True)
            current = controller / 'current.json'
            current.write_text('{"phase":"ready","cycle":"old"}')
            compose = root / 'game-runtime.compose.yml'
            original = '  game:\n    image: oteryn-game:old\n  ops:\n    image: oteryn-game:old\n'
            compose.write_text(original)
            pending = state / 'game-pending.json'
            receipt = state / (sha + '-game.json')
            loaded = ('oteryn-game:' + sha + '-arm64', {'Id': 'new-id'})
            running = True
            migrated = False
            cycle = 'old'
            calls = []

            def command(args, **kwargs):
                nonlocal running, migrated, cycle
                calls.append(args)
                if args[-1] == 'https://api.github.com/rate_limit':
                    return json.dumps({'resources': {'core': {'remaining': capacity}}})
                if args[:2] == ['systemctl', 'show']:
                    return 'active\n' if running else 'inactive\n'
                if args[:2] == ['docker', 'inspect']:
                    return json.dumps([container(args[-1])])
                if args == ['systemctl', 'stop', 'oteryn-game.service']:
                    running = False
                if args[-1] == 'migrate':
                    self.assertFalse(running)
                    migrated = True
                if args == ['systemctl', 'start', 'oteryn-game.service']:
                    running, cycle = True, 'new'
                    current.write_text('{"phase":"ready","cycle":"new"}')

            def container(name):
                return {'State': {'Running': running}, 'Image': cycle + '-id',
                        'Config': {'Labels': {'io.oteryn.launch-cycle': cycle}}}

            def api(path, **kwargs):
                return github_evidence('game', sha, path, main_sha='b' * 40 if superseded and migrated else sha)

            with patch.object(deploy, 'ROOT', root), patch.object(deploy, 'STATE', state), \
                 patch.object(deploy.os, 'geteuid', return_value=0), \
                 patch.object(deploy.sys, 'argv', ['actions-deploy.py', 'game']), \
                 patch.dict(os.environ, {'SSH_ORIGINAL_COMMAND': f'deploy-image {sha} 100 1 7'}), \
                 patch.object(deploy, 'load_image', return_value=loaded), \
                 patch.object(deploy, 'inspect', side_effect=container), \
                 patch.object(deploy, 'api', side_effect=api), patch.object(deploy, 'run', side_effect=command):
                if superseded:
                    with self.assertRaisesRegex(ValueError, 'current protected main'):
                        deploy.main()
                    self.assertTrue(migrated)
                    self.assertFalse(running)
                    self.assertEqual(json.loads(pending.read_text())['phase'], 'schema_known')
                    with self.assertRaisesRegex(ValueError, 'explicit reconciliation'):
                        deploy.main()
                    self.assertEqual(compose.read_text(), original)
                    self.assertFalse(receipt.exists())
                elif capacity < 8:
                    with self.assertRaisesRegex(ValueError, 'insufficient GitHub API quota'):
                        deploy.main()
                    self.assertTrue(running)
                    self.assertFalse(migrated)
                    self.assertFalse(pending.exists())
                    self.assertEqual(compose.read_text(), original)
                    self.assertFalse(receipt.exists())
                else:
                    deploy.main()
                    self.assertEqual(compose.read_text(), original.replace('oteryn-game:old', loaded[0]))
                    self.assertFalse(pending.exists())
                    self.assertTrue(json.loads(receipt.read_text())['ready'])
                    self.assertEqual(json.loads((state / 'game-current.json').read_text())['image'], 'new-id')
                self.assertEqual(sum(call == ['systemctl', 'start', 'oteryn-game.service'] for call in calls),
                                 int(not superseded and capacity >= 8))


class PortalImageArtifact(unittest.TestCase):
    SHA = 'fedcba98' + 'b' * 32
    TAG = 'oteryn-portal:fedcba98-arm64'
    PRODUCER = 90
    ARTIFACT = deploy.REPOS['platform'] + '/actions/artifacts/7'
    RUN = deploy.REPOS['platform'] + '/actions/runs/90'
    RUN_JOBS = RUN + '/jobs?per_page=100'
    DEPLOY_JOBS = deploy.REPOS['platform'] + '/actions/runs/100/attempts/2/jobs'

    def payload(self, *, tags=None, member='image.tar'):
        with tempfile.TemporaryDirectory() as temporary:
            layout = Path(temporary) / 'layout.tar'
            with tarfile.open(layout, 'w') as archive:
                data = json.dumps([{'RepoTags': tags or [self.TAG], 'Layers': []}]).encode()
                info = tarfile.TarInfo('manifest.json')
                info.size = len(data)
                archive.addfile(info, io.BytesIO(data))
            buffer = io.BytesIO()
            with zipfile.ZipFile(buffer, 'w') as archive:
                archive.write(layout, member)
            return buffer.getvalue()

    def evidence(self, payload):
        repository = {'full_name': 'Oteryn/Oteryn-Platform'}
        return {
            self.ARTIFACT: {'id': 7, 'name': 'oracle-portal-image', 'expired': False,
                            'digest': 'sha256:' + hashlib.sha256(payload).hexdigest(),
                            'workflow_run': {'id': self.PRODUCER, 'head_sha': self.SHA}},
            self.RUN: {'id': self.PRODUCER, 'head_sha': self.SHA, 'head_branch': 'main', 'event': 'push',
                       'path': '.github/workflows/container-supply-chain.yml', 'status': 'completed',
                       'conclusion': 'success', 'repository': repository, 'head_repository': repository},
            self.RUN_JOBS: {'jobs': [{'name': name, 'conclusion': 'success'} for name in (
                'mutable-base', 'build-deployed (oracle-portal)', 'scan (oracle-portal)', 'provenance')]},
            self.DEPLOY_JOBS: {'jobs': [{'name': 'verify_image', 'conclusion': 'success'},
                                        {'name': 'operate', 'conclusion': None}]},
        }

    def load(self, payload, evidence):
        self.calls = []
        with tempfile.TemporaryDirectory() as temporary:
            state = Path(temporary)
            for suffix in ('zip', 'tar'):
                (state / f'{self.SHA}-portal-image.{suffix}').write_text('aborted transfer')
            try:
                with patch.object(deploy, 'STATE', state), patch.object(deploy, 'api', side_effect=lambda path: evidence[path]), \
                     patch.object(deploy, 'run', side_effect=lambda args, **kw: self.calls.append(args)):
                    deploy.load_portal_image(self.SHA, 100, 2, 7, io.BytesIO(payload))
            finally:
                # No transferred bytes stay on the host, whatever the outcome.
                self.assertEqual(list(state.iterdir()), [])

    def refused(self, payload, evidence, pattern):
        with self.assertRaisesRegex(ValueError, pattern):
            self.load(payload, evidence)
        self.assertEqual(self.calls, [])

    def test_attested_main_image_is_loaded_without_any_build(self):
        payload = self.payload()
        for event in ('push', 'workflow_dispatch'):
            evidence = self.evidence(payload)
            evidence[self.RUN]['event'] = event
            self.load(payload, evidence)
            self.assertEqual([args[:3] for args in self.calls], [['docker', 'load', '--input']])

    def test_every_origin_fact_is_required_before_docker(self):
        payload = self.payload()
        for path, change, pattern in (
            (self.ARTIFACT, {'id': 8}, 'CI upload'),
            (self.ARTIFACT, {'name': 'oracle-staging-image'}, 'CI upload'),
            (self.ARTIFACT, {'expired': True}, 'CI upload'),
            (self.ARTIFACT, {'digest': 'sha256:' + '0' * 64}, 'CI upload'),
            (self.ARTIFACT, {'digest': None}, 'CI upload'),
            (self.ARTIFACT, {'workflow_run': None}, 'CI upload'),
            (self.ARTIFACT, {'workflow_run': {'id': self.PRODUCER, 'head_sha': 'c' * 40}}, 'CI upload'),
            (self.RUN, {'id': 91}, 'supply-chain run'),
            (self.RUN, {'head_sha': 'c' * 40}, 'supply-chain run'),
            (self.RUN, {'head_branch': 'other'}, 'supply-chain run'),
            (self.RUN, {'event': 'pull_request'}, 'supply-chain run'),
            (self.RUN, {'event': 'schedule'}, 'supply-chain run'),
            (self.RUN, {'path': '.github/workflows/other.yml'}, 'supply-chain run'),
            (self.RUN, {'status': 'in_progress', 'conclusion': None}, 'supply-chain run'),
            (self.RUN, {'conclusion': 'failure'}, 'supply-chain run'),
            (self.RUN, {'head_repository': {'full_name': 'other/repo'}}, 'supply-chain run'),
            (self.RUN, {'repository': {'full_name': 'other/repo'}}, 'supply-chain run'),
        ):
            with self.subTest(change=change):
                evidence = self.evidence(payload)
                evidence[path].update(change)
                self.refused(payload, evidence, pattern)

    def test_build_scan_attestation_and_its_verification_must_have_succeeded(self):
        payload = self.payload()
        for path, name, pattern in (
            (self.RUN_JOBS, 'build-deployed (oracle-portal)', 'scanned and attested'),
            (self.RUN_JOBS, 'scan (oracle-portal)', 'scanned and attested'),
            (self.RUN_JOBS, 'provenance', 'scanned and attested'),
            (self.DEPLOY_JOBS, 'verify_image', 'has not been verified'),
        ):
            for conclusion in ('failure', 'skipped', None, 'absent'):
                with self.subTest(name=name, conclusion=conclusion):
                    evidence = self.evidence(payload)
                    jobs = evidence[path]['jobs']
                    job = next(job for job in jobs if job['name'] == name)
                    if conclusion == 'absent':
                        jobs.remove(job)
                    else:
                        job['conclusion'] = conclusion
                    self.refused(payload, evidence, pattern)

    def test_foreign_tags_members_and_oversized_streams_never_reach_docker(self):
        for change, pattern in (({'tags': ['postgres:18.6-bookworm']}, 'qualified tag'),
                                ({'tags': [self.TAG, 'oteryn-game:x-arm64']}, 'qualified tag'),
                                ({'member': 'oracle-portal.tar'}, 'only image.tar')):
            with self.subTest(change=change):
                payload = self.payload(**change)
                self.refused(payload, self.evidence(payload), pattern)
        payload = self.payload()
        with patch.object(deploy, 'IMAGE_ZIP_LIMIT', len(payload) - 1):
            self.refused(payload, self.evidence(payload), 'size limit')

    def test_forced_command_streams_stdin_into_the_portal_release(self):
        with tempfile.TemporaryDirectory() as temporary:
            with patch.object(deploy, 'STATE', Path(temporary)), patch.object(deploy.os, 'geteuid', return_value=0), \
                 patch.dict(os.environ, {'SSH_ORIGINAL_COMMAND': 'deploy-image ' + self.SHA + ' 100 2 7'}), \
                 patch.object(deploy.sys, 'argv', ['actions-deploy.py', 'platform']), \
                 patch.object(deploy, 'reauthorize'), patch.object(deploy, 'qualify'), \
                 patch.object(deploy, 'source', return_value=Path('/archive')), \
                 patch.object(deploy, 'platform_deploy') as release:
                deploy.main()
            release.assert_called_once_with(Path('/archive'), self.SHA, 100, 2, 7, deploy.sys.stdin.buffer)

    def test_host_and_workflows_name_the_same_jobs_artifact_and_tag(self):
        root = Path(__file__).resolve().parents[2]
        producer = (root / deploy.SUPPLY_CHAIN_WORKFLOW).read_text()
        self.assertIn('name: build-deployed (${{ matrix.image }})', producer)
        self.assertIn('name: scan (${{ matrix.image }})', producer)
        self.assertIn('\n  provenance:\n', producer)
        self.assertIn('name: ${{ matrix.image }}-image', producer)
        self.assertIn('--output "$RUNNER_TEMP/image.tar" "$tag"', producer)
        self.assertIn('tag="oteryn-portal:${GITHUB_SHA::8}-arm64"', producer)
        self.assertEqual(deploy.portal_image(self.SHA), self.TAG)
        consumer = (root / '.github/workflows/oracle-operations.yml').read_text()
        self.assertIn('\n  verify_image:\n', consumer)
        self.assertIn('/workflows/' + Path(deploy.SUPPLY_CHAIN_WORKFLOW).name + '/runs?', consumer)
        self.assertIn('artifacts?name=' + deploy.PORTAL_IMAGE_ARTIFACT + '&', consumer)


class GamePreparedRelease(unittest.TestCase):
    SHA = 'b' * 40
    TAG = 'oteryn-game:' + SHA + '-arm64'
    CONTAINER = 'oteryn-oracle-runtime-game-1'
    UNIT = 'oteryn-game.service'

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.state = self.root / 'state/actions'
        self.state.mkdir(parents=True)
        self.pending = self.state / 'game-pending.json'
        self.controller = self.root / 'state/game-controller/current.json'
        self.controller.parent.mkdir()
        self.controller.write_text('{"cycle":"original","phase":"ready"}')
        self.compose = self.root / 'game-runtime.compose.yml'
        self.before = 'services:\n  game:\n    image: oteryn-game:before\n  ops:\n    image: oteryn-game:before\n'
        self.compose.write_text(self.before)
        self.running = True
        self.clock = 0
        self.events = []
        self.image = 'sha256:qualified'
        self.stop_inspections = []
        self.start_inspections = []
        self.start_timeouts = []
        self.lose_stop_reply = False
        self.lose_start_reply = False
        self.stop_effective = True
        self.authorized = True

    def qualify(self, component, sha, run_id, attempt, **_):
        self.assertEqual((component, sha, run_id, attempt), ('game', self.SHA, 100, 1))
        if not self.authorized:
            raise ValueError('workflow authorization expired')

    def docker(self, args, **kwargs):
        if args[-1] == 'https://api.github.com/rate_limit':
            return json.dumps({'resources': {'core': {'remaining': 60}}})
        if args[0] == 'systemctl':
            if args[1] == 'stop':
                self.events.append('stop')
                if self.stop_effective:
                    self.running = False
                if self.lose_stop_reply:
                    raise subprocess.TimeoutExpired(args, 1)
            elif args[1] == 'show':
                return 'active\n' if self.running else 'inactive\n'
            elif args[-1] == 'oteryn-game-backup.service':
                self.assertTrue(self.running)
                self.events.append('backup')
            elif args[1:] == ['start', self.UNIT]:
                self.events.append('start')
                self.assertEqual(json.loads(self.pending.read_text())['phase'], 'launching')
                self.assertEqual(self.compose.read_text().count(self.TAG), 2)
                self.controller.write_text('{"cycle":"replacement","phase":"ready"}')
                self.running = True
                if self.lose_start_reply:
                    raise subprocess.TimeoutExpired(args, 1)
            else:
                self.assertEqual(args[1:], ['is-active', '--quiet', self.UNIT])
                if not self.running:
                    raise subprocess.CalledProcessError(3, args)
            return None
        if args[1] == 'inspect':
            if not self.running:
                self.events.append('observe-stopped')
                if self.stop_inspections:
                    raise self.stop_inspections.pop(0)
            cycle = json.loads(self.controller.read_text())['cycle']
            if cycle == 'replacement' and self.start_inspections:
                self.start_timeouts.append(kwargs.get('timeout'))
                response = self.start_inspections.pop(0)
                if isinstance(response, Exception):
                    raise response
                return response
            return json.dumps([{
                'Image': self.image if cycle == 'replacement' else 'old',
                'State': {'Running': self.running or args[-1] != self.CONTAINER,
                          'Health': {'Status': 'healthy'}},
                'Config': {'Labels': {'io.oteryn.launch-cycle': cycle}},
            }])
        if args[-1] == 'migrate':
            self.events.append('migrate')
            self.assertFalse(self.running)
            self.assertEqual(json.loads(self.pending.read_text())['phase'], 'schema_unknown')
        elif args[-1].startswith('GRANT '):
            self.events.append('grant')
        elif args[-1].startswith('REVOKE '):
            self.events.append('revoke')
        else:
            self.fail(f'unexpected command {args}')

    def release(self, sha=None):
        def sleep(seconds):
            self.clock += seconds

        with patch.multiple(deploy, ROOT=self.root, STATE=self.state, RELEASE_TIMEOUT=2), \
             patch.object(deploy.os, 'geteuid', return_value=0), \
             patch.dict(os.environ, {'SSH_ORIGINAL_COMMAND': 'deploy-image ' + (sha or self.SHA) + ' 100 1 7'}), \
             patch.object(deploy.sys, 'argv', ['actions-deploy.py', 'game']), \
             patch.object(deploy.time, 'monotonic', side_effect=lambda: self.clock), \
             patch.object(deploy.time, 'sleep', side_effect=sleep), \
             patch.object(deploy, 'reauthorize', side_effect=self.qualify), \
             patch.object(deploy, 'run', side_effect=self.docker), \
             patch.object(deploy, 'load_image', return_value=(self.TAG, {'Id': self.image})):
            deploy.main()

    def assert_released(self):
        self.assertFalse(self.pending.exists())
        current = json.loads((self.state / 'game-current.json').read_text())
        receipt = json.loads((self.state / (self.SHA + '-game.json')).read_text())
        self.assertEqual((current['phase'], current['image'], current['previous_cycle']),
                         ('ready', self.image, 'original'))
        self.assertEqual(receipt, {'component': 'game', 'sha': self.SHA, 'ready': True})
        self.assertEqual((self.state / (self.SHA + '-game.compose.before')).read_text(), self.before)

    def test_post_stop_inspection_retries_before_migration_and_receipt_replays(self):
        self.stop_inspections.append(subprocess.TimeoutExpired('docker', 1))
        self.release()
        self.assert_released()
        self.assertEqual(self.events, ['backup', 'stop', 'observe-stopped', 'observe-stopped',
                                       'grant', 'migrate', 'revoke', 'start'])
        self.release()
        self.assert_released()
        self.assertEqual(self.events.count('migrate'), 1)

    def test_post_stop_retry_resumes_legacy_prepared_journal(self):
        # Previous supervisor was stopped by the old wrapper and the old
        # wrapper died before it could snapshot Compose or run any migration.
        self.running = False
        self.pending.write_text(json.dumps({
            'component': 'game', 'sha': self.SHA, 'phase': 'prepared',
            'image': self.image, 'previous_cycle': 'original',
        }))
        self.release()
        self.assert_released()
        self.assertNotIn('backup', self.events)
        self.assertEqual(self.events.count('migrate'), 1)

    def test_unconfirmed_stop_retains_prepared_without_migration_then_resumes(self):
        self.stop_inspections.extend([subprocess.TimeoutExpired('docker', 1)] * 2)
        with self.assertRaises(ValueError):
            self.release()
        self.assertFalse(self.running)
        self.assertEqual(json.loads(self.pending.read_text())['phase'], 'prepared')
        self.assertEqual(self.compose.read_text(), self.before)
        self.assertNotIn('grant', self.events)
        self.release()
        self.assert_released()
        self.assertEqual(self.events.count('backup'), 1)
        self.assertEqual(self.events.count('migrate'), 1)

    def test_prepared_retry_discards_uncommitted_atomic_writes(self):
        self.stop_inspections.extend([subprocess.TimeoutExpired('docker', 1)] * 2)
        with self.assertRaises(ValueError):
            self.release()
        for name in ('game-pending.json', self.SHA + '-game-migrate.json',
                     self.SHA + '-game.compose.before'):
            (self.state / (name + '.actions-next')).write_text('interrupted-write')
        self.release()
        self.assert_released()
        self.assertEqual(list(self.state.glob('*.actions-next')), [])

    def test_lost_systemd_stop_and_start_replies_use_observed_state(self):
        self.lose_stop_reply = self.lose_start_reply = True
        self.release()
        self.assert_released()
        self.assertEqual(self.events.count('stop'), 1)
        self.assertEqual(self.events.count('start'), 1)

    def test_deploy_readiness_retries_unavailable_and_malformed_inspections(self):
        self.start_inspections.extend([OSError('Docker unavailable'), '[]'])
        self.release()
        self.assert_released()
        self.assertEqual(self.start_inspections, [])
        self.assertTrue(all(0 < timeout <= 4 for timeout in self.start_timeouts))
        self.assertEqual(self.events.count('start'), 1)

    def test_prepared_retry_requires_same_release_workflow_image_and_predecessor(self):
        record = {'component': 'game', 'sha': self.SHA, 'phase': 'prepared',
                  'image': self.image, 'previous_cycle': 'original'}
        self.pending.write_text(json.dumps(record))
        for label, changes in [('sha', {'sha': 'a' * 40}), ('phase', {'phase': 'schema_unknown'}),
                               ('image', {'image': 'wrong'}), ('cycle', {'previous_cycle': 'wrong'})]:
            with self.subTest(label=label):
                pending = dict(record, **changes)
                self.pending.write_text(json.dumps(pending))
                with self.assertRaises(ValueError):
                    self.release()
                self.assertEqual(json.loads(self.pending.read_text()), pending)
        self.pending.write_text(json.dumps(record))
        self.authorized = False
        with self.assertRaisesRegex(ValueError, 'workflow authorization expired'):
            self.release()
        self.assertEqual(json.loads(self.pending.read_text()), record)
        self.assertEqual(self.events, [])

    def test_live_predecessor_never_grants_migration_privileges(self):
        self.stop_effective = False
        with self.assertRaisesRegex(ValueError, 'migration refused'):
            self.release()
        self.assertTrue(self.running)
        self.assertEqual(self.events, ['backup', 'stop'])
        self.assertEqual(json.loads(self.pending.read_text())['phase'], 'prepared')


class GameBranchUnchanged(unittest.TestCase):
    # Source hashes of the shared and Game functions as reviewed; the same file
    # serves the Game forced command, so a Platform change must not move these.
    # main also dispatches the Platform-only display-name resume path.
    REVIEWED = {
        'parse': 'eafbdbc1fd8535608a441db972b0ca55fc2e44797ea11e699ef0e1fde178c217',
        'run': 'b4446e5599544fc74c497bdd5c224355cf8285cbf143452bc5bebbf5a69bc37b',
        'github_json': '7d50bd55bce56de2b651481b69436d84bc3ef9c95a1676a6e037f2f0a1545650',
        'require_api_capacity': 'ea7b11be3430b2b0be1f9b699cc348da57eb44466e0a86b0d98777609d6f89a2',
        'qualify_gate': '11b9a4249477256f9db6c4a9de6794c67de6daa874582c6e0ef8e436463465d4',
        'qualify_main': '588b27ff2675dda2109cf288122e352353974f689833491fea699b1919c72618',
        'api': 'bd82e2d7523900967ea327b16aa7fadd82e043b21eec1e409ed9031913a1bf12',
        'qualify': '81e600c03ac422e0badddc85443a818146f48e65a14f46ff9d52293f5149cac4',
        'qualify_workflow': 'd99409c7a582ec4683bd4869c860ade670b488290cc4a285f9d15cff53577912',
        'source': 'e28e7a4f34b60934374bedb7f7bafd15702c0ed54c9483e75e595b421fe034f4',
        'atomic': 'cdf0f2b78cf04ddc69be17720336b5cd981c6fad2dd3027bf8f804143c149c66',
        'durable_replace': '15c1765449691b7ddda7785ef564d3e49325193e8caa27342751609bd0c47eef',
        'reauthorize': '9fa833631a75bdffec43b3b8345f9f061e1a082d8a486e751fd83158f3df7f8a',
        'journal': '52217f6588382fc23ac58265c01109010994c50b91ee3b7555363d32da229230',
        'inspect': '7818ca397395df4b461b4dfbb7bf67c81fb2bbf3a26d80c53ac354dac839b333',
        'inspect_image': '31e6f71d5f300b649cd367c59baefd1e8186ed83a71f8cf44fff2f79fc155092',
        'game_deploy': 'f8721c40bc2faaf19ab2c73ee0c51884fe2b8c1082cdc9ff4a1d613bac15f731',
        'game_migrate': '8ac786c94a220476970ef8d8821302627ab4c352e9e4aa020cce0606cba02aad',
        'game_schema_create': '462dcb635c8990cdcd5e5dd66c2057dbb3a9c66e40c2a669dc8f57e2f1a3d7c5',
        'exclusive': '6b2297f3da4e29fe857530f7fac93c030713acac64af2df81cfc724f5146e5ef',
        'receive_artifact': '041463e1f1e59d9411472ccbf4f404335c87adb33d1ee372c8de6e3bb6a4d112',
        'unpack_image': 'f6bb96fea3a0d6cfdebf78ba98614a0d7f2dec9908f216ba79c468e0185116b7',
        'load_image': '1d5a8dfa54f6706ebcbc4ff1e3cc97cdc7adcdb584754b97b89aa7b8e3d565e3',
        'main': 'e73fc4741820954663448c3e9f3f167cea7beac01de601730113231c36661e2b',
    }

    def test_shared_and_game_functions_are_unchanged(self):
        for name, digest in self.REVIEWED.items():
            with self.subTest(name=name):
                source = inspect.getsource(getattr(deploy, name))
                self.assertEqual(hashlib.sha256(source.encode()).hexdigest(), digest)

    def test_game_status_never_reaches_the_portal(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / 'state/game-controller').mkdir(parents=True)
            (root / 'state/game-controller/current.json').write_text('{"phase":"ready","cycle":"c1"}')
            seen = []
            def container(name):
                seen.append(name)
                return {'State': {'Running': True}, 'Config': {'Labels': {'io.oteryn.launch-cycle': 'c1'}}}
            with patch.object(deploy, 'ROOT', root), patch.object(deploy, 'STATE', root), patch.object(deploy, 'run') as command, \
                 patch.object(deploy, 'inspect', side_effect=container):
                deploy.status('game')
            self.assertEqual(seen, ['oteryn-oracle-runtime-game-1', 'oteryn-oracle-game-postgres-1'])
            command.assert_called_once_with(['systemctl', 'is-active', '--quiet', 'oteryn-game.service'])


if __name__ == '__main__':
    unittest.main()
