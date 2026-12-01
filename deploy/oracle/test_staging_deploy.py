"""Exercise the staging host boundary without building a portal or touching Oracle."""
import hashlib
import fcntl
import importlib.util
import io
import ipaddress
import json
import os
from pathlib import Path
from contextlib import nullcontext, redirect_stderr, redirect_stdout
import select
import signal
import stat
import subprocess
import tempfile
import unittest
from unittest.mock import DEFAULT, Mock, call, patch

HERE = Path(__file__).resolve().parent
SHA = 'a' * 40


def load_helper(name='staging-deploy'):
    spec = importlib.util.spec_from_file_location(name, HERE / f'{name}.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class StagingDeploy(unittest.TestCase):
    def setUp(self):
        self.staging = load_helper()
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        staging_root = patch.object(self.staging, 'ROOT', self.root)
        staging_root.start()
        self.addCleanup(staging_root.stop)

    def run_ssh(self, command):
        staging = self.staging
        ssh = load_helper('staging-ssh')

        def cli(argv, capture=False):
            stdout = io.StringIO()
            with redirect_stdout(stdout):
                code = staging.main(argv)
            if not capture:
                print(stdout.getvalue(), end='')
            return subprocess.CompletedProcess(argv, code, stdout=stdout.getvalue())

        output = io.StringIO()
        with patch.object(ssh, 'cli', side_effect=cli), redirect_stdout(output):
            result = ssh.main({'SSH_ORIGINAL_COMMAND': command})
        return result, output.getvalue()

    def fake_staging(self, **overrides):
        """Keep host state, CLI dispatch, and locking real. Replace external services."""
        staging = self.staging
        methods = dict.fromkeys(('qualify', 'production_idle', 'source', 'build_context',
                                 'require_capacity', 'build', 'install_tls', 'seed_accounts'))
        methods.update(git=lambda *args: 'sample SQL',
                       tunnel_environment=dict,
                       test_accounts=dict,
                       compose=lambda *args, **kwargs: '',
                       run=lambda *args, **kwargs: subprocess.CompletedProcess([], 1),
                       ready=lambda _: True,
                       run_qualification=lambda *args: True)
        methods.update(overrides)
        self.enterContext(patch.object(staging.os, 'geteuid', return_value=0))
        for name, method in methods.items():
            self.enterContext(patch.object(staging, name, side_effect=method))

    def track_children(self):
        pids = set()
        fork, waitpid = os.fork, os.waitpid

        def start():
            pid = fork()
            if pid:
                pids.add(pid)
            return pid

        def wait(pid, options=0):
            result = waitpid(pid, options)
            if result[0]:
                pids.discard(pid)
            return result

        def cleanup():
            for pid in pids.copy():
                os.kill(pid, signal.SIGKILL)
                wait(pid)

        self.addCleanup(cleanup)
        self.enterContext(patch.object(os, 'fork', side_effect=start))
        self.enterContext(patch.object(os, 'waitpid', side_effect=wait))
        return pids, wait

    def test_failed_dispatch_stays_failed_after_same_sha_deploy_and_retry(self):
        staging = self.staging
        self.fake_staging(run_qualification=lambda *args: False)
        pids, wait = self.track_children()
        operator = io.StringIO()

        def deploy_same_sha_before_final_report(pid, options):
            result = wait(pid, options)
            with redirect_stdout(operator):
                self.assertEqual(staging.main(['deploy', SHA, '--deploy-only']), 0)
            _, status = wait(next(iter(pids)))
            self.assertEqual(os.waitstatus_to_exitcode(status), 0)
            return result

        with patch.object(os, 'waitpid', side_effect=deploy_same_sha_before_final_report):
            code, output = self.run_ssh(f'deploy {SHA} --full-suite')
        self.assertEqual(code, 1)
        accepted = json.loads(output.splitlines()[0])['attempt']
        replacement = json.loads(operator.getvalue().splitlines()[0])['attempt']
        self.assertNotEqual(accepted, replacement)
        self.assertIn('"phase": "failed"', output)
        for command in ('status', 'logs'):
            self.assertEqual(self.run_ssh(f'{command} {SHA}')[0], 1)
        self.assertEqual(self.run_ssh(f'logs {SHA} {replacement}')[0], 0)
        self.assertEqual(self.run_ssh(f'logs {SHA} {accepted}')[0], 1)

        with patch.object(staging, 'run_qualification', return_value=True):
            code, output = self.run_ssh(f'deploy {SHA} --full-suite')
        self.assertEqual(code, 0)
        retry = json.loads(output.splitlines()[0])['attempt']
        self.assertNotIn(retry, (accepted, replacement))
        self.assertEqual(self.run_ssh(f'report {SHA} {retry}')[0], 0)
        self.assertEqual(self.run_ssh(f'logs {SHA} {accepted}')[0], 1)
        self.assertEqual(self.run_ssh(f'report {SHA} {replacement}')[0], 1)
        self.assertEqual(self.run_ssh(f'report {"b" * 40} {retry}')[0], 1)

    def test_runner_final_report_refuses_replacement_after_status(self):
        staging = self.staging
        other = 'b' * 40
        reached_read, reached_write = os.pipe()
        release_read, release_write = os.pipe()
        for descriptor in (reached_read, reached_write, release_read, release_write):
            self.addCleanup(os.close, descriptor)

        def compose(directory, *args, **kwargs):
            if args[0] == 'down' and other in directory.parts:
                os.write(reached_write, b'1')
                os.read(release_read, 1)
            return ''

        self.fake_staging(compose=compose)
        pids, wait = self.track_children()
        code, launch = self.run_ssh(f'deploy {SHA} --deploy-only')
        self.assertEqual(code, 0)
        for pid in pids.copy():
            wait(pid)
        self.assertEqual(self.run_ssh(f'status {SHA}')[0], 0)
        with redirect_stdout(io.StringIO()):
            self.assertEqual(staging.main(['deploy', other, '--deploy-only']), 0)
        self.assertTrue(select.select([reached_read], [], [], 5)[0], 'replacement did not reach teardown')
        os.read(reached_read, 1)
        try:
            code, output = self.run_ssh(f'logs {SHA}')
            self.assertEqual(code, 1)
            self.assertIn('"ready": false', output)
            self.assertIn('Deployed without test runs', output)
            attempt = json.loads(launch.splitlines()[0])['attempt']
            self.assertEqual(self.run_ssh(f'logs {SHA} {attempt}')[0], 0)
        finally:
            os.write(release_write, b'1')
        _, status = wait(next(iter(pids)))
        self.assertEqual(os.waitstatus_to_exitcode(status), 0)
        self.assertEqual(self.run_ssh(f'logs {SHA}')[0], 1)

    def test_orphaned_qualification_does_not_block_next_dispatch(self):
        staging = self.staging
        other = 'b' * 40
        read_fd, write_fd = os.pipe()
        self.addCleanup(os.close, read_fd)
        self.addCleanup(os.close, write_fd)

        def hold_qualification(directory, checkout, sha, *args):
            staging.progress(directory, sha, 'running Playwright')
            os.write(write_fd, b'1')
            signal.pause()

        self.fake_staging(run_qualification=hold_qualification)
        pids, wait = self.track_children()
        with redirect_stdout(io.StringIO()) as output:
            self.assertEqual(staging.main(['deploy', SHA, '--full-suite']), 0)
        self.assertTrue(select.select([read_fd], [], [], 5)[0], 'qualification did not start')
        os.read(read_fd, 1)
        self.assertEqual(self.run_ssh('status')[0], 2)
        self.assertEqual(self.run_ssh(f'deploy {other} --deploy-only')[0], 75)
        pid = next(iter(pids))
        os.kill(pid, signal.SIGKILL)
        wait(pid)

        attempt_output = output.getvalue()
        code, output = self.run_ssh('status')
        self.assertEqual(code, 1)
        self.assertIn('"phase": "abandoned"', output)
        self.assertIn('"last_phase": "running Playwright"', output)
        self.assertEqual(self.run_ssh(f'deploy {other} --deploy-only')[0], 0)
        attempt = json.loads(attempt_output.splitlines()[0])['attempt']
        self.assertEqual(self.run_ssh(f'report {SHA} {attempt}')[0], 1)
        receipt = self.root / 'run' / SHA / 'attempts' / attempt / 'status.json'
        self.assertEqual(json.loads(receipt.read_text())['phase'], 'running Playwright')

    def test_orphaned_legacy_receipt_releases_preflight(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        staging.progress(directory, SHA, 'building runtime')
        staging.write(directory.parent / 'latest', SHA + '\n')
        self.fake_staging()
        self.assertEqual(self.run_ssh('status')[0], 1)
        self.assertEqual(self.run_ssh(f'deploy {"b" * 40} --deploy-only')[0], 0)
        code, output = self.run_ssh(f'logs {SHA}')
        self.assertEqual(code, 1)
        self.assertIn('No retained runner attempt', output)
        with redirect_stdout(io.StringIO()) as output:
            self.assertEqual(staging.main(['logs', SHA]), 1)
        self.assertIn('building runtime', output.getvalue())

    def test_runner_report_checks_live_connector_after_startup(self):
        staging = self.staging
        worker, connector = '1' * 64, '2' * 64
        started = '2026-11-29T00:00:00Z'
        tunnel = {'COMPOSE_PROFILES': 'edge-tunnel'}
        state = 'connected'

        def compose(directory, *args, **kwargs):
            if args[-1] == 'cloudflared':
                self.assertEqual(kwargs['env'], tunnel)
                if args[0] == 'ps':
                    return '' if state == 'missing' else connector
            if args[-1] == 'worker' and args[0] == 'ps':
                return worker
            return ''

        def run(args, **kwargs):
            if args[:3] == ['docker', 'exec', connector]:
                self.assertEqual(args[3:], ['cloudflared', 'tunnel', '--metrics',
                                            '127.0.0.1:20241', 'ready'])
                if state != 'connected':
                    raise subprocess.CalledProcessError(1, args)
            if args[:2] == ['docker', 'inspect']:
                return started
            return subprocess.CompletedProcess([], 1)

        ready = staging.ready
        self.fake_staging(tunnel_environment=lambda: tunnel, compose=compose, run=run, ready=ready)
        http = self.enterContext(patch.object(staging.http.client, 'HTTPConnection'))
        http.return_value.getresponse.return_value.status = 200
        pids, wait = self.track_children()
        code, output = self.run_ssh(f'deploy {SHA} --deploy-only')
        self.assertEqual(code, 0)
        for pid in pids.copy():
            wait(pid)
        for state in ('missing', 'stopped', 'disconnected'):
            self.assertEqual(self.run_ssh(f'status {SHA}')[0], 1, state)
            self.assertEqual(self.run_ssh(f'logs {SHA}')[0], 1, state)
        attempt = json.loads(output.splitlines()[0])['attempt']
        self.assertEqual(self.run_ssh(f'logs {SHA} {attempt}')[0], 0)
        state = 'connected'
        self.assertEqual(self.run_ssh(f'logs {SHA}')[0], 0)

    def test_retained_legacy_stack_checks_its_original_tunnel_profile(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        staging.progress(directory, SHA, 'passed')
        staging.write(directory.parent / 'current', SHA + '\n')
        staging.write(directory.parent / 'latest', SHA + '\n')
        ids = {'worker': '1' * 64, 'portal-public': '2' * 64}

        def inspect(args, **kwargs):
            if args[-1] == ids['portal-public']:
                self.assertIn('OTERYN_TRUSTED_PROXY_MODE=cloudflare-tunnel', args[-2])
                return setting
            return 'worker-started'

        http = self.enterContext(patch.object(staging.http.client, 'HTTPConnection'))
        http.return_value.getresponse.return_value.status = 200
        self.enterContext(patch.object(staging.os, 'geteuid', return_value=0))
        with patch.object(staging, 'compose', side_effect=lambda *args, **kw: ids.get(args[-1], '')) as compose, \
                patch.object(staging, 'run', side_effect=inspect), redirect_stdout(io.StringIO()):
            setting = 'enabled'
            self.assertEqual(staging.main(['status', SHA]), 1)
            self.assertEqual(compose.call_args.args[-1], 'cloudflared')
            compose.reset_mock()
            setting = ''
            self.assertEqual(staging.main(['status', SHA]), 0)
            self.assertNotIn('cloudflared', [item.args[-1] for item in compose.call_args_list])

    def test_cli_refuses_an_older_forced_command_adapter(self):
        staging = self.staging
        with patch.dict(os.environ, {'SSH_ORIGINAL_COMMAND': f'deploy {SHA}'}), \
                patch.object(staging.os, 'geteuid', return_value=0), \
                patch.object(staging, 'launch', return_value=0) as launch, redirect_stderr(io.StringIO()):
            self.assertEqual(staging.main(['deploy', SHA]), 1)
        launch.assert_not_called()

    def test_cli_rejects_bad_inputs_before_host_access(self):
        staging = self.staging
        self.assertEqual(staging.parse(['deploy', SHA, 'specs/foo.spec.mjs',
                                        '--pg-tests', 'oteryn-db,oteryn-web']),
                         ('deploy', SHA, 'specs/foo.spec.mjs', ['oteryn-db', 'oteryn-web']))
        self.assertEqual(staging.parse(['deploy', SHA, '--deploy-only'])[2], staging.DEPLOY_ONLY)
        self.assertEqual(staging.parse(['deploy', SHA, ''])[2], '')
        self.assertEqual(staging.parse(['status'])[0], 'status')
        self.assertEqual(staging.parse(['logs'])[0], 'logs')
        with patch.object(staging, 'production_idle') as idle, patch('sys.stderr', new=io.StringIO()):
            for args in ([], ['status', SHA[:39]], ['logs', 'extra'], ['deploy', 'f' * 39],
                         ['deploy', SHA, 'a;id'], ['deploy', SHA, 'a\n'],
                         ['deploy', SHA, '--pg-tests', 'db,,web'],
                         ['deploy', SHA, '--pg-tests', 'db;id']):
                with self.subTest(args=args), self.assertRaises(SystemExit):
                    staging.main(args)
            idle.assert_not_called()
            self.assertEqual(list(self.root.iterdir()), [])

    def test_default_and_explicit_qualification_modes_through_ssh_adapter(self):
        adapter = load_helper('staging-ssh')
        for options, expected in (
            ('', ('', [])),
            ('--full-suite --pg-tests oteryn-db', ('', ['oteryn-db'])),
            ('--pg-tests oteryn-db', ('', ['oteryn-db'])),
            ('--deploy-only', (self.staging.DEPLOY_ONLY, [])),
            ('specs/legal-pages.spec.mjs --pg-tests oteryn-db',
             ('specs/legal-pages.spec.mjs', ['oteryn-db'])),
        ):
            with self.subTest(options=options):
                argv = adapter.parse(f'deploy {SHA} {options}')
                self.assertEqual(self.staging.parse(argv)[2:], expected)
        with self.assertRaises(adapter.Refusal):
            adapter.parse(f'deploy {SHA} --deploy-only --pg-tests oteryn-db')
        with patch.object(self.staging.os, 'geteuid', return_value=0), \
                patch.object(self.staging, 'launch', return_value=0) as launch:
            argv = adapter.parse(f'deploy {SHA} --pg-tests oteryn-db')
            self.assertEqual(self.staging.main(argv), 0)
        launch.assert_called_once_with(SHA, '', ['oteryn-db'])
        with patch('sys.stderr', new=io.StringIO()), self.assertRaises(SystemExit):
            self.staging.parse(['deploy', SHA, '--deploy-only', '--pg-tests', 'oteryn-db'])

    def test_exact_sha_status_and_logs_survive_a_new_latest_deploy(self):
        staging = self.staging
        other = 'b' * 40
        old = self.root / 'run' / SHA
        old.mkdir(parents=True)
        staging.progress(old, SHA, 'failed')
        (old / 'summary.txt').write_text(SHA + '\n')
        attempt = '1' * 32
        directory = old.parent / other / 'attempts' / attempt
        directory.mkdir(parents=True)
        staging.progress(directory, other, 'building')
        (directory / 'summary.txt').write_text(other + '\n')
        staging.write(old.parent / 'latest', f'{other} {attempt}\n')
        owner = self.enterContext((directory / 'owner.lock').open('xb'))
        fcntl.flock(owner, fcntl.LOCK_EX)
        for command in ('status', 'logs'):
            with self.subTest(command=command), patch.object(staging.os, 'geteuid', return_value=0), \
                    patch('sys.stdout', new=io.StringIO()) as output:
                self.assertEqual(staging.main([command]), 2)
                self.assertIn(other, output.getvalue())
                output.truncate(0)
                output.seek(0)
                self.assertEqual(staging.main([command, SHA]), 1)
                self.assertIn(SHA, output.getvalue())
                self.assertIn('failed', output.getvalue())
                self.assertNotIn(other, output.getvalue())

    def test_exact_sha_status_fails_when_portal_stops_after_pass(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        staging.progress(directory, SHA, 'passed')
        staging.write(directory.parent / 'current', SHA + '\n')
        staging.write(directory.parent / 'latest', SHA + '\n')
        staging.write(directory / 'summary.txt', 'Qualification passed\n')

        with patch.object(staging.os, 'geteuid', return_value=0), \
                patch.object(staging.http.client, 'HTTPConnection') as http, \
                patch.object(staging, 'compose') as compose, \
                patch('sys.stdout', new=io.StringIO()) as output:
            http.return_value.request.side_effect = ConnectionRefusedError
            self.assertEqual(staging.main(['status', SHA]), 1)
            lines = output.getvalue().splitlines()
            self.assertEqual(json.loads(lines[0]), {'current_sha': SHA, 'ready': False})
            self.assertEqual(json.loads(lines[1]), {'sha': SHA, 'phase': 'passed'})
            self.assertEqual(lines[2], 'Qualification passed')
            compose.assert_not_called()

        for args, expected_output in (
                (['logs', SHA], 'passed\nQualification passed\n'),
                (['status'], 'Qualification passed\n')):
            with self.subTest(args=args), patch.object(staging.os, 'geteuid', return_value=0), \
                    patch.object(staging, 'ready', return_value=False), \
                    patch('sys.stdout', new=io.StringIO()) as output:
                self.assertEqual(staging.main(args), 0)
                self.assertTrue(output.getvalue().endswith(expected_output))

    def test_exact_sha_status_requires_the_requested_sha_to_be_current(self):
        staging = self.staging
        other = 'b' * 40
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        staging.progress(directory, SHA, 'passed')
        current = directory.parent / 'current'
        staging.write(current, other + '\n')

        with patch.object(staging, 'ready', return_value=True) as probe, \
                patch('sys.stdout', new=io.StringIO()) as output:
            self.assertEqual(staging.observe('status', SHA), 1)
            self.assertEqual(json.loads(output.getvalue().splitlines()[0]),
                             {'current_sha': other, 'ready': True})
            probe.assert_called_once_with(directory.parent / other)

        current.unlink()
        with patch.object(staging, 'ready') as probe, patch('sys.stdout', new=io.StringIO()):
            self.assertEqual(staging.observe('status', SHA), 1)
            probe.assert_not_called()

    def test_exact_sha_status_refuses_success_if_current_changes_during_probe(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        staging.progress(directory, SHA, 'passed')
        current = directory.parent / 'current'
        staging.write(current, SHA + '\n')

        def replace_during_probe(_directory):
            staging.write(current, 'b' * 40 + '\n')
            return True

        with patch.object(staging, 'ready', side_effect=replace_during_probe), \
                patch('sys.stdout', new=io.StringIO()):
            self.assertEqual(staging.observe('status', SHA), 1)

    def test_source_must_be_current_allowed_codex_or_staging_head(self):
        staging = self.staging
        listing = f'{"b" * 40}\trefs/heads/codex/other\n{SHA}\trefs/heads/staging/portal\n'
        with patch.object(staging, 'run', return_value=listing) as run:
            staging.qualify(SHA)
        command = run.call_args.args[0]
        self.assertEqual(command[-5:], ['ls-remote', '--heads', staging.REPO,
                                        'refs/heads/codex/*', 'refs/heads/staging/*'])
        for name in ('main', 'feature/codex/portal', 'codex-old/portal'):
            with patch.object(staging, 'run', return_value=f'{SHA}\trefs/heads/{name}\n'):
                with self.assertRaisesRegex(ValueError, 'current head'):
                    staging.qualify(SHA)
        with patch.object(staging, 'run', return_value=f'{SHA}\tHEAD\n'):
            with self.assertRaisesRegex(ValueError, 'unexpected'):
                staging.qualify(SHA)

    def test_source_checks_identity_and_dirty_state(self):
        staging = self.staging
        for outputs, message in (((SHA, '? dirty'), 'dirty'), (('b' * 40, ''), 'identity')):
            with self.subTest(message=message), patch.object(staging, 'git', side_effect=outputs):
                source = self.root / 'src' / SHA
                source.mkdir(parents=True, exist_ok=True)
                with self.assertRaisesRegex(ValueError, message):
                    staging.source(SHA)
        with patch.object(staging, 'run', return_value=SHA) as command:
            staging.git(source, 'rev-parse', 'HEAD')
        self.assertIn('core.hooksPath=/dev/null', command.call_args.args[0])

    def test_checkout_fetches_only_exact_sha(self):
        staging = self.staging
        with patch.object(staging, 'git', side_effect=['', '', '', SHA, '', SHA, '']) as git:
            self.assertEqual(staging.source(SHA), self.root / 'src' / SHA)
        commands = [item.args[1:] for item in git.call_args_list]
        self.assertEqual(commands[:3], [
            ('init', '--quiet', '--template='),
            ('fetch', '--quiet', '--depth=1', '--no-tags', staging.REPO, SHA),
            ('checkout', '--quiet', '--detach', 'FETCH_HEAD'),
        ])
        self.assert_isolated(commands)

    def test_production_guard_reads_only_and_staging_lock_refuses_contention(self):
        staging = self.staging
        directory = self.root / 'deployment-fixture'
        directory.mkdir()
        lock = directory / 'deployment.lock'
        lock.touch()
        with patch.object(staging, 'PRODUCTION_STATE', directory), lock.open('rb') as held:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            with self.assertRaisesRegex(ValueError, 'production deploy'):
                staging.production_idle()
            fcntl.flock(held, fcntl.LOCK_UN)
            (directory / 'portal-pending.json').touch()
            with self.assertRaisesRegex(ValueError, 'pending'):
                staging.production_idle()
            (directory / 'portal-pending.json').unlink()
            staging.production_idle()
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
        self.assertEqual(sorted(p.name for p in directory.iterdir()), ['deployment.lock'])
        with staging.deploy_lock(), self.assertRaisesRegex(ValueError, 'staging deploy'):
            staging.deploy_lock()

    def test_build_uses_staging_cache_and_checks_provenance(self):
        staging = self.staging
        dockerfile = (HERE / 'staging.Dockerfile').read_text()
        for cache in ('oteryn-staging-cargo-registry', 'oteryn-staging-target'):
            self.assertIn('id=' + cache + ',', dockerfile)
        self.assertIn('ARG CARGO_BUILD_JOBS=2', dockerfile)
        self.assertIn('FROM sources AS builder\n', dockerfile)
        with patch.object(staging, 'run', side_effect=[
            '', json.dumps([{'Architecture': 'arm64', 'Config': {'Labels': {staging.REVISION: SHA}}}]), '',
        ]) as run:
            staging.build(self.root / 'src' / SHA, SHA, 'runtime')
        command = run.call_args_list[0].args[0]
        self.assertIn(str(self.root / 'staging.Dockerfile'), command)
        self.assertIn('CARGO_BUILD_JOBS=2', command)
        self.assertIn(f'OTERYN_BUILD_COMMIT={SHA}', command)
        self.assertIn('grep -aFq -- "$OTERYN_BUILD_COMMIT" /out/oteryn-portal', dockerfile)
        self.assertIn('oteryn-staging:aaaaaaaa-arm64', command)
        self.assertEqual(run.call_args.args[0][-2:], ['oteryn-staging:aaaaaaaa-arm64', 'check-image'])
        self.assert_isolated([item.args[0] for item in run.call_args_list])
        for image in ({'Architecture': 'amd64', 'Config': {'Labels': {staging.REVISION: SHA}}},
                      {'Architecture': 'arm64', 'Config': {'Labels': {staging.REVISION: 'b' * 40}}}):
            with patch.object(staging, 'run', return_value=json.dumps([image])):
                with self.assertRaisesRegex(ValueError, 'provenance'):
                    staging.verify_image('oteryn-staging:aaaaaaaa-arm64', SHA)

    def test_browser_image_exposes_the_atlas_at_the_local_launcher_path(self):
        dockerfile = (HERE / 'staging.Dockerfile').read_text()
        _, browser = dockerfile.split(' AS browser\n')
        self.assertIn('COPY --from=runtime /app /app', browser)
        self.assertIn('COPY --from=runtime /app/staging-atlas /workspace/test-support/staging-atlas', browser)
        launcher = (HERE.parents[1] / 'portal-rs/e2e/local.mjs').read_text()
        self.assertIn("path.join(root,'test-support','staging-atlas')", launcher)
        self.assertTrue((HERE.parents[1] / 'portal-rs/test-support/staging-atlas').is_dir())

    def test_builder_image_supplies_identity_compile_time_inputs(self):
        staging = self.staging
        checkout = self.root / 'src' / SHA
        with patch.object(staging, 'verify_image'), patch.object(staging, 'run') as run:
            staging.build(checkout, SHA, 'builder')
        self.assertIn(f'oracle={checkout / "deploy/oracle"}', run.call_args.args[0])
        dockerfile = (HERE / 'staging.Dockerfile').read_text()
        builder = dockerfile.split(' AS builder\n')[1].split('\nFROM ')[0]
        identity_tests = (HERE.parents[1] / 'portal-rs/crates/identity/src/login_http_tests.rs').read_text()
        for name in ('Caddyfile', 'public-platform.compose.yml'):
            with self.subTest(name=name):
                self.assertIn(f'deploy/oracle/{name}', identity_tests)
                self.assertTrue((HERE / name).is_file())
                self.assertIn(f'COPY --from=oracle {name} /deploy/oracle/{name}', builder)

    def test_daemon_queues_before_parent_returns_and_preserves_pending_status(self):
        staging = self.staging
        pids, wait = self.track_children()
        with patch.object(staging, 'production_idle'), \
                patch.object(staging, 'deploy', side_effect=lambda *args: signal.pause()), \
                patch('sys.stdout', new=io.StringIO()) as stdout:
            self.assertEqual(staging.launch(SHA, '', []), 0)
            self.assertIn(SHA, stdout.getvalue())
            self.assertEqual(staging.observe('status'), 2)
            self.assertIn('"phase": "queued"', stdout.getvalue())
            self.assertEqual(staging.pointer('latest'), SHA)
            pid = next(iter(pids))
            os.kill(pid, signal.SIGKILL)
            wait(pid)
        with staging.deploy_lock():
            pass

    def test_daemon_child_detaches_and_reports_runner_result(self):
        staging = self.staging
        with patch.object(staging, 'production_idle'), patch.object(staging.os, 'fork', return_value=0), \
                patch.object(staging.os, 'setsid') as detach, patch.object(staging.os, 'dup2') as redirect, \
                patch.object(staging.os, 'chdir') as move, \
                patch.object(staging, 'deploy', return_value=True) as deploy, \
                patch.object(staging.os, '_exit', side_effect=SystemExit) as exit_process:
            with self.assertRaises(SystemExit):
                staging.launch(SHA, 'spec', ['oteryn-db'])
        detach.assert_called_once()
        move.assert_called_once_with(self.root)
        self.assertEqual([item.args[1] for item in redirect.call_args_list], [0, 1, 2])
        attempt = staging.attempt_for(SHA, 'latest-attempt')
        deploy.assert_called_once_with(self.root / 'run' / SHA / 'attempts' / attempt,
                                       SHA, 'spec', ['oteryn-db'], deploy.call_args.args[-1])
        self.assertEqual(Path(deploy.call_args.args[-1].name), self.root / 'deployment.lock')
        self.assertEqual(exit_process.call_args_list[0], call(0))

    def test_another_branch_can_deploy_during_qualification(self):
        staging = self.staging
        (self.root / 'run').mkdir()
        (self.root / 'run' / 'qualifying').write_text(SHA)
        other = 'b' * 40
        with staging.qualification_lock(), patch.object(staging, 'production_idle'), \
                patch.object(staging.os, 'fork', return_value=123), \
                patch('sys.stdout', new=io.StringIO()):
            self.assertEqual(staging.launch(other, staging.DEPLOY_ONLY, []), 0)
            self.assertEqual(staging.pointer('latest'), other)
            with self.assertRaisesRegex(ValueError, 'revision is already being qualified'):
                staging.launch(SHA, staging.DEPLOY_ONLY, [])
            with self.assertRaisesRegex(ValueError, 'qualification holds the lock'):
                staging.launch(other, '', [])
        self.assertIsNone(staging.active_qualification())

    def test_compose_is_scoped_and_confined(self):
        staging = self.staging
        directory = self.root / 'run'
        directory.mkdir()
        staging.configure(directory, SHA)
        (self.root / 'staging.compose.yml').write_bytes((HERE / 'staging.compose.yml').read_bytes())
        raw = staging.compose(directory, '--profile', 'operations', 'config', '--format', 'json',
                              output=True)
        config = json.loads(raw)
        self.assertEqual(config['name'], 'oteryn-staging')
        self.assertEqual(config['networks']['net']['name'], 'oteryn-staging_net')
        self.assertEqual(config['networks']['net']['driver'], 'bridge')
        self.assertTrue(config['networks']['net']['internal'])
        services = config['services']
        self.assertNotIn('cloudflared', services)
        self.assertEqual([(name, port['host_ip'], str(port['published']))
                          for name, service in services.items() for port in service.get('ports', [])],
                         [('ingress', '127.0.0.1', '18080')])
        core = ('portal', 'portal-public', 'worker', 'postgres', 'mail', 'ingress', 'sample-feed')
        for name, service in services.items():
            with self.subTest(service=name):
                self.assertTrue(service['read_only'])
                self.assertFalse(service.get('privileged', False))
                self.assertEqual(service['cap_drop'], ['ALL'])
                self.assertFalse(service.get('cap_add'))
                self.assertIn('no-new-privileges:true', service['security_opt'])
                self.assertGreater(float(service['cpus']), 0)
                self.assertGreater(int(service['mem_limit']), 0)
                for volume in service.get('volumes', []):
                    self.assertEqual(volume['type'], 'volume')
                if name not in ('portal-public', 'ingress', 'browser', 'browser-postgres', 'pg-tests'):
                    self.assertEqual(set(service['networks']), {'net'})
        self.assertTrue(config['networks']['browser']['internal'])
        self.assertEqual(config['networks']['browser']['driver_opts'],
                         {'com.docker.network.bridge.gateway_mode_ipv4': 'isolated'})
        self.assertEqual(set(services['browser-postgres']['networks']), {'browser'})
        for job in ('browser', 'pg-tests'):
            self.assertEqual(services[job]['network_mode'], 'service:browser-postgres')
            self.assertNotIn('networks', services[job])
        self.assertEqual(services['browser-postgres']['image'], services['postgres']['image'])
        self.assertIn('listen_addresses=127.0.0.1', services['browser-postgres']['command'])
        self.assertEqual(len(services['browser-postgres']['volumes']), 1)
        database_volume, = services['browser-postgres']['volumes']
        self.assertEqual(database_volume['target'], '/var/lib/postgresql')
        self.assertNotIn('source', database_volume)
        self.assertNotIn('volumes', services['browser'])
        self.assertEqual(services['browser']['environment']['TMPDIR'], '/run/portal-e2e')
        self.assertIn('/run/portal-e2e:size=256m,uid=10001,gid=10001,mode=0700,exec,nosuid,nodev',
                      services['browser']['tmpfs'])
        for job in ('browser', 'pg-tests'):
            names = (*core, job, 'browser-postgres')
            self.assertAlmostEqual(sum(float(services[name]['cpus']) for name in names), 2.45)
            self.assertLess(sum(int(services[name]['mem_limit']) for name in names), 6 * 1024**3)
        self.assertIn('postgres:18.6@sha256:e3d24f6906d0760bf4da0dae872415391ededefad23fd471c47dc53b0ddf3c42',
                      services['postgres']['image'])
        self.assertEqual(services['mail']['environment']['MP_SMTP_REQUIRE_STARTTLS'], 'true')
        # The ingress exposes only a GET view of the catcher's API, never its UI.
        ingress = services['ingress']['command'][0]
        self.assertIn("const MAIL = '/__mailpit/api/v1/';", ingress)
        self.assertIn("request.method !== 'GET'", ingress)
        self.assertIn("hostname: 'mail', port: 8025, method: 'GET'", ingress)
        # The loopback ingress forwards its socket peer in the default mode.
        self.assertEqual(services['portal-public']['environment']['TRUSTED_PROXIES'],
                         services['ingress']['networks']['net']['ipv4_address'])
        self.assertEqual(services['portal-public']['environment']['OTERYN_TRUSTED_PROXY_MODE'],
                         'forwarded')
        self.assertNotIn('TRUSTED_PROXIES', services['portal'].get('environment', {}))
        self.assertIn("headers['x-forwarded-for'] = request.socket.remoteAddress;", ingress)
        self.assertIn("delete headers['cf-connecting-ip'];", ingress)
        with patch.object(staging, 'run') as command:
            staging.compose(directory, 'ps')
        self.assertEqual(command.call_args.args[0][:4], ['docker', 'compose', '-p', 'oteryn-staging'])

    def test_tunnel_requires_a_root_only_regular_file_and_public_origin(self):
        staging = self.staging
        path = self.root / 'tunnel-token'
        self.assertEqual(staging.tunnel_environment(), {})
        path.symlink_to(self.root / 'missing')
        with self.assertRaisesRegex(staging.Refusal, 'root-owned regular file'):
            staging.tunnel_environment()
        path.unlink()
        for mode, uid, gid, size in [(0o644, 0, 0, 1), (0o600, 1000, 0, 1),
                                     (0o600, 0, 1000, 1), (0o600, 0, 0, 0)]:
            with self.subTest(mode=mode, uid=uid, gid=gid, size=size):
                info = Mock(st_mode=stat.S_IFREG | mode, st_uid=uid, st_gid=gid, st_size=size)
                with patch.object(Path, 'lstat', return_value=info), \
                        self.assertRaisesRegex(staging.Refusal, 'root-owned regular file'):
                    staging.tunnel_environment()
        info = Mock(st_mode=stat.S_IFREG | 0o600, st_uid=0, st_gid=0, st_size=1)
        with patch.object(Path, 'lstat', return_value=info):
            with self.assertRaisesRegex(staging.Refusal, 'public-origin is required'):
                staging.tunnel_environment()
            (self.root / 'public-origin').write_text('https://staging.example.com\n')
            self.assertEqual(staging.tunnel_environment(), {
                'COMPOSE_PROFILES': 'edge-tunnel',
                'STAGING_PROXY_MODE': 'cloudflare-tunnel',
                'STAGING_TUNNEL_TOKEN_FILE': str(path),
            })

    def test_tunnel_compose_mounts_only_the_connector_and_isolates_its_trusted_ip(self):
        staging = self.staging
        staging.configure(self.root, SHA)
        (self.root / 'staging.compose.yml').write_bytes((HERE / 'staging.compose.yml').read_bytes())
        path = self.root / 'tunnel-token'
        raw = staging.compose(self.root, 'config', '--format', 'json', output=True, env={
            'COMPOSE_PROFILES': 'edge-tunnel',
            'STAGING_PROXY_MODE': 'cloudflare-tunnel',
            'STAGING_TUNNEL_TOKEN_FILE': str(path),
        })
        config = json.loads(raw)
        services = config['services']
        cloudflared = services['cloudflared']
        public = services['portal-public']['environment']
        self.assertTrue(config['networks']['tunnel']['internal'])
        self.assertEqual(config['networks']['tunnel']['driver_opts'],
                         {'com.docker.network.bridge.gateway_mode_ipv4': 'isolated'})
        self.assertEqual({name for name, service in services.items()
                          if 'tunnel' in service.get('networks', {})},
                         {'portal-public', 'cloudflared'})
        self.assertEqual(set(cloudflared['networks']), {'tunnel', 'ingress'})
        self.assertEqual(public['OTERYN_TRUSTED_PROXY_MODE'], 'cloudflare-tunnel')
        self.assertEqual(public['OTERYN_TRUSTED_TUNNEL_PEER'],
                         cloudflared['networks']['tunnel']['ipv4_address'])
        peer = ipaddress.ip_address(public['OTERYN_TRUSTED_TUNNEL_PEER'])
        allocation, = config['networks']['tunnel']['ipam']['config']
        self.assertIn(peer, ipaddress.ip_network(allocation['subnet']))
        self.assertNotIn(peer, ipaddress.ip_network(allocation['ip_range']))
        self.assertNotIn('OTERYN_TRUSTED_PROXY_MODE', services['portal']['environment'])
        self.assertNotIn('ports', cloudflared)
        self.assertEqual(cloudflared['user'], '0:0')
        self.assertTrue(cloudflared['read_only'])
        self.assertEqual(cloudflared['cap_drop'], ['ALL'])
        self.assertIn('no-new-privileges:true', cloudflared['security_opt'])
        self.assertRegex(cloudflared['image'], r'^cloudflare/cloudflared@sha256:[a-f0-9]{64}$')
        mount, = cloudflared['volumes']
        self.assertEqual(mount['type'], 'bind')
        self.assertEqual(mount['source'], str(path))
        self.assertTrue(mount['read_only'])
        self.assertFalse(mount.get('bind', {}).get('create_host_path', False))
        self.assertEqual(cloudflared['command'],
                         ['tunnel', '--metrics', '127.0.0.1:20241', 'run', '--token-file', mount['target']])
        self.assertEqual(cloudflared['healthcheck']['test'],
                         ['CMD', 'cloudflared', 'tunnel', '--metrics', '127.0.0.1:20241', 'ready'])
        self.assertFalse(cloudflared.get('environment'))
        for name, service in services.items():
            if name != 'cloudflared':
                self.assertFalse(any(volume.get('source') == str(path)
                                     for volume in service.get('volumes', [])))

    def test_env_is_fresh_private_and_partitioned(self):
        staging = self.staging
        _, _, _, first = staging.configure(self.root, SHA)
        _, _, _, second = staging.configure(self.root, SHA)
        accounts = staging.test_accounts()
        persisted = {value for entry in accounts.values() for value in entry.values()}
        self.assertEqual(set(first) & set(second), persisted)
        for path in self.root.glob('*.env'):
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        portal = (self.root / 'portal.env').read_text()
        for flag in staging.OFF:
            self.assertIn(flag + '=false\n', portal)
        self.assertIn('OTERYN_ENV=testing\n', portal)
        self.assertIn('OTERYN_SMTP_HOST=mail\n', portal)
        self.assertNotIn('OTERYN_ORACLE_DEPLOY_IMAGE', portal)
        self.assertIn('/' + staging.PORTAL_DB, portal)
        self.assertIn('/' + staging.TEST_DB + '\n', (self.root / 'pg-tests.env').read_text())
        self.assertNotIn('/' + staging.PORTAL_DB, (self.root / 'pg-tests.env').read_text())

    def test_credentials_are_created_once_and_reused(self):
        staging = self.staging
        first = staging.test_accounts()
        path = self.root / 'test-accounts.json'
        original = path.stat()
        self.assertEqual(original.st_mode & 0o777, 0o600)
        self.assertEqual(original.st_uid, os.geteuid())
        self.assertEqual(original.st_gid, 0 if os.geteuid() == 0 else os.getegid())
        with patch.object(staging.secrets, 'token_urlsafe', side_effect=AssertionError):
            self.assertEqual(staging.test_accounts(), first)
        self.assertEqual(path.stat().st_ino, original.st_ino)
        self.assertEqual(set(first), {*staging.PLAYERS, *staging.STAFF})
        self.assertEqual({email for email, entry in first.items() if 'totpSecret' in entry},
                         staging.TOTP_ACCOUNTS)
        self.assertEqual(len({entry['password'] for entry in first.values()}), len(first))
        path.chmod(0o644)
        with self.assertRaises(staging.Refusal):
            staging.test_accounts()

    def test_credentials_refuse_a_symlink(self):
        staging = self.staging
        staging.test_accounts()
        path = self.root / 'test-accounts.json'
        target = path.with_name('alternate.json')
        path.rename(target)
        path.symlink_to(target)
        with self.assertRaises(OSError):
            staging.test_accounts()
        self.assertTrue(path.is_symlink())

    def test_worker_email_links_use_public_origin(self):
        staging = self.staging
        compose = (HERE / 'staging.compose.yml').read_text()
        worker = compose.split('\n  worker:\n', 1)[1].split('\n  sample-feed:', 1)[0]
        self.assertIn('env_file:\n      - portal.env', worker)
        self.assertIn('- path: worker.env\n        required: false', worker)

        for origin in (staging.ORIGIN, 'https://staging.example.com'):
            with self.subTest(origin=origin):
                if origin != staging.ORIGIN:
                    (self.root / 'public-origin').write_text(origin + '\n')
                staging.configure(self.root, SHA)
                env = (self.root / 'worker.env').read_text().splitlines()
                self.assertIn(f'OTERYN_PUBLIC_ORIGIN={origin}', env)
                self.assertNotIn('OTERYN_ADMIN_PANEL=false', env)

        (self.root / 'public-origin').write_text('http://staging.example.com\n')
        with self.assertRaises(staging.Refusal):
            staging.configure(self.root, SHA)

    def test_public_origin_defaults_to_loopback_and_rejects_bad_values(self):
        staging = self.staging
        staging.configure(self.root, SHA)
        public = (self.root / 'public.env').read_text()
        self.assertIn('OTERYN_PUBLIC_ORIGIN=' + staging.ORIGIN + '\n', public)
        self.assertIn('OTERYN_WEBAUTHN_RP_ID=localhost\n', public)
        # portal-public reads portal.env then public.env, so both portals get them.
        for flag in staging.PUBLIC_FLAGS:
            self.assertIn(flag + '=true\n', (self.root / 'portal.env').read_text())
        self.assertFalse(set(staging.PUBLIC_FLAGS) & set(staging.OFF))
        self.assertFalse(set(staging.ADMIN_FLAGS) & set(staging.OFF))
        (self.root / 'public-origin').write_text('https://staging.example.com\n')
        staging.configure(self.root, SHA)
        public = (self.root / 'public.env').read_text()
        self.assertIn('OTERYN_PUBLIC_ORIGIN=https://staging.example.com\n', public)
        self.assertIn('OTERYN_WEBAUTHN_RP_ID=staging.example.com\n', public)
        self.assertIn('OTERYN_NOTIFY_UNSUBSCRIBE_URL=https://staging.example.com/en/unsubscribe\n', public)
        # No admin-origin: the staff panel stays off, never on the player host.
        self.assertIn('OTERYN_ADMIN_HOST=\n', public)
        for flag in staging.ADMIN_FLAGS:
            self.assertIn(flag + '=false\n', public)
        (self.root / 'admin-origin').write_text('https://staging-admin.example.com\n')
        staging.configure(self.root, SHA)
        public = (self.root / 'public.env').read_text()
        self.assertIn('OTERYN_ADMIN_HOST=staging-admin.example.com\n', public)
        self.assertIn('OTERYN_PUBLIC_ORIGIN=https://staging.example.com\n', public)
        portal = (self.root / 'portal.env').read_text()
        for flag in staging.ADMIN_FLAGS:
            self.assertIn(flag + '=true\n', public)
            # The in-stack E2E portal serves staff only on its loopback origin.
            self.assertIn(flag + '=true\n', portal)
        self.assertIn('OTERYN_ADMIN_HOST=localhost:18443\n', portal)
        for bad in ('https://staging.example.com', 'http://staging-admin.example.com'):
            with self.subTest(admin=bad):
                (self.root / 'admin-origin').write_text(bad)
                with self.assertRaises(staging.Refusal):
                    staging.configure(self.root, SHA)
        (self.root / 'admin-origin').unlink()
        self.assertIn('OTERYN_PUBLIC_ORIGIN=' + staging.ORIGIN + '\n',
                      (self.root / 'portal.env').read_text())
        for bad in ('http://staging.example.com', 'https://staging.example.com/x',
                    'https://user@evil.example', 'https://staging.example.com\nX=1', 'https://localhost'):
            with self.subTest(bad=bad):
                (self.root / 'public-origin').write_text(bad)
                with self.assertRaises(staging.Refusal):
                    staging.configure(self.root, SHA)

    def test_stack_replaces_only_exact_volumes_and_migrates_seeds_serves(self):
        staging = self.staging
        directory = self.root / 'run'
        directory.mkdir()
        accounts = staging.test_accounts()
        fake_id = '019a0000-0000-7000-8000-000000000001'

        def run(args, **kwargs):
            if args[-3:] == ['seed', 'account', '-']:
                return json.dumps({'accountId': fake_id})
            return subprocess.CompletedProcess([], 0)

        with patch.object(staging, 'run', side_effect=run) as command, \
                patch.object(staging, 'install_tls'), patch.object(staging, 'wait_ready') as ready:
            staging.replace_stack(directory, SHA, 'smtp', accounts, b'sample SQL')
        commands = [entry.args[0] for entry in command.call_args_list]
        compose = [item[10:] for item in commands if item[:2] == ['docker', 'compose']]
        self.assertEqual(compose[0][0], 'down')
        self.assertEqual([item[-1] for item in compose[2:4]], ['migrate', 'install-legal-pages'])
        self.assertEqual(compose[4][5:7], ['seed', 'account'])
        seeds = [json.loads(entry.kwargs['data']) for entry in command.call_args_list
                 if entry.args[0][-3:] == ['seed', 'account', '-']]
        self.assertEqual([seed['email'] for seed in seeds], [*staging.PLAYERS, *staging.STAFF])
        for seed in seeds:
            email = seed['email']
            self.assertEqual(seed['password'], accounts[email]['password'])
            self.assertEqual(seed.get('role'), staging.STAFF.get(email))
            self.assertEqual(seed['verified'], email != 'player-new@staging.invalid')
        mfa = [json.loads(entry.kwargs['data']) for entry in command.call_args_list
               if entry.args[0][-3:] == ['seed', 'account-mfa', '-']]
        self.assertCountEqual(mfa, [{'accountId': fake_id, **accounts[email]}
                                    for email in staging.TOTP_ACCOUNTS])
        self.assertFalse(any(value in arg for item in commands for arg in item
                             for entry in accounts.values() for value in entry.values()))
        self.assertEqual(set(staging.STAFF.values()), set(staging.STAFF_ROLES))
        grant = [entry for entry in command.call_args_list if entry.args[0][10:13] == ['exec', '-T', 'postgres']]
        self.assertEqual(grant[-1].kwargs['data'], b'sample SQL')
        # Registration is enabled and every range prefix is cached as complete
        # before the public portal starts, because the stack has no egress.
        policy = [entry for entry in grant if entry.kwargs['data'] == staging.REGISTRATION_POLICY]
        self.assertEqual(len(policy), 1)
        # psql accepts -1 only with -c/-f, so the SQL carries its own transaction.
        self.assertNotIn('-1', policy[0].args[0])
        self.assertIsInstance(staging.REGISTRATION_POLICY, bytes)
        sql = staging.REGISTRATION_POLICY.decode()
        self.assertTrue(sql.startswith('BEGIN;\n'))
        self.assertTrue(sql.endswith('COMMIT;\n'))
        self.assertIn('SET enabled = true', sql)
        self.assertIn('generate_series(0, 1048575)', sql)
        for sample in staging.BREACHED_SAMPLES:
            digest = hashlib.sha1(sample.encode()).hexdigest().upper()
            self.assertIn(f"ARRAY['{digest[5:]}']", sql)
            self.assertIn(f"WHERE prefix = '{digest[:5]}'", sql)
        self.assertLess(command.call_args_list.index(policy[0]),
                        [i for i, entry in enumerate(command.call_args_list)
                         if entry.args[0][10:12] == ['up', '-d'] and 'portal-public' in entry.args[0]][0])
        self.assertEqual(compose[-1], ['up', '-d', 'portal', 'portal-public', 'worker', 'ingress', 'sample-feed'])
        self.assertEqual(command.call_args_list[0].kwargs['env'], {'COMPOSE_PROFILES': 'edge-tunnel'})
        self.assertNotIn('env', command.call_args_list[-1].kwargs)
        removals = [item for item in commands if item[:3] == ['docker', 'volume', 'rm']]
        self.assertEqual([item[-1] for item in removals], [
            'oteryn-staging_data', 'oteryn-staging_trust', 'oteryn-staging_mail_tls',
            'oteryn-staging_browser_tls',
        ])
        self.assertEqual(staging.pointer('current'), SHA)
        ready.assert_called_once_with(directory)
        self.assert_isolated(commands)

    def test_stack_pulls_connector_before_replacement_and_enables_it_with_trust_mode(self):
        staging = self.staging
        (self.root / 'run').mkdir()
        tunnel = {'COMPOSE_PROFILES': 'edge-tunnel', 'STAGING_PROXY_MODE': 'cloudflare-tunnel',
                  'STAGING_TUNNEL_TOKEN_FILE': str(self.root / 'tunnel-token')}
        with patch.object(staging, 'tunnel_environment', return_value=tunnel), \
                patch.object(staging, 'compose') as compose, patch.object(staging, 'run'), \
                patch.object(staging, 'install_tls'), patch.object(staging, 'wait_ready'):
            staging.replace_stack(self.root, SHA, 'smtp', {}, b'sample SQL')
        self.assertEqual(compose.call_args_list[0], call(self.root, 'pull', 'cloudflared', env=tunnel))
        self.assertEqual(compose.call_args_list[-1], call(
            self.root, 'up', '-d', '--wait', '--wait-timeout', '90',
            'portal', 'portal-public', 'worker', 'ingress', 'sample-feed',
            'cloudflared', env=tunnel))

    def assert_isolated(self, commands, project='oteryn-staging'):
        denied = ('/opt/oteryn-portal', '/opt/oteryn-oracle', 'oteryn-oracle_private',
                  'oteryn-portal', 'platform.env', 'platform-migrate.env', 'prune')
        for args in commands:
            for arg in args:
                if arg == '--no-prune':
                    continue
                for forbidden in denied:
                    self.assertNotIn(forbidden, str(arg))
            if args[:2] == ['docker', 'compose']:
                self.assertEqual(args[2:4], ['-p', project])

    def test_readiness_deadline_and_recovery(self):
        staging = self.staging
        with patch.object(staging, 'ready', side_effect=[False, True]) as probe, \
                patch.object(staging.time, 'sleep'):
            staging.wait_ready(self.root)
        self.assertEqual(probe.call_count, 2)
        with patch.object(staging, 'ready', return_value=False), \
                patch.object(staging.time, 'monotonic', side_effect=[0, 0, 2]), \
                patch.object(staging.time, 'sleep'), self.assertRaisesRegex(ValueError, 'deadline'):
            staging.wait_ready(self.root, 1)

    def test_staging_readiness_requires_progress_from_the_running_worker(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        staging.progress(directory, SHA, 'passed')
        staging.write(directory / 'tunnel-profile', 'disabled\n')
        staging.write(directory.parent / 'current', SHA + '\n')
        worker = 'a' * 64
        started = '2026-11-29T00:00:00Z'
        restarted = '2026-11-29T00:00:01Z'
        stale = subprocess.CalledProcessError(1, ['check-readiness', 'worker'])
        timeout = subprocess.TimeoutExpired(['check-readiness', 'worker'], 3)
        for states, expected in [
            ([''], False),
            ([started, stale], False),
            ([started, timeout], False),
            ([started, None, restarted], False),
            ([started, None, started], True),
        ]:
            with self.subTest(states=states), \
                    patch.object(staging.http.client, 'HTTPConnection') as http, \
                    patch.object(staging, 'compose', return_value=worker + '\n') as compose, \
                    patch.object(staging, 'run', side_effect=states) as run, \
                    patch('sys.stdout', new=io.StringIO()) as output:
                http.return_value.getresponse.return_value.status = 200
                self.assertEqual(staging.observe('status', SHA), 0 if expected else 1)
                self.assertIs(json.loads(output.getvalue().splitlines()[0])['ready'], expected)
                compose.assert_called_once_with(directory, 'ps', '--all', '--quiet',
                                                '--no-trunc', 'worker', output=True, timeout=2)
                if len(states) > 1:
                    run.assert_any_call(['docker', 'exec', worker, '/app/oteryn-portal',
                                         'check-readiness', 'worker', started], timeout=3)

    def test_playwright_keeps_no_failure_artifacts_in_the_bounded_tmp(self):
        for option in ("trace: 'off'", "screenshot: 'off'", "video: 'off'"):
            self.assertIn(option, self.staging.BROWSER)

    def test_e2e_uses_ci_launcher_and_a_separate_database(self):
        staging = self.staging
        staging.configure(self.root, SHA)
        browser = (self.root / 'browser.env').read_text()
        portal = (self.root / 'portal.env').read_text()
        source = (self.root / 'browser-postgres.env').read_text()
        password = next(line.split('=', 1)[1] for line in source.splitlines()
                        if line.startswith('POSTGRES_PASSWORD='))
        self.assertIn(f'PORTAL_E2E_ADMIN_DATABASE_URL=postgres://portal:{password}@127.0.0.1:5432/postgres\n',
                      browser)
        self.assertNotIn(password, portal)
        self.assertNotIn('OTERYN_MFA_KEY', browser)
        self.assertIn("['local.mjs']", staging.BROWSER)
        self.assertIn('await seedPasswordRanges()', staging.BROWSER)
        self.assertIn('await client.query(process.argv[2])', staging.BROWSER)
        self.assertIn('PORTAL_E2E_AUTH_DIRECTORY: authDirectory', staging.BROWSER)
        self.assertIn("portalGet('/admin', {cookie:", staging.BROWSER)
        self.assertIn('clearInterval(heartbeat)', staging.BROWSER)
        self.assertIn("'run.mjs', envFile, 'test'", staging.BROWSER)
        self.assertNotIn('testIgnore', staging.BROWSER)

    def test_playwright_runs_one_project_within_the_cap(self):
        self.assertIn("'--project=pl-1440'", self.staging.BROWSER)

    def test_playwright_filters_literal_path_and_reports_assertions(self):
        staging = self.staging
        failed = {'status': 'unexpected', 'projectName': 'en-390',
                  'results': [{'error': {'message': 'Expected redaction\nsecond line'}}]}
        report = {'stats': {'expected': 3, 'unexpected': 1, 'flaky': 0, 'skipped': 2},
                  'suites': [{'suites': [{'specs': [
                      {'title': 'can register', 'file': 'specs/a.spec.mjs', 'tests': [failed]},
                      {'title': 'later', 'file': 'specs/a.spec.mjs',
                       'tests': [{'status': 'skipped', 'projectName': 'en-390', 'results': []}] * 2}]}]}],
                  'errors': []}
        result = subprocess.CompletedProcess([], 1, stdout=json.dumps(report).encode())
        with patch.object(staging, 'run', return_value=result) as command, \
                staging.qualification_database(self.root):
            ok, summary = staging.playwright(self.root, 'specs/a.spec.mjs', ['redaction'])
        self.assertFalse(ok)
        self.assertEqual(summary, ['Playwright passed 3, failed 1, skipped 2',
                                   'specs/a.spec.mjs: can register [en-390] — Expected [redacted]',
                                   'skipped 2 in specs/a.spec.mjs'])
        cleanup = ['rm', '--stop', '--force', '--volumes', 'browser-postgres']
        self.assertEqual(command.call_args_list[0].args[0][-5:], cleanup)
        self.assertEqual(command.call_args_list[1].args[0][-6:],
                         ['up', '-d', '--wait', '--wait-timeout', '90', 'browser-postgres'])
        self.assertEqual(command.call_args_list[2].args[0][-3:],
                         ['--', r'specs/a\.spec\.mjs', staging.REGISTRATION_POLICY.decode()])
        self.assertEqual(command.call_args_list[2].kwargs['timeout'], 7200)
        self.assertEqual(command.call_args_list[3].args[0][-5:], cleanup)
        self.assert_isolated([item.args[0] for item in command.call_args_list],
                             'oteryn-staging-qualification')
        report.update(suites=[], stats={'expected': 1, 'unexpected': 0, 'flaky': 0, 'skipped': 0})
        self.assertTrue(staging.playwright_summary(
            subprocess.CompletedProcess([], 0, stdout=json.dumps(report).encode()), [])[0])
        self.assertFalse(staging.playwright_summary(
            subprocess.CompletedProcess([], 1, stdout=b'invalid JSON'), [])[0])
        dockerfile = (HERE / 'staging.Dockerfile').read_text()
        self.assertIn(f'mcr.microsoft.com/playwright:v{staging.PLAYWRIGHT_VERSION}-noble@sha256:', dockerfile)
        staging.build_context(HERE.parents[1])

    def test_pg_crates_run_separately_report_failures_and_drop_test_database(self):
        staging = self.staging

        def postgres(args, **kwargs):
            if 'pg-tests' in args:
                return subprocess.CompletedProcess(args, 1 if args[-1] == 'oteryn-db' else 0,
                                                   stdout=b'test migrations::locks ... FAILED\n')
            return subprocess.CompletedProcess(args, 0, stdout=b'')

        with patch.object(staging, 'run', side_effect=postgres) as command:
            ok, lines = staging.pg_tests(self.root, ['oteryn-db', 'oteryn-web'], 'private', ['private'])
        self.assertFalse(ok)
        self.assertEqual(lines[:3], ['PG oteryn-db FAIL', '  migrations::locks', 'PG oteryn-web PASS'])
        commands = [entry.args[0] for entry in command.call_args_list]
        create_role = command.call_args_list[0].kwargs['data']
        self.assertIn(b'LOGIN CREATEDB', create_role)
        self.assertNotIn(b'portal_e2e_staging', create_role)
        self.assertTrue(all('browser-postgres' in item for item in commands if 'exec' in item))
        self.assertEqual([item[-1] for item in commands if 'dropdb' in item], [staging.TEST_DB] * 2)
        self.assertEqual([item[-3:] for item in commands if 'pg-tests' in item],
                         [['--locked', '-p', 'oteryn-db'], ['--locked', '-p', 'oteryn-web']])
        self.assertNotIn('private', repr(commands))
        self.assert_isolated(commands, 'oteryn-staging-qualification')

    def test_timeout_removes_only_the_named_test_container(self):
        staging = self.staging
        timeout = subprocess.TimeoutExpired(['docker'], 3600)
        with patch.object(staging, 'run', side_effect=[None, None, timeout, None, None]) as command, \
                staging.qualification_database(self.root):
            self.assertEqual(staging.playwright(self.root, '', []),
                             (False, ['Playwright timed out']))
        self.assertEqual(command.call_args_list[3].args[0],
                         ['docker', 'container', 'rm', '--force', 'oteryn-staging-qualification_browser_job'])
        self.assertEqual(command.call_args_list[4].args[0][-5:],
                         ['rm', '--stop', '--force', '--volumes', 'browser-postgres'])
        self.assert_isolated([item.args[0] for item in command.call_args_list],
                             'oteryn-staging-qualification')

    def test_deploy_rechecks_boundaries_before_replacement_and_saves_both_results(self):
        staging = self.staging
        parent = self.root / 'run'
        directory = parent / SHA
        directory.mkdir(parents=True)
        checkout = self.root / 'src' / SHA
        with patch.multiple(staging, qualify=DEFAULT, production_idle=DEFAULT, source=DEFAULT,
                            build_context=DEFAULT, require_capacity=DEFAULT, build=DEFAULT,
                            replace_stack=DEFAULT, playwright=DEFAULT, pg_tests=DEFAULT) as methods, \
                patch.object(staging, 'git', return_value='sample SQL'):
            sequence = Mock()
            for name, method in methods.items():
                sequence.attach_mock(method, name)
            methods['source'].return_value = checkout

            def run_browser(*args):
                with staging.deploy_lock():
                    self.assertEqual(staging.active_qualification(), SHA)
                return False, ['Playwright failed']

            methods['playwright'].side_effect = run_browser
            methods['pg_tests'].return_value = (True, ['PG oteryn-db PASS'])
            with staging.qualification_lock(), staging.deploy_lock() as lock, \
                    patch.object(staging, 'qualification_database', side_effect=lambda _: nullcontext()) as db:
                self.assertFalse(staging.deploy(directory, SHA, 'spec', ['oteryn-db'], lock))
                self.assertIsNone(staging.active_qualification())
            self.assertEqual(db.call_args_list, [call(directory), call(directory)])
        self.assertEqual([item[0] for item in sequence.mock_calls], [
            'qualify', 'source', 'build_context', 'require_capacity', 'production_idle',
            'build', 'qualify', 'production_idle', 'replace_stack', 'build_context',
            'build', 'playwright', 'build', 'pg_tests',
        ])
        self.assertEqual((directory / 'summary.txt').read_text(), 'Playwright failed\nPG oteryn-db PASS\n')
        self.assertEqual(json.loads((directory / 'status.json').read_text())['phase'], 'failed')

    def test_deploy_only_skips_test_suites(self):
        staging = self.staging
        parent = self.root / 'run'
        directory = parent / SHA
        directory.mkdir(parents=True)
        checkout = self.root / 'src' / SHA
        with patch.multiple(staging, qualify=DEFAULT, production_idle=DEFAULT, source=DEFAULT,
                            build_context=DEFAULT, require_capacity=DEFAULT, build=DEFAULT,
                            replace_stack=DEFAULT, playwright=DEFAULT, pg_tests=DEFAULT) as methods, \
                patch.object(staging, 'git', return_value='sample SQL') as git:
            sequence = Mock()
            for name, method in methods.items():
                sequence.attach_mock(method, name)
            methods['source'].return_value = checkout
            with staging.deploy_lock() as lock:
                self.assertTrue(staging.deploy(directory, SHA, staging.DEPLOY_ONLY, [], lock))
            methods['build_context'].assert_called_once_with(checkout, browser=False)
            methods['build'].assert_called_once_with(checkout, SHA, 'runtime')
            git.assert_called_once_with(checkout, 'show', f'{SHA}:{staging.SAMPLE_SQL}')
            self.assertEqual(methods['replace_stack'].call_args.args[-1], b'sample SQL')
        self.assertEqual([item[0] for item in sequence.mock_calls], [
            'qualify', 'source', 'build_context', 'require_capacity', 'production_idle',
            'build', 'qualify', 'production_idle', 'replace_stack',
        ])
        self.assertEqual((directory / 'summary.txt').read_text(), 'Deployed without test runs\n')
        self.assertEqual(json.loads((directory / 'status.json').read_text())['phase'], 'passed')

    def test_deploy_summary_redacts_all_test_credentials(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        credentials = [value for entry in staging.test_accounts().values() for value in entry.values()]
        with patch.multiple(staging, qualify=DEFAULT, production_idle=DEFAULT, source=DEFAULT,
                            build_context=DEFAULT, require_capacity=DEFAULT, build=DEFAULT), \
                patch.object(staging, 'git', return_value='sample SQL'), \
                patch.object(staging, 'replace_stack',
                             side_effect=staging.Refusal(' '.join(credentials))), \
                staging.deploy_lock() as lock:
            self.assertFalse(staging.deploy(directory, SHA, staging.DEPLOY_ONLY, [], lock))
        summary = (directory / 'summary.txt').read_text()
        self.assertFalse(any(value in summary for value in credentials))
        self.assertTrue(summary.startswith('[redacted] [redacted]'))

    def test_owner_install_documents_the_direct_host_cli(self):
        staging_section = (HERE / 'README.md').read_text().split('## Staging\n', 1)[1]
        self.assertIn('install -m 0755 deploy/oracle/staging-deploy.py /opt/oteryn-staging/', staging_section)
        self.assertIn('install -m 0644 deploy/oracle/staging.Dockerfile deploy/oracle/staging.compose.yml', staging_section)
        for action in ('deploy', 'status', 'logs'):
            self.assertIn('python3 /opt/oteryn-staging/staging-deploy.py ' + action, staging_section)

    def test_retention_removes_only_older_verified_tags_and_sources(self):
        staging = self.staging
        (self.root / 'run').mkdir()
        (self.root / 'src').mkdir()
        heads = [char * 40 for char in 'abcde']
        for index, sha in enumerate(heads):
            directory = self.root / 'run' / sha
            directory.mkdir()
            (self.root / 'src' / sha).mkdir()
            status = directory / 'status.json'
            status.touch()
            os.utime(status, (index + 1, index + 1))
        (self.root / 'run' / 'current').write_text(heads[1])
        (self.root / 'run' / 'qualifying').write_text(heads[0])
        with staging.qualification_lock(), patch.object(staging, 'run') as command:
            staging.retain(heads[-1])
            command.assert_not_called()
        with patch.object(staging, 'run', return_value=subprocess.CompletedProcess([], 0)) as command, \
                patch.object(staging, 'verify_image') as verify:
            staging.retain(heads[-1])
        images = [staging.image_tag(heads[0], target) for target in ('runtime', 'browser', 'builder')]
        commands = [entry.args[0] for entry in command.call_args_list]
        self.assertEqual([item[-1] for item in commands if 'rm' in item], images)
        self.assertEqual(verify.call_args_list, [call(image, heads[0]) for image in images])
        self.assertEqual(sorted(p.name for p in (self.root / 'src').iterdir()), heads[1:])
        self.assert_isolated(commands)


if __name__ == '__main__':
    unittest.main()
