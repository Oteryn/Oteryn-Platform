import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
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
                                   # Game is never built on the host; only an image artifact is accepted.
                                   ('game', 'deploy ' + 'a' * 40 + ' 100 1'),
                                   ('game', 'deploy-image ' + 'a' * 40 + ' 100 1'),
                                   ('game', 'deploy-image ' + 'a' * 40 + ' 100 1 0'),
                                   ('platform', 'deploy-image ' + 'a' * 40 + ' 100 1 7'),
                                   ('platform', 'deploy ../../main'), ('game', 'deploy ' + 'A' * 40)]:
            with self.subTest(component=component, command=command), self.assertRaises(ValueError):
                deploy.parse(component, command)

    def test_platform_deploy_accepts_the_current_workflow_command(self):
        sha = 'a' * 40
        workflow = Path(__file__).resolve().parents[2] / '.github/workflows/oracle-operations.yml'
        self.assertIn('command="deploy-signup-legal-v1 $SOURCE_SHA $GITHUB_RUN_ID $GITHUB_RUN_ATTEMPT"', workflow.read_text())
        for verb in ('deploy-signup-legal-v1', 'deploy'):
            command = f'{verb} {sha} 100 1'
            self.assertEqual(deploy.parse('platform', command), ('deploy', sha, 100, 1, None))
            with self.assertRaises(ValueError):
                deploy.parse('game', command)
        self.assertEqual(deploy.parse('platform', 'status'), ('status', None, None, None, None))
        for command in (f'deploy-signup-legal-v2 {sha} 100 1',
                        f'deploy-signup-legal-v1 {sha} 0 1',
                        f'deploy-signup-legal-v1 {sha} 100 1 extra'):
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
               fail_backup=False, fail_restore=False, fail_activation=False, leftover='', through_main=False):
        calls = []
        running = True
        compose = ['docker', 'compose', '-p', 'oteryn-portal', '-f', str(portal / 'compose.yml')]

        def command(args, **kwargs):
            nonlocal running
            calls.append((args, kwargs))
            if args[:len(compose)] == compose:
                if 'stop' in args:
                    running = False
                if 'up' in args:
                    running = True
            if fail and args[-len(fail):] == fail:
                raise subprocess.CalledProcessError(1, args)
            if kwargs.get('output'):
                return ''

        def container(name):
            return {'Image': 'old-id', 'State': {'Running': running},
                    'HostConfig': {'RestartPolicy': {'Name': 'unless-stopped'}}}

        def backup(path, publish):
            calls.append((['backup'], {}))
            self.assertFalse(running, 'physical backup started with writers running')
            if fail_backup:
                raise ValueError('backup failed')

        def restore(path, run, inspect):
            calls.append((['restore', path.name], {}))
            self.assertFalse(running, 'database restore started with writers running')
            if fail_restore:
                raise ValueError('restore failed')

        def edge(run, enabled):
            calls.append((['edge', enabled], {}))
            if not enabled and fail_activation:
                raise ValueError('edge activation failed')

        image = {'Architecture': 'arm64', 'Id': 'new-id',
                 'Config': {'Labels': {'org.opencontainers.image.revision': self.sha}}}
        database = Mock(container='postgres-id')
        database.backup.side_effect = backup
        database.restore.side_effect = restore
        with patch.object(deploy, 'PORTAL', portal), patch.object(deploy, 'STATE', state), \
             patch.object(deploy, 'run', side_effect=command), \
             patch.object(deploy, 'inspect', side_effect=container), \
             patch.object(deploy, 'inspect_with_deadline', side_effect=lambda kind, name, deadline: container(name)), \
             patch.object(deploy, 'inspect_image', side_effect=lambda tag: image if tag == deploy.portal_image(self.sha)
                          else {'Id': 'old-id'}), \
             patch.object(deploy, 'portal_ready', side_effect=probe or (lambda: calls.append((['probe'], {})))), \
             patch.object(deploy, 'contract', return_value='portal-rs-1'), \
             patch.object(deploy.maintenance, 'PostgresRestorePoint', return_value=database), \
             patch.object(deploy.maintenance, 'edge_preflight'), \
             patch.object(deploy.maintenance, 'edge_maintenance', side_effect=edge), \
             patch.object(deploy.maintenance, 'await_window'), \
             patch.object(deploy.maintenance, 'window_open', return_value=True), \
             patch.object(deploy, 'migration_container', wraps=deploy.migration_container,
                          side_effect=['', leftover] if leftover else None), \
             patch.object(deploy, 'reauthorize', side_effect=reauthorize), \
             patch.object(deploy, 'wait_platform', side_effect=ready or (
                 lambda image_id, **kwargs: calls.append((['ready', image_id], kwargs)))):
            try:
                if through_main:
                    self.run_main()
                else:
                    deploy.platform_deploy(Path('/archive'), self.sha, 100, 1)
            except BaseException as error:
                error.calls = calls
                raise
        return calls, compose

    def run_main(self):
        with patch.object(deploy.os, 'geteuid', return_value=0), \
             patch.dict(os.environ, {'SSH_ORIGINAL_COMMAND': f'deploy {self.sha} 100 1'}), \
             patch.object(deploy.sys, 'argv', ['actions-deploy.py', 'platform']), \
             patch.object(deploy, 'qualify'), \
             patch.object(deploy, 'source', return_value=Path('/archive')):
            deploy.main()

    def migrate(self, compose):
        return compose + ['run', '--rm', '-T', '--no-deps', '--name', deploy.PORTAL_MIGRATION, 'portal', 'migrate']

    def up(self, compose, *roles):
        return compose + ['up', '-d', '--no-deps', '--no-build', '--pull', 'never', *roles]

    def test_release_rewrites_both_image_lines_then_migrates_and_starts_the_roles(self):
        with tempfile.TemporaryDirectory() as temporary:
            portal, state = self.host(temporary)
            calls, compose = self.deploy(portal, state)
            argv = [args for args, _ in calls]
            build, build_kwargs = calls[0]
            self.assertEqual(build, ['docker', 'build', '--label', 'org.opencontainers.image.revision=' + self.sha,
                                     '--build-arg', 'OTERYN_BUILD_COMMIT=' + self.sha,
                                     '-f', 'deploy/oracle/portal.Dockerfile', '-t', 'oteryn-portal:fedcba98-arm64', 'portal-rs'])
            self.assertEqual(build_kwargs, {'cwd': Path('/archive'), 'timeout': 7200})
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
                 patch.object(deploy.maintenance, 'PostgresRestorePoint') as backup, patch.object(deploy, 'reauthorize'):
                with self.assertRaisesRegex(ValueError, 'provenance'):
                    deploy.platform_deploy(Path('/archive'), self.sha, 100, 1)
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
                    'http://172.18.0.42:8080/readyz', 'http://172.18.0.42:8080/readyz',
                ])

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

    def qualify(self, component, sha, run_id, attempt):
        self.assertEqual((component, sha, run_id, attempt), ('game', self.SHA, 100, 1))
        if not self.authorized:
            raise ValueError('workflow authorization expired')

    def docker(self, args, **kwargs):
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
                self.assertEqual(json.loads(self.pending.read_text())['phase'], 'schema_known')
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
    # Updated deliberately for the Game image artifact and prepared-release paths.
    REVIEWED = {
        'parse': 'bd8fee9ea9ad05d5b40aba43492e6f60c501af325a1495575e5944598fb9837d',
        'run': 'b4446e5599544fc74c497bdd5c224355cf8285cbf143452bc5bebbf5a69bc37b',
        'api': '46fe84673422b96e3ec33ca9372e34ec8f9383c6c082a420dd9cd12524994353',
        'qualify': 'c47dcd195b0d58caa797657877a43abd7c96786fceba2749a4b82b2ee68f4c88',
        'qualify_workflow': '7b5ec86dfdad08ff539682317822a3bb81f9abd1005b2442600184e0b33b2697',
        'source': 'e28e7a4f34b60934374bedb7f7bafd15702c0ed54c9483e75e595b421fe034f4',
        'atomic': 'cdf0f2b78cf04ddc69be17720336b5cd981c6fad2dd3027bf8f804143c149c66',
        'durable_replace': '15c1765449691b7ddda7785ef564d3e49325193e8caa27342751609bd0c47eef',
        'reauthorize': 'af126cd10bb2f6e3e2a8cb4b3bf977a932b70976fcd9a679531c38d27b60d145',
        'journal': '52217f6588382fc23ac58265c01109010994c50b91ee3b7555363d32da229230',
        'inspect': '7818ca397395df4b461b4dfbb7bf67c81fb2bbf3a26d80c53ac354dac839b333',
        'inspect_image': '31e6f71d5f300b649cd367c59baefd1e8186ed83a71f8cf44fff2f79fc155092',
        'game_deploy': 'e0329ab5f264bec9c13564c1fd9792994915938969109205815b2558799c6a8e',
        'game_migrate': '8ac786c94a220476970ef8d8821302627ab4c352e9e4aa020cce0606cba02aad',
        'game_schema_create': '462dcb635c8990cdcd5e5dd66c2057dbb3a9c66e40c2a669dc8f57e2f1a3d7c5',
        'exclusive': '6b2297f3da4e29fe857530f7fac93c030713acac64af2df81cfc724f5146e5ef',
        'receive_artifact': '041463e1f1e59d9411472ccbf4f404335c87adb33d1ee372c8de6e3bb6a4d112',
        'unpack_image': 'f6bb96fea3a0d6cfdebf78ba98614a0d7f2dec9908f216ba79c468e0185116b7',
        'load_image': '1d5a8dfa54f6706ebcbc4ff1e3cc97cdc7adcdb584754b97b89aa7b8e3d565e3',
        'main': '70ffa42789923a0f96ef7efbf572b85b919ee6b02aa952db696a0abbc583e687',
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
