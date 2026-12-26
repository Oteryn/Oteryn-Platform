"""Exercise the staging host boundary without building a portal or touching Oracle."""
import hashlib
import contextlib
import fcntl
import importlib.util
import io
import ipaddress
import json
import os
from pathlib import Path
from contextlib import nullcontext
import re
import select
import stat
import subprocess
import tarfile
import tempfile
import threading
import unittest
import uuid
from unittest.mock import DEFAULT, Mock, call, patch

HERE = Path(__file__).resolve().parent
SHA = 'a' * 40
NO_STORE = 'Store purchase off: no Game Store keys in character-services.env\n'


def load_helper(filename='staging-deploy'):
    spec = importlib.util.spec_from_file_location(filename.replace('-', '_'), HERE / f'{filename}.py')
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
        architecture = patch.object(self.staging, 'host_architecture', return_value='arm64')
        architecture.start()
        self.addCleanup(architecture.stop)
        # A test host unless a test says otherwise, whatever this machine holds.
        production = patch.object(self.staging, 'PRODUCTION_STATE', self.root / 'no-production-state')
        production.start()
        self.addCleanup(production.stop)

    def cli(self, argv, capture=False, *, ssh=False):
        with patch.object(self.staging.os, 'geteuid', return_value=0), \
                patch.dict(os.environ, {'OTERYN_STAGING_SSH': '1' if ssh else '0'}), \
                patch('sys.stdout', new=io.StringIO()) as output:
            code = self.staging.main(argv)
        return subprocess.CompletedProcess(argv, code, stdout=output.getvalue())

    def install_recipe(self):
        recipe = self.root / 'staging.Dockerfile'
        recipe.write_text('FROM scratch\n')
        return recipe

    def worker_boundaries(self):
        return patch.multiple(
            self.staging, qualify=DEFAULT, production_idle=DEFAULT, source=DEFAULT,
            build_context=DEFAULT, require_capacity=DEFAULT, build=DEFAULT, git=DEFAULT,
            browser_preflight=DEFAULT, replace_stack=DEFAULT, test_accounts=DEFAULT,
        )

    def serving(self, sha=SHA):
        # The worker boundaries stub replace_stack; mark the SHA as the ready stack.
        (self.root / 'run').mkdir(exist_ok=True)
        self.staging.write(self.root / 'run' / 'current', sha + '\n')
        return patch.object(self.staging, 'ready', return_value=True)

    def run_worker(self, *options, sha=SHA, ssh=False):
        # Queue through main, including a real fork, detach and inherited flock.
        child = []
        fork = os.fork

        def track_child():
            pid = fork()
            if pid:
                child.append(pid)
            return pid

        with patch.object(self.staging.os, 'fork', side_effect=track_child):
            result = self.cli(['deploy', sha, *options], ssh=ssh)
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(len(child), 1)
        _, status = os.waitpid(child[0], 0)
        return result, os.waitstatus_to_exitcode(status)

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
        for sha, phase in ((SHA, 'failed'), (other, 'building')):
            directory = self.root / 'run' / sha
            directory.mkdir(parents=True)
            staging.progress(directory, sha, phase)
            (directory / 'summary.txt').write_text(sha + '\n')
        staging.write(self.root / 'run' / 'latest', other + '\n')
        for command in ('status', 'logs'):
            with self.subTest(command=command), staging.deploy_lock(), \
                    patch.object(staging.os, 'geteuid', return_value=0), \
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
    def test_interrupted_qualification_unblocks_ssh_deploy(self):
        staging = self.staging
        adapter = load_helper('staging-ssh')
        other = 'b' * 40
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        staging.progress(directory, SHA, 'running Playwright')
        for name in ('latest', 'qualifying'):
            staging.write(directory.parent / name, SHA + '\n')

        def cli(argv, capture=False):
            if argv[0] == 'deploy':
                queued, exit_code = self.run_worker(*argv[2:], sha=argv[1], ssh=True)
                self.assertEqual(exit_code, 0)
                return queued
            with patch('sys.stdout', new=io.StringIO()) as output:
                return subprocess.CompletedProcess(argv, staging.main(argv), stdout=output.getvalue())

        command = {'SSH_ORIGINAL_COMMAND': f'deploy {other} --deploy-only'}
        with patch.object(adapter, 'cli', side_effect=cli), \
                patch.object(staging.os, 'geteuid', return_value=0):
            with staging.qualification_lock(), patch('sys.stderr', new=io.StringIO()), \
                    patch.object(staging.os, 'fork') as fork, \
                    patch.object(staging, 'production_idle') as idle:
                self.assertEqual(cli(['status']).returncode, 2)
                self.assertEqual(adapter.main(command), 75)
                fork.assert_not_called()
                idle.assert_not_called()

            status = cli(['status'])
            self.assertEqual(status.returncode, 1)
            self.assertEqual(json.loads(status.stdout.splitlines()[1]),
                             {'sha': SHA, 'phase': 'failed', 'reason': 'interrupted'})
            logs = cli(['logs', SHA])
            self.assertEqual(logs.returncode, 1)
            self.assertEqual(logs.stdout, 'running Playwright\ninterrupted\n')
            with self.worker_boundaries(), patch('sys.stdout', new=io.StringIO()):
                self.assertEqual(adapter.main(command), 0)
            self.assertEqual(staging.pointer('latest'), other)

    def test_workflow_preflight_waits_for_qualification_behind_newer_deploy(self):
        staging = self.staging
        adapter = load_helper('staging-ssh')
        newer = 'b' * 40
        candidate = 'c' * 40
        started_read, started_write = os.pipe()
        release_read, release_write = os.pipe()
        for fd in (started_read, started_write, release_read, release_write):
            self.addCleanup(os.close, fd)

        def qualify_in_worker(directory, checkout, sha, *args):
            if sha == SHA:
                os.write(started_write, b'1')
                os.read(release_read, 1)
            return True

        children = []
        real_fork = os.fork

        def fork():
            pid = real_fork()
            if pid:
                children.append(pid)
            return pid

        def cli(argv, capture=False):
            with patch('sys.stdout', new=io.StringIO()) as output:
                return subprocess.CompletedProcess(argv, staging.main(argv), stdout=output.getvalue())

        def host(command):
            return adapter.main({'SSH_ORIGINAL_COMMAND': command})

        def finish_worker():
            self.assertEqual(os.waitpid(children.pop(), 0)[1], 0)

        def replace_stack(directory, sha, *args, **kwargs):
            staging.write(self.root / 'run' / 'current', sha + '\n')

        with patch.multiple(staging, qualify=DEFAULT, production_idle=DEFAULT, source=DEFAULT,
                            build_context=DEFAULT, require_capacity=DEFAULT, build=DEFAULT,
                            browser_preflight=DEFAULT), \
                patch.object(staging, 'replace_stack', side_effect=replace_stack), \
                patch.object(staging, 'ready', return_value=True), \
                patch.object(adapter.time, 'sleep'), \
                patch.object(staging, 'git', return_value='sample SQL'), \
                patch.object(staging, 'configure', return_value=('', '', {}, [])), \
                patch.object(staging, 'run_qualification', side_effect=qualify_in_worker), \
                patch.object(staging.os, 'geteuid', return_value=0), \
                patch.object(staging.os, 'fork', side_effect=fork), \
                patch.object(adapter, 'cli', side_effect=cli), \
                patch('sys.stderr', new=io.StringIO()) as errors:
            try:
                # The SSH deploy waits for its attempt, so the owner starts this qualification.
                self.assertEqual(cli(['deploy', SHA, '--full-suite']).returncode, 0)
                self.assertTrue(select.select([started_read], [], [], 5)[0])
                self.assertEqual(os.read(started_read, 1), b'1')
                # The owner deploys directly while the first worker holds qualification.
                self.assertEqual(cli(['deploy', newer, '--deploy-only']).returncode, 0)
                finish_worker()
                self.assertEqual(staging.pointer('latest'), newer)
                self.assertEqual(host(f'status {newer}'), 0)
                self.assertEqual(host('logs'), 0)
                self.assertEqual(host('status'), 2)
                status = cli(['status']).stdout.splitlines()
                self.assertEqual(json.loads(status[1])['sha'], SHA)
                self.assertEqual(host(f'deploy {candidate} --full-suite'), 75)
                self.assertIn(f'deploy of {SHA} is still pending', errors.getvalue())
                self.assertFalse((self.root / 'run' / candidate).exists())
                self.assertEqual(host(f'deploy {SHA} --full-suite'), 1)
                self.assertEqual(cli(['deploy', SHA, '--deploy-only']).returncode, 1)
                self.assertEqual(staging.pointer('latest'), newer)
                self.assertEqual(host(f'status {SHA}'), 2)
            finally:
                os.write(release_write, b'1')
                while children:
                    finish_worker()

            self.assertEqual(host('status'), 0)
            self.assertEqual(host(f'logs {SHA}'), 0)
            # The newer deploy-only run replaced the qualified stack.
            self.assertEqual(host(f'status {SHA}'), 1)
            self.assertEqual(host(f'deploy {candidate} --full-suite'), 0)
            finish_worker()
            self.assertEqual(host(f'status {candidate}'), 0)
            self.assertEqual(host(f'logs {candidate}'), 0)
            self.assertEqual(staging.pointer('latest'), candidate)
            receipt = json.loads((self.root / 'run' / candidate / 'status.json').read_text())
            self.assertEqual({key: receipt[key] for key in ('sha', 'phase', 'mode')},
                             {'sha': candidate, 'phase': 'passed', 'mode': 'qualification'})

    def test_bare_status_waits_for_held_slots_at_receipt_boundaries(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        with patch.object(staging.os, 'geteuid', return_value=0), \
                patch('sys.stdout', new=io.StringIO()) as output:
            self.assertEqual(staging.main(['status']), 2)
            self.assertEqual(output.getvalue(), 'No staging deployment\n')
            for lock in (staging.deploy_lock, staging.qualification_lock):
                with self.subTest(lock=lock.__name__, receipt='missing'), lock():
                    output.seek(0)
                    output.truncate()
                    self.assertEqual(staging.main(['status']), 2)
                    self.assertNotIn('No staging deployment', output.getvalue().splitlines())
            staging.progress(directory, SHA, 'passed')
            staging.write(directory.parent / 'latest', SHA + '\n')
            for lock in (staging.deploy_lock, staging.qualification_lock):
                with self.subTest(lock=lock.__name__, receipt='passed'), lock():
                    self.assertEqual(staging.main(['status']), 2)
                    with self.serving():
                        self.assertEqual(staging.main(['status', SHA]), 0)
                    self.assertEqual(staging.main(['logs']), 0)
            # A restored pointer without a lock cannot make a completed run pending.
            staging.write(directory.parent / 'qualifying', SHA + '\n')
            self.assertEqual(staging.main(['status']), 0)

    def test_logs_reconcile_abandoned_run_during_other_qualification(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        other = 'b' * 40
        other_directory = directory.with_name(other)
        other_directory.mkdir()
        staging.progress(directory, SHA, 'queued')
        staging.progress(other_directory, other, 'running Playwright')
        staging.write(directory.parent / 'qualifying', other + '\n')
        with staging.qualification_lock(), patch('sys.stdout', new=io.StringIO()) as output:
            self.assertEqual(staging.observe('logs', SHA), 1)
            self.assertEqual(output.getvalue(), 'queued\ninterrupted\n')
            self.assertEqual(staging.observe('status', other), 2)

    def test_status_and_logs_do_not_refuse_a_concurrent_owner_launch(self):
        staging = self.staging
        other = 'b' * 40
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        staging.progress(directory, SHA, 'running Playwright')
        staging.write(directory.parent / 'qualifying', SHA + '\n')
        qualifier = staging.active_qualification
        for command in ('status', 'logs'):
            with self.subTest(command=command):
                polling, launching, finished, resume = (threading.Event() for _ in range(4))
                codes = {}

                def probe():
                    if threading.current_thread() is observer:
                        polling.set()
                        self.assertTrue(resume.wait(5))
                    return qualifier()

                def launch():
                    codes['deploy'] = staging.main(['deploy', other, '--deploy-only'])
                    finished.set()

                observer = threading.Thread(target=lambda: codes.update(poll=staging.main([command, SHA])))
                launcher = threading.Thread(target=launch)
                with staging.qualification_lock(), patch.object(staging, 'active_qualification', probe), \
                        patch.object(staging.os, 'geteuid', return_value=0), \
                        patch.object(staging.os, 'fork', return_value=123), \
                        patch.object(staging, 'production_idle', side_effect=launching.set), \
                        patch('sys.stdout', new=io.StringIO()), patch('sys.stderr', new=io.StringIO()):
                    observer.start()
                    try:
                        self.assertTrue(polling.wait(5))
                        launcher.start()
                        self.assertTrue(launching.wait(5))
                        finished.wait(0.1)
                    finally:
                        resume.set()
                        observer.join(5)
                        if launcher.ident is not None:
                            launcher.join(5)
                self.assertEqual(codes, {'poll': 2, 'deploy': 0})
                self.assertEqual(staging.pointer('latest'), other)

    def test_incomplete_launch_is_collected_by_both_worker_modes(self):
        staging = self.staging
        orphan = 'b' * 40
        for options in (('--deploy-only',), ('--full-suite',)):
            with self.subTest(options=options):
                incomplete = self.root / 'run' / orphan
                incomplete.mkdir(parents=True, exist_ok=True)
                # A killed launcher can leave an unpublished temporary file.
                (incomplete / 'tmp_unpublished').write_text('queued')

                def docker(argv, **kwargs):
                    if kwargs.get('output'):
                        return ''
                    return subprocess.CompletedProcess(argv, 1)

                with self.worker_boundaries(), patch.object(staging, 'run', side_effect=docker), \
                        patch.object(staging, 'playwright', return_value=(True, ['Browser passed'])), \
                        patch.object(staging, 'qualification_database', side_effect=lambda _: nullcontext()):
                    _, exit_code = self.run_worker(*options)
                self.assertFalse(incomplete.exists())
                self.assertEqual(exit_code, 0)
                with self.serving():
                    status = self.cli(['status', SHA])
                self.assertEqual(status.returncode, 0, status.stdout)
                expected = 'Deployed without test runs' if options == ('--deploy-only',) else 'Browser passed'
                self.assertIn(expected, status.stdout)

    def test_worker_restart_removes_only_abandoned_browser_and_pg_jobs(self):
        staging = self.staging
        jobs = self.root / 'jobs'
        jobs.mkdir()
        for service in ('browser', 'pg-tests'):
            with self.subTest(service=service):
                dead_job = jobs / f'oteryn-staging-qualification_{service}_job'
                unrelated = jobs / f'production_{service}_job'
                unrelated.touch()
                job_id = 'a' * 64
                interrupt = True

                def docker(argv, **kwargs):
                    if argv[:2] == ['docker', 'ps']:
                        if dead_job.exists() and f'name=^/{dead_job.name}$' in argv:
                            self.assertIn('label=com.docker.compose.project=oteryn-staging-qualification', argv)
                            self.assertIn(f'label=com.docker.compose.service={service}', argv)
                            return job_id + '\n'
                        return ''
                    if argv[:3] == ['docker', 'container', 'rm']:
                        self.assertEqual(argv, ['docker', 'container', 'rm', '--force', job_id])
                        dead_job.unlink()
                        # The browser can also finish and auto-remove before Docker receives rm.
                        return subprocess.CompletedProcess(argv, int(service == 'browser'))
                    if '--name' in argv:
                        name = argv[argv.index('--name') + 1]
                        if name == dead_job.name:
                            if dead_job.exists():
                                return subprocess.CompletedProcess(argv, 1, stdout=b'')
                            if interrupt:
                                dead_job.touch()
                                os._exit(86)
                        report = {'stats': {'expected': 1, 'unexpected': 0, 'flaky': 0, 'skipped': 0},
                                  'suites': [], 'errors': [], 'ledgerFiles': 1}
                        output = json.dumps(report).encode() if name.endswith('_browser_job') else b''
                        return subprocess.CompletedProcess(argv, 0, stdout=output)
                    return subprocess.CompletedProcess(argv, 0, stdout=b'')

                with self.worker_boundaries(), patch.object(staging, 'run', side_effect=docker):
                    _, exit_code = self.run_worker('--full-suite', '--pg-tests', 'oteryn-db')
                self.assertEqual(exit_code, 86)
                self.assertTrue(dead_job.exists())
                self.assertEqual(self.cli(['status']).returncode, 1)

                interrupt = False
                with self.worker_boundaries(), patch.object(staging, 'run', side_effect=docker):
                    _, exit_code = self.run_worker('--full-suite', '--pg-tests', 'oteryn-db')
                self.assertEqual(exit_code, 0)
                self.assertFalse(dead_job.exists())
                self.assertTrue(unrelated.exists())
                self.assertEqual(self.cli(['status']).returncode, 0)

    def test_qualification_refuses_to_reuse_a_job_docker_cannot_remove(self):
        staging = self.staging
        job_id = 'a' * 64

        def docker(argv, **kwargs):
            if argv[:2] == ['docker', 'ps']:
                return job_id + '\n'
            self.assertEqual(argv, ['docker', 'container', 'rm', '--force', job_id])
            return subprocess.CompletedProcess(argv, 1)

        with self.worker_boundaries(), patch.object(staging, 'run', side_effect=docker):
            _, exit_code = self.run_worker('--full-suite')
        self.assertEqual(exit_code, 1)
        logs = self.cli(['logs', SHA])
        self.assertEqual(logs.returncode, 1)
        self.assertIn('could not remove abandoned staging browser job', logs.stdout)
        self.assertNotIn('running Playwright', logs.stdout)

    def test_workflow_cannot_pass_an_interrupted_qualification_using_a_same_sha_retry(self):
        staging = self.staging
        adapter = load_helper('staging-ssh')
        retried = False

        def host_cli(argv, capture=False):
            nonlocal retried
            if argv[0] == 'deploy':
                queued, exit_code = self.run_worker(*argv[2:], ssh=True)
                self.assertEqual(exit_code, 86)
                return queued
            if len(argv) == 2 and not retried:
                retried = True
                _, exit_code = self.run_worker('--deploy-only')
                self.assertEqual(exit_code, 0)
            result = self.cli(argv, ssh=True)
            if not capture:
                print(result.stdout, end='')
            return result

        with self.worker_boundaries(), patch.object(staging, 'run', return_value=''), \
                patch.object(staging, 'qualification_database', side_effect=lambda _: nullcontext()), \
                patch.object(staging, 'playwright', side_effect=lambda *_: os._exit(86)), \
                patch.object(adapter, 'cli', side_effect=host_cli), patch('sys.stdout', new=io.StringIO()) as out:
            # This is the workflow's set -e launch and SHA-only follow-up protocol.
            code = adapter.main({'SSH_ORIGINAL_COMMAND': f'deploy {SHA} --full-suite'})
            if code == 0:
                code = adapter.main({'SSH_ORIGINAL_COMMAND': f'status {SHA}'})
            self.assertEqual(code, 1)
            self.assertRegex(out.getvalue(), r'\AStaging deployment queued for [0-9a-f.]+\n'
                                             r'Staging attempt [0-9a-f.]+ qualification failed\n\Z')
            for command in ('status', 'logs'):
                self.assertEqual(adapter.main({'SSH_ORIGINAL_COMMAND': f'{command} {SHA}'}), 1)
            self.assertIn('interrupted', out.getvalue())
            self.assertNotIn('Deployed without test runs', out.getvalue())
        with self.serving():
            latest = self.cli(['status', SHA])
        self.assertEqual(latest.returncode, 0)
        self.assertIn('Deployed without test runs', latest.stdout)

    def test_workflow_followup_keeps_the_successful_ssh_attempt_after_owner_retry(self):
        staging = self.staging
        adapter = load_helper('staging-ssh')

        def host_cli(argv, capture=False):
            if argv[0] == 'deploy':
                queued, exit_code = self.run_worker(*argv[2:], ssh=True)
                self.assertEqual(exit_code, 0)
                _, exit_code = self.run_worker('--deploy-only')
                self.assertEqual(exit_code, 0)
                return queued
            result = self.cli(argv, ssh=True)
            if not capture:
                print(result.stdout, end='')
            return result

        with self.worker_boundaries(), patch.object(staging, 'run', return_value=''), \
                patch.object(staging, 'qualification_database', side_effect=lambda _: nullcontext()), \
                patch.object(staging, 'playwright', return_value=(True, ['Playwright result'])), \
                patch.object(adapter, 'cli', side_effect=host_cli), self.serving():
            for command in (f'deploy {SHA} --full-suite', f'status {SHA}', f'logs {SHA}'):
                with patch('sys.stdout', new=io.StringIO()) as out:
                    self.assertEqual(adapter.main({'SSH_ORIGINAL_COMMAND': command}), 0)
                    if command.startswith('deploy '):
                        # Host deploy reports receipt fields; the follow-up reads carry the log.
                        self.assertRegex(out.getvalue(), r'\AStaging deployment queued for [0-9a-f.]+\n'
                                                         r'Staging attempt [0-9a-f.]+ qualification passed\n\Z')
                    else:
                        self.assertIn('Playwright result', out.getvalue())
                    self.assertNotIn('Deployed without test runs', out.getvalue())
        self.assertIn('Deployed without test runs', self.cli(['logs', SHA]).stdout)

    def test_interruption_uses_predecessor_terminal_phase_after_restart(self):
        staging = self.staging
        parent = self.root / 'run'
        for index, legacy_phase in enumerate(('running Playwright', 'interrupted')):
            sha = 'ab'[index] * 40
            with self.subTest(initial_phase=legacy_phase):
                directory = parent / sha
                directory.mkdir(parents=True)
                staging.progress(directory, sha, legacy_phase)
                staging.write(parent / 'latest', sha + '\n')
                staging.write(parent / 'qualifying', sha + '\n')
                self.assertEqual(self.cli(['status']).returncode, 1)
                self.assertEqual(self.cli(['logs', sha]).returncode, 1)
                self.assertEqual((directory / 'progress.log').read_text().splitlines().count('interrupted'), 1)
                record = json.loads((directory / 'status.json').read_text())
                # d7fb7ab4 observe() uses this exit-code mapping.
                self.assertEqual({'passed': 0, 'failed': 1}.get(record['phase'], 2), 1)
                self.assertEqual(record['reason'], 'interrupted')

    def test_terminal_receipt_repairs_the_legacy_projection_after_worker_exit(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        write = staging.write

        def interrupted_write(path, content):
            if path == directory / 'status.json' and json.loads(content)['phase'] == 'passed':
                os._exit(86)
            write(path, content)

        with self.worker_boundaries(), patch.object(staging, 'write', side_effect=interrupted_write):
            queued, exit_code = self.run_worker('--deploy-only')
        self.assertEqual(exit_code, 86)
        selector = queued.stdout.split()[-1]
        legacy = directory / 'status.json'
        self.assertNotEqual(json.loads(legacy.read_text())['phase'], 'passed')
        for command in ('logs', 'status', 'logs'):
            with self.serving():
                receipt = self.cli([command, selector])
            self.assertEqual(receipt.returncode, 0, receipt.stdout)
            self.assertIn('Deployed without test runs', receipt.stdout)
        self.assertEqual(json.loads(legacy.read_text())['phase'], 'passed')
        self.assertEqual((directory / 'progress.log').read_text().splitlines().count('passed'), 1)

    def test_receipt_selectors_refuse_bad_input_and_missing_attempts(self):
        staging = self.staging
        for command in ('status', 'logs'):
            with self.subTest(command=command), patch('sys.stderr', new=io.StringIO()), \
                    patch.object(staging, 'observe') as observe:
                with self.assertRaises(SystemExit):
                    self.cli([command, SHA + '/../current'])
                with patch.object(staging.os, 'geteuid', return_value=1001):
                    try:
                        code = staging.main([command, f'{SHA}.{"1" * 32}'])
                    except SystemExit as error:
                        code = error.code
                    self.assertEqual(code, 1)
                observe.assert_not_called()
            with self.subTest(command=command, receipt='missing'), patch('sys.stderr', new=io.StringIO()):
                try:
                    code = self.cli([command, f'{SHA}.{"1" * 32}']).returncode
                except SystemExit as error:
                    code = error.code
                self.assertEqual(code, 3)

    def test_sha_only_ssh_reads_require_a_bound_attempt(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        attempt = '1' * 32
        staging.attempt_directory(directory, attempt).mkdir(parents=True)
        staging.progress(directory, SHA, 'passed', {'attempt': attempt, 'mode': 'deploy-only'})
        staging.write(directory.parent / 'latest', SHA + '\n')
        for command in ('status', 'logs'):
            with self.subTest(command=command), self.serving():
                self.assertEqual(self.cli([command, SHA]).returncode, 0)
                self.assertEqual(self.cli([command], ssh=True).returncode, 0)
                self.assertEqual(self.cli([command, f'{SHA}.{attempt}'], ssh=True).returncode, 0)
                missing = self.cli([command, SHA], ssh=True)
                self.assertEqual(missing.returncode, 2)
                self.assertNotIn('passed', missing.stdout)
                marker = directory / 'ssh-attempt'
                marker.write_text('../current\n')
                with patch('sys.stderr', new=io.StringIO()) as error:
                    self.assertEqual(self.cli([command, SHA], ssh=True).returncode, 1)
                    self.assertIn('invalid staging attempt pointer', error.getvalue())
                marker.write_text('2' * 32 + '\n')
                self.assertEqual(self.cli([command, SHA], ssh=True).returncode, 3)
                marker.unlink()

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
        self.install_recipe()
        dockerfile = (HERE / 'staging.Dockerfile').read_text()
        for cache in ('oteryn-staging-cargo-registry', 'oteryn-staging-target'):
            self.assertIn('id=' + cache + ',', dockerfile)
        self.assertIn('ARG CARGO_BUILD_JOBS=2', dockerfile)
        self.assertIn('FROM sources AS builder\n', dockerfile)
        with patch.object(staging, 'run', side_effect=[
            '', json.dumps([{'Id': 'sha256:' + 'c' * 64, 'Architecture': 'arm64',
                             'Config': {'Labels': {staging.REVISION: SHA}}}]), '',
        ]) as run:
            (self.root / 'run' / SHA).mkdir(parents=True)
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

    def test_deploy_replaces_staging_only_with_the_image_it_built(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        evidence = directory / staging.BUILD_EVIDENCE
        recipe = self.install_recipe()
        original = recipe.read_bytes()
        retained = 'b' * 40
        mismatch = 'staging image differs from its build evidence'
        missing = 'staging build evidence is missing or unreadable'
        unreachable = 'staging image could not be inspected'

        def rebuild(image):
            image['Id'] = 'sha256:' + 'd' * 64

        def relabel(image):
            image['Config']['Labels'][staging.RECIPE] = 'd' * 64

        def unlabel(image):
            del image['Config']['Labels'][staging.RECIPE]

        def other_revision(image):
            image['Config']['Labels'][staging.REVISION] = retained

        cases = (
            ('success', lambda image: None, None),
            ('retagged image', rebuild, mismatch),
            ('other recipe label', relabel, mismatch),
            ('no recipe label', unlabel, mismatch),
            ('other source', other_revision, 'staging image provenance differs'),
            ('recipe replaced', lambda image: recipe.write_text('FROM scratch AS other\n'), mismatch),
            ('recipe missing', lambda image: recipe.unlink(), missing),
            ('evidence missing', lambda image: evidence.unlink(), missing),
            ('evidence malformed', lambda image: evidence.write_text('{'), missing),
            ('evidence incomplete', lambda image: evidence.write_text('{}'), mismatch),
            ('evidence not an object', lambda image: evidence.write_text('[]'), mismatch),
            ('image removed', lambda image: image.update(error=subprocess.CalledProcessError(1, 'docker')),
             unreachable),
            ('daemon timeout', lambda image: image.update(error=subprocess.TimeoutExpired('docker', 1)),
             unreachable),
            ('image without an ID', lambda image: image.pop('Id'), unreachable),
        )
        for name, change, refusal in cases:
            with self.subTest(name=name):
                staging.write(directory.parent / 'current', retained + '\n')
                recipe.write_bytes(original)
                evidence.unlink(missing_ok=True)
                image = {}

                def run(args, **kwargs):
                    if args[:2] == ['docker', 'build']:
                        labels = [args[i + 1] for i, arg in enumerate(args) if arg == '--label']
                        image.update(Id='sha256:' + 'c' * 64, Architecture='arm64',
                                     Config={'Labels': dict(label.split('=', 1) for label in labels)})
                    elif args[:3] == ['docker', 'image', 'inspect']:
                        if 'error' in image:
                            raise image['error']
                        return json.dumps([image])

                def compose(path, *args, **kwargs):
                    # The tag, recipe or evidence changes after the build, before the replacement.
                    if args[-2:] == ('portal-public', 'check-image'):
                        change(image)

                with patch.multiple(staging, qualify=DEFAULT, production_idle=DEFAULT, source=DEFAULT,
                                    build_context=DEFAULT, require_capacity=DEFAULT, retain=DEFAULT,
                                    replace_live_stack=DEFAULT) as methods, \
                        patch.object(staging, 'git', return_value='sample SQL'), \
                        patch.object(staging, 'configure', return_value=('', '', {}, [])), \
                        patch.object(staging, 'tunnel_environment', return_value={}), \
                        patch.object(staging, 'compose', side_effect=compose) as composed, \
                        patch.object(staging, 'run', side_effect=run), \
                        staging.deploy_lock() as lock:
                    methods['source'].return_value = self.root / 'src' / SHA
                    self.assertEqual(staging.deploy(directory, SHA, staging.DEPLOY_ONLY, [], lock),
                                     refusal is None)
                self.assertEqual((directory / 'summary.txt').read_text(),
                                 (refusal or 'Deployed without test runs') + '\n')
                if refusal:
                    methods['replace_live_stack'].assert_not_called()
                    self.assertNotIn('down', [entry.args[1] for entry in composed.call_args_list])
                    self.assertEqual(staging.pointer('current'), retained)
                else:
                    methods['replace_live_stack'].assert_called_once()
                    self.assertEqual(json.loads(evidence.read_text()), {
                        'source_sha': SHA, 'recipe_sha256': hashlib.sha256(original).hexdigest(),
                        'image_id': 'sha256:' + 'c' * 64})

    def published_host(self, content=None):
        staging = self.staging
        content = {'portal_image': staging.PORTAL_IMAGE} if content is None else content
        (self.root / staging.HOST_FILE).write_text(json.dumps(content))
        real = os.fstat
        read = staging.read_host_file

        def as_root_file():
            def fstat(fd):
                return Mock(st_mode=stat.S_IFREG | 0o644, st_uid=0, st_gid=0, st_size=real(fd).st_size)
            with patch.object(staging.os, 'fstat', side_effect=fstat):
                return read()

        return patch.object(staging, 'read_host_file', side_effect=as_root_file)

    def published_docker(self, *, pull=0, local=True, fail_check=False, **change):
        """A fake Docker holding, when local, one image under the published name."""
        staging = self.staging
        reference = f'{staging.PORTAL_IMAGE}:{SHA}'
        info = {'Id': 'sha256:' + 'e' * 64, 'Os': 'linux', 'Architecture': 'arm64',
                'RepoDigests': [f'{staging.PORTAL_IMAGE}@sha256:' + 'f' * 64],
                'Config': {'Labels': {staging.REVISION: SHA}}} | change
        commands, tags = [], {reference: info} if local else {}

        def run(args, **kwargs):
            commands.append(args)
            if args[:2] == ['docker', 'pull']:
                if isinstance(pull, Exception):
                    raise pull
                return subprocess.CompletedProcess(args, pull)
            if args[:2] == ['docker', 'build']:
                labels = [args[i + 1] for i, arg in enumerate(args) if arg == '--label']
                tags[args[args.index('-t') + 1]] = {
                    'Id': 'sha256:' + 'c' * 64, 'Architecture': 'arm64',
                    'Config': {'Labels': dict(label.split('=', 1) for label in labels)}}
            if args[:2] == ['docker', 'tag']:
                tags[args[3]] = info
            if args[:3] == ['docker', 'image', 'inspect']:
                found = tags.get(args[3])
                if not kwargs.get('check', True):
                    return subprocess.CompletedProcess(args, 0 if found else 1,
                                                       stdout=json.dumps([found]).encode())
                return json.dumps([found])
            if args[-1] == 'check-image' and fail_check:
                raise subprocess.CalledProcessError(1, 'docker')
            return subprocess.CompletedProcess(args, 0)

        self.commands, self.tags, self.published = commands, tags, info
        return patch.object(staging, 'run', side_effect=run)

    def build_published(self, host=None, **docker):
        staging = self.staging
        self.install_recipe()
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True, exist_ok=True)
        (directory / staging.BUILD_EVIDENCE).unlink(missing_ok=True)
        with self.published_host(host), self.published_docker(**docker):
            staging.build(self.root / 'src' / SHA, SHA, 'runtime')
        return directory

    def built(self):
        return [args for args in self.commands if args[:2] == ['docker', 'build']]

    def test_published_portal_image_is_checked_tagged_and_recorded(self):
        staging = self.staging
        for pull, suffix in ((0, ''), (1, ' (pull failed, local copy used)'),
                             (subprocess.TimeoutExpired('docker', 1), ' (pull failed, local copy used)')):
            with self.subTest(pull=pull):
                directory = self.build_published(pull=pull)
                self.assertFalse(self.built())
                self.assertEqual(self.commands[0], ['docker', 'pull', f'{staging.PORTAL_IMAGE}:{SHA}'])
                check, tag = (next(args for args in self.commands if word in args)
                              for word in ('check-image', 'tag'))
                self.assertEqual(check[-2:], [self.published['Id'], 'check-image'])
                self.assertEqual(tag, ['docker', 'tag', self.published['Id'], staging.image_tag(SHA)])
                self.assertLess(self.commands.index(check), self.commands.index(tag))
                self.assertEqual(json.loads((directory / staging.BUILD_EVIDENCE).read_text()), {
                    'source_sha': SHA, 'source': staging.PORTAL_IMAGE,
                    'repo_digest': self.published['RepoDigests'][0], 'image_id': self.published['Id']})
                self.assertEqual((directory / staging.PORTAL_IMAGE_STATUS).read_text(),
                                 f'Portal image taken from {staging.PORTAL_IMAGE}{suffix}\n')
                self.assert_isolated(self.commands)
        with self.published_docker():
            self.tags[staging.image_tag(SHA)] = self.published
            staging.verify_build(directory, SHA)
            self.published['Id'] = 'sha256:' + 'd' * 64
            with self.assertRaisesRegex(staging.Refusal, 'differs from its build evidence'):
                staging.verify_build(directory, SHA)

    def test_missing_published_portal_image_is_built_on_the_host(self):
        staging = self.staging
        for pull in (1, subprocess.TimeoutExpired('docker', 1)):
            with self.subTest(pull=pull):
                directory = self.build_published(pull=pull, local=False)
                self.assertEqual(len(self.built()), 1)
                self.assertEqual((directory / staging.PORTAL_IMAGE_STATUS).read_text(),
                                 'Published portal image unavailable, building on this host\n')
                self.assertIn('recipe_sha256', json.loads((directory / staging.BUILD_EVIDENCE).read_text()))

    def test_published_portal_image_with_wrong_provenance_is_refused_not_rebuilt(self):
        staging = self.staging
        for name, change in (
            ('revision', {'Config': {'Labels': {staging.REVISION: 'b' * 40}}}),
            ('no label', {'Config': {'Labels': None}}),
            ('architecture', {'Architecture': 'amd64'}), ('system', {'Os': 'windows'}),
            ('check-image', {'fail_check': True}),
        ):
            for pull in (0, 1):
                with self.subTest(name=name, pull=pull):
                    with self.assertRaisesRegex(staging.Refusal, 'published portal image'):
                        self.build_published(pull=pull, **change)
                    self.assertFalse(self.built())
                    self.assertNotIn('tag', [args[1] for args in self.commands])
                    self.assertFalse((self.root / 'run' / SHA / staging.BUILD_EVIDENCE).exists())

    def test_portal_image_is_optional_and_only_the_published_name(self):
        staging = self.staging
        directory = self.build_published(host={})
        self.assertEqual(len(self.built()), 1)
        self.assertNotIn('pull', [args[1] for args in self.commands])
        self.assertFalse((directory / staging.PORTAL_IMAGE_STATUS).exists())
        for value in ('', None, True, 'ghcr.io/oteryn/oteryn-full-stack-game',
                      f'{staging.PORTAL_IMAGE}:latest', 'ghcr.io/other/oteryn-full-stack-portal'):
            with self.subTest(value=value):
                with self.assertRaisesRegex(staging.Refusal, 'portal_image can only be'):
                    self.build_published(host={'portal_image': value})
                self.assertFalse(self.commands)

    def test_portal_image_is_refused_on_the_production_host(self):
        staging = self.staging
        production = self.root / 'production-state'
        production.mkdir()
        with patch.object(staging, 'PRODUCTION_STATE', production):
            with self.assertRaisesRegex(staging.Refusal, 'portal_image is for a test host'):
                self.build_published(host={'portal_image': staging.PORTAL_IMAGE})
            self.assertFalse(self.commands)
            self.build_published(host={})
            self.assertEqual(len(self.built()), 1)

    def test_deploy_summary_says_where_the_portal_image_came_from(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        self.install_recipe()
        with self.published_host(), self.published_docker(pull=1, local=False), \
                patch.multiple(staging, qualify=DEFAULT, production_idle=DEFAULT, source=DEFAULT,
                               build_context=DEFAULT, require_capacity=DEFAULT, retain=DEFAULT,
                               replace_stack=DEFAULT) as methods, \
                patch.object(staging, 'git', return_value='sample SQL'), \
                patch.object(staging, 'configure', return_value=('', '', {}, [])), \
                staging.deploy_lock() as lock:
            methods['source'].return_value = self.root / 'src' / SHA
            self.assertTrue(staging.deploy(directory, SHA, staging.DEPLOY_ONLY, [], lock))
        self.assertEqual((directory / 'summary.txt').read_text(),
                         'Published portal image unavailable, building on this host\n'
                         'Deployed without test runs\n')

    def test_deploy_replaces_staging_with_a_published_image(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        self.install_recipe()
        with self.published_host(), self.published_docker(), \
                patch.multiple(staging, qualify=DEFAULT, production_idle=DEFAULT, source=DEFAULT,
                               build_context=DEFAULT, require_capacity=DEFAULT, retain=DEFAULT,
                               replace_live_stack=DEFAULT) as methods, \
                patch.object(staging, 'git', return_value='sample SQL'), \
                patch.object(staging, 'configure', return_value=('', '', {}, [])), \
                patch.object(staging, 'tunnel_environment', return_value={}), \
                staging.deploy_lock() as lock:
            methods['source'].return_value = self.root / 'src' / SHA
            self.assertTrue(staging.deploy(directory, SHA, staging.DEPLOY_ONLY, [], lock))
        methods['replace_live_stack'].assert_called_once()
        self.assertFalse(self.built())
        self.assertEqual((directory / 'summary.txt').read_text(),
                         f'Portal image taken from {staging.PORTAL_IMAGE}\n'
                         'Deployed without test runs\n')

    def test_retention_also_drops_the_published_name_of_a_pruned_run(self):
        staging = self.staging
        heads = [digit * 40 for digit in '1234']
        for number, sha in enumerate(heads):
            directory = self.root / 'run' / sha
            directory.mkdir(parents=True)
            (directory / 'status.json').write_text('{}')
            os.utime(directory / 'status.json', ns=(number, number))
        # No evidence names the published image: the pull can precede a failed deploy.
        removed = []

        def run(args, **kwargs):
            if args[:3] == ['docker', 'image', 'rm']:
                removed.append(args[-1])
            return subprocess.CompletedProcess(args, 0 if args[-1] == f'{staging.PORTAL_IMAGE}:{heads[0]}' else 1)

        with patch.object(staging, 'run', side_effect=run):
            staging.retain(heads[-1])
        self.assertEqual(removed, [f'{staging.PORTAL_IMAGE}:{heads[0]}'])

    def test_release_build_stage_has_compile_time_static_assets(self):
        dockerfile = (HERE / 'staging.Dockerfile').read_text()
        sources = dockerfile.split(' AS sources\n')[1].split('\nFROM ')[0]
        self.assertIn('COPY static ./static\n', sources)
        self.assertIn('FROM sources AS build\n', dockerfile)
        calendar = (HERE.parents[1] / 'portal-rs/crates/content/src/events/web/calendar.rs').read_text()
        self.assertIn('static/css/events-calendar.css', calendar)
        self.assertTrue((HERE.parents[1] / 'portal-rs/static/css/events-calendar.css').is_file())

    def test_browser_image_exposes_the_atlas_at_the_local_launcher_path(self):
        dockerfile = (HERE / 'staging.Dockerfile').read_text()
        _, browser = dockerfile.split(' AS browser\n')
        self.assertIn('COPY --from=runtime /app /app', browser)
        self.assertIn('COPY --from=runtime /app/staging-atlas /workspace/test-support/staging-atlas', browser)
        launcher = (HERE.parents[1] / 'portal-rs/e2e/local.mjs').read_text()
        self.assertIn("path.join(root,'test-support','staging-atlas')", launcher)
        self.assertTrue((HERE.parents[1] / 'portal-rs/test-support/staging-atlas').is_dir())

    def test_browser_build_copies_candidate_hunt_contract_and_refuses_missing_or_symlinked_input(self):
        staging = self.staging
        self.install_recipe()
        name = 'OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md'
        checkout = self.root / 'src' / SHA
        e2e = checkout / 'portal-rs/e2e'
        e2e.mkdir(parents=True)
        (e2e.parent / 'Cargo.lock').write_text('package = []\n')
        (e2e / 'package-lock.json').write_bytes(
            (HERE.parents[1] / 'portal-rs/e2e/package-lock.json').read_bytes())
        contracts = checkout / 'docs/contracts'
        (contracts / 'fixtures').mkdir(parents=True)
        contract = contracts / name
        original = HERE.parents[1] / 'docs/contracts' / name
        staging.build_context(checkout, browser=False)
        with patch.object(staging, 'progress'), patch.object(staging, 'verify_image'), \
                patch.object(staging, 'qualification_database', return_value=nullcontext()), \
                patch.object(staging, 'playwright', return_value=(True, [])) as playwright, \
                patch.object(staging, 'remove_abandoned_jobs'), \
                patch.object(staging, 'run') as run:
            # The browser image is built and checked before the stack is replaced.
            with self.assertRaisesRegex(staging.Refusal, 'hunt journal contract is missing'):
                staging.build_browser(self.root, checkout, SHA, [])
            contract.symlink_to(original)
            with self.assertRaisesRegex(staging.Refusal, 'must be within the checkout'):
                staging.build_browser(self.root, checkout, SHA, [])
            run.assert_not_called()
            playwright.assert_not_called()
            contract.unlink()
            contract.write_bytes(original.read_bytes())
            for spec in ('', 'specs/gap-45.spec.mjs'):
                with self.subTest(spec=spec):
                    staging.build_browser(self.root, checkout, SHA, [])
                    self.assertIn(f'contracts={contracts}', run.call_args.args[0])
                    self.assertTrue(staging.run_qualification(
                        self.root, checkout, SHA, spec, [], '', [], []))
                    playwright.assert_called_with(self.root, spec, [])
        browser = (HERE / 'staging.Dockerfile').read_text().split(' AS browser\n')[1]
        self.assertIn(f'COPY --from=contracts {name} /docs/contracts/', browser)

    def test_builder_image_supplies_identity_compile_time_inputs(self):
        staging = self.staging
        self.install_recipe()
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

    def test_builder_image_supplies_bazaar_lifecycle_table(self):
        staging = self.staging
        self.install_recipe()
        checkout = HERE.parents[1]
        spec = 'BAZAAR_LIFECYCLE_STATE_TABLE.md'
        architecture = checkout / 'docs/architecture'
        staging.build_context(checkout, pg=True, browser=False)
        with patch.object(staging, 'verify_image'), patch.object(staging, 'run') as run:
            staging.build(checkout, SHA, 'builder')
        self.assertIn(f'architecture={architecture}', run.call_args.args[0])
        dockerfile = (HERE / 'staging.Dockerfile').read_text()
        builder = dockerfile.split(' AS builder\n')[1].split('\nFROM ')[0]
        self.assertIn(f'COPY --from=architecture {spec} /docs/architecture/{spec}', builder)

    def test_build_context_refuses_unapproved_cargo_sources(self):
        staging = self.staging
        checkout = self.root / 'src' / SHA
        portal = checkout / 'portal-rs'
        portal.mkdir(parents=True)
        lock = portal / 'Cargo.lock'
        for name, source in (
            ('askama', staging.ASKAMA_PATCH_SOURCE.replace(staging.ASKAMA_PATCH_REV, 'a' * 40)),
            ('other-crate', staging.ASKAMA_PATCH_SOURCE),
        ):
            with self.subTest(name=name, source=source):
                lock.write_text(f'[[package]]\nname = "{name}"\nsource = "{source}"\n')
                with self.assertRaisesRegex(staging.Refusal, 'staging Cargo dependencies must use crates.io'):
                    staging.build_context(checkout, browser=False)

    def test_pg_context_refuses_missing_or_symlinked_bazaar_lifecycle_table(self):
        staging = self.staging
        checkout = self.root / 'src' / SHA
        portal = checkout / 'portal-rs'
        portal.mkdir(parents=True)
        (portal / 'Cargo.lock').write_text('package = []\n')
        architecture = checkout / 'docs/architecture'
        architecture.mkdir(parents=True)
        spec = architecture / 'BAZAAR_LIFECYCLE_STATE_TABLE.md'
        staging.build_context(checkout, browser=False)
        with self.assertRaisesRegex(staging.Refusal, 'Bazaar lifecycle table is missing'):
            staging.build_context(checkout, pg=True, browser=False)
        outside = self.root / spec.name
        outside.touch()
        spec.symlink_to(outside)
        with self.assertRaisesRegex(staging.Refusal, 'must be within the checkout'):
            staging.build_context(checkout, pg=True, browser=False)
    def test_builder_image_supplies_admin_control_fixture(self):
        staging = self.staging
        self.install_recipe()
        checkout = self.root / 'src' / SHA
        with patch.object(staging, 'verify_image'), patch.object(staging, 'run') as run:
            staging.build(checkout, SHA, 'builder')
        self.assertIn(f'e2e={checkout / "portal-rs/e2e"}', run.call_args.args[0])

        fixture = 'support/admin-control-results.json'
        dockerfile = (HERE / 'staging.Dockerfile').read_text()
        builder = dockerfile.split(' AS builder\n')[1].split('\nFROM ')[0]
        self.assertIn(f'COPY --from=e2e {fixture} /src/e2e/{fixture}\n', builder)
        self.assertTrue((HERE.parents[1] / 'portal-rs/e2e' / fixture).is_file())

    def test_browser_build_carries_verified_revision(self):
        staging = self.staging
        self.install_recipe()
        dockerfile = (HERE / 'staging.Dockerfile').read_text()
        self.assertIn(
            'grep -aFq -- "$OTERYN_BUILD_COMMIT" /out/oteryn-portal \\\n'
            '    && printf \'%s\' "$OTERYN_BUILD_COMMIT" > /out/ledger-revision',
            dockerfile,
        )
        browser = dockerfile.split(' AS browser\n', 1)[1]
        self.assertIn('COPY --from=build /out/ledger-revision /app/ledger-revision\n', browser)
        with patch.object(staging, 'run') as run, patch.object(staging, 'verify_image') as verify:
            staging.build(self.root / 'src' / SHA, SHA, 'browser')
        self.assertIn(f'OTERYN_BUILD_COMMIT={SHA}', run.call_args.args[0])
        self.assertIn(f'{staging.REVISION}={SHA}', run.call_args.args[0])
        verify.assert_called_once_with(staging.image_tag(SHA, 'browser'), SHA)

    def test_daemon_queues_before_parent_returns_and_preserves_pending_status(self):
        staging = self.staging
        with patch.object(staging, 'production_idle'), patch.object(staging.os, 'fork', return_value=123), \
                patch('sys.stdout', new=io.StringIO()) as stdout:
            self.assertEqual(staging.launch(SHA, '', []), 0)
            self.assertIn(SHA, stdout.getvalue())
            # The mocked fork has no child to retain the lock.
            with staging.deploy_lock():
                self.assertEqual(staging.observe('status'), 2)
            self.assertIn('"phase": "queued"', stdout.getvalue())
            self.assertEqual(staging.pointer('latest'), SHA)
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
        directory = self.root / 'run' / SHA
        lock = deploy.call_args.args[4]
        queued = json.loads((directory / 'status.json').read_text())
        deploy.assert_called_once_with(directory, SHA, 'spec', ['oteryn-db'], lock,
                                       {'attempt': queued['attempt'], 'mode': 'qualification'})
        self.assertEqual(Path(lock.name), self.root / 'deployment.lock')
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
        self.assertRegex(services['postgres']['image'], r'^postgres:18\.\d+@sha256:[a-f0-9]{64}$')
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

    def test_staff_character_search_uses_sample_authority(self):
        staging = self.staging
        (self.root / 'staging.compose.yml').write_bytes((HERE / 'staging.compose.yml').read_bytes())
        (self.root / 'public-origin').write_text('https://staging.example.com\n')
        for staff_host in ('', 'staging-admin.example.com'):
            with self.subTest(staff_host=staff_host):
                if staff_host:
                    (self.root / 'admin-origin').write_text(f'https://{staff_host}\n')
                staging.configure(self.root, SHA)
                raw = staging.compose(self.root, 'config', '--format', 'json', output=True)
                services = json.loads(raw)['services']
                public = services['portal-public']['environment']
                self.assertEqual(public['OTERYN_ADMIN_HOST'], staff_host)
                for flag in ('OTERYN_ADMIN_PANEL', 'OTERYN_ADMIN_PLAYERS', 'OTERYN_ADMIN_PLAYER_CHARACTERS'):
                    self.assertEqual(public[flag], 'true' if staff_host else 'false')
                if staff_host:
                    for service in ('portal-public', 'portal'):
                        self.assertEqual(services[service]['environment'].get('OTERYN_ACCOUNT_CHARACTERS_AUTHORITY'),
                                         'staging-sample')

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

    def character_file(self, content):
        path = self.root / 'character-services.env'
        path.write_text(content)
        path.chmod(0o600)
        return path

    def root_character_file(self, content):
        path = self.character_file(content)
        staging = self.staging
        read = staging.character_services_environment

        def as_root_file():
            info = Mock(st_mode=path.stat().st_mode, st_uid=0, st_gid=0, st_size=path.stat().st_size)
            with patch.object(staging.os, 'fstat', return_value=info):
                return read()

        return patch.object(staging, 'character_services_environment', side_effect=as_root_file)

    def test_character_services_runbook_matches_the_allowlist(self):
        lines = (HERE / 'CHARACTER_SERVICES.md').read_text().splitlines()
        documented = [line.split('`', 2)[1] for line in lines if line.startswith('| `')]
        self.assertCountEqual(documented, self.staging.CHARACTER_KEYS)

    def test_character_file_absent_preserves_pinned_portal_env(self):
        staging = self.staging
        with patch.object(staging, 'test_accounts', return_value={}), \
                patch.object(staging.secrets, 'token_urlsafe', return_value='fixed'):
            with self.opted_in():
                staging.configure(self.root, SHA)
        portal = (self.root / 'portal.env').read_bytes()
        self.assertIn(f'OTERYN_ADMIN_ACCOUNT_EMAIL_WORKER_ORIGIN={staging.ORIGIN}', portal.decode().splitlines())
        digest = hashlib.sha256(portal).hexdigest()
        self.assertEqual(digest, 'd4d28333b048dfd774bd11b01a1eb75248b3888344279084c597edbad9a0b387')
        self.assertFalse((self.root / staging.CHARACTER_COMPOSE).exists())

    def test_character_file_applies_values_and_redacts_them(self):
        staging = self.staging
        config = {
            'OTERYN_CHARACTER_SERVICES_ENABLED': 'true',
            'OTERYN_CHARACTER_SERVICES_SCHEDULE_ENABLED': 'true',
            'PORTAL_GAME_RESTORE_NOTICE_ENABLED': 'true',
            'PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY': 'fixture-authority',
            'PORTAL_CHARACTER_SERVICES_PROJECTION_AUTHORITY': 'fixture-projection',
        }
        with self.root_character_file('# staging only\n\n' + ''.join(f'{k}={v}\n' for k, v in config.items())):
            *_, sensitive = staging.configure(self.root, SHA)
        self.assertTrue({value for value in config.values() if value != 'true'}.issubset(sensitive))
        self.assertNotIn('true', sensitive)
        rendered = dict(line.split('=', 1) for line in (self.root / 'portal.env').read_text().splitlines())
        self.assertEqual({key: rendered[key] for key in config}, config)
        for key in set(staging.OFF) - config.keys():
            self.assertEqual(rendered[key], 'false', key)
        self.assertEqual(rendered['OTERYN_ENV'], 'testing')
        self.assertEqual(staging.safe_line('fixture-authority', sensitive), '[redacted]')

    def creation_values(self):
        staging = self.staging
        return {
            'OTERYN_CHARACTER_CREATE_WEB_ENABLED': 'true',
            'OTERYN_CHARACTER_COMMAND_CREATE_ENABLED': 'true',
            'OTERYN_CHARACTER_COMMANDS_ENABLED': 'true', 'PORTAL_CHARACTER_COMMANDS_ENABLED': 'true',
            'OTERYN_CHARACTER_COMMAND_SOURCE_AUTHORITY': 'fixture-commands',
            'PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY': 'fixture-commands',
            staging.COMMAND_IDENTITIES: '{"commands.fixture.invalid":[]}',
            'PORTAL_LCFA_INTERNAL_IDENTITY': 'lcfa.fixture.invalid',
            'OTERYN_LCFA_SOURCE_AUTHORITY': 'fixture-portfolio',
            staging.CHARACTER_TLS_BIND: '0.0.0.0:18444',
            **{key: f'{staging.CHARACTER_TLS_DIRECTORY}/{key}.pem' for key in staging.CHARACTER_TLS_FILES},
        }

    def test_character_creation_is_off_by_default_and_accepted_when_complete(self):
        web, create = 'OTERYN_CHARACTER_CREATE_WEB_ENABLED', 'OTERYN_CHARACTER_COMMAND_CREATE_ENABLED'
        self.configure_store({'OTERYN_CHARACTER_SERVICES_ENABLED': 'true'})
        self.assertEqual([self.rendered()[key] for key in (web, create)], ['false', 'false'])
        self.configure_store(self.creation_values())
        self.assertEqual([self.rendered()[key] for key in (web, create)], ['true', 'true'])
        # The command switch alone needs the same exchange, not the pages.
        values = self.creation_values()
        del values[web]
        self.configure_store(values)
        self.assertEqual([self.rendered()[key] for key in (web, create)], ['false', 'true'])
        vocationless = 'OTERYN_CHARACTER_CREATE_VOCATIONLESS_ENABLED'
        self.assertEqual(self.rendered()[vocationless], 'false')
        self.configure_store(self.creation_values() | {vocationless: 'true'})
        self.assertEqual(self.rendered()[vocationless], 'true')

    def test_character_creation_refuses_what_the_portal_would_leave_unavailable(self):
        staging = self.staging
        web, create = 'OTERYN_CHARACTER_CREATE_WEB_ENABLED', 'OTERYN_CHARACTER_COMMAND_CREATE_ENABLED'
        complete = self.creation_values()
        cases = [({key: None}, key) for key in complete
                 if key not in (web, create, staging.CHARACTER_TLS_BIND, *staging.CHARACTER_TLS_FILES)]
        cases += [({key: None}, 'missing') for key in
                  (staging.CHARACTER_TLS_BIND, *staging.CHARACTER_TLS_FILES)]
        cases += [({key: 'false'}, key) for key in
                  ('OTERYN_CHARACTER_COMMANDS_ENABLED', 'PORTAL_CHARACTER_COMMANDS_ENABLED', create)]
        cases += [
            ({create: None, web: None, 'OTERYN_CHARACTER_CREATE_VOCATIONLESS_ENABLED': 'true'},
             'VOCATIONLESS_ENABLED needs'),
            ({'OTERYN_CHARACTER_CREATE_VOCATIONLESS_ENABLED': 'yes'}, 'VOCATIONLESS_ENABLED must be'),
            ({create: None}, create), ({web: 'TRUE'}, web), ({create: '1'}, create),
            ({'OTERYN_LCFA_ENABLED': 'false'}, 'OTERYN_LCFA_ENABLED'),
            ({'OTERYN_LCFA_SOURCE_AUTHORITY': 'staging-sample'}, 'OTERYN_LCFA_SOURCE_AUTHORITY'),
            ({'OTERYN_LCFA_SOURCE_AUTHORITY': 'hidden value'}, 'invalid value for OTERYN_LCFA'),
            ({'OTERYN_LCFA_SOURCE_AUTHORITY': 'a' * 129}, 'invalid value for OTERYN_LCFA'),
            ({'PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY': 'other-commands'}, 'must be equal'),
            ({'OTERYN_CHARACTER_COMMAND_SOURCE_AUTHORITY': 'a b',
              'PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY': 'a b'}, 'invalid value'),
            ({staging.COMMAND_IDENTITIES: '{}'}, 'at least one identity'),
            ({staging.COMMAND_IDENTITIES: '{"commands.fixture.invalid":["scope"]}'}, 'lowercase names'),
            ({staging.COMMAND_IDENTITIES: '{"lcfa.fixture.invalid":[]}'}, 'repeats an identity'),
        ]
        for change, message in cases:
            values = {key: value for key, value in (complete | change).items() if value is not None}
            with self.subTest(change=change):
                with self.assertRaisesRegex(staging.Refusal, message) as error:
                    self.configure_store(values)
                for value in ('fixture-commands', 'other-commands', 'commands.fixture.invalid'):
                    self.assertNotIn(value, str(error.exception))
                self.assertFalse((self.root / 'portal.env').exists())

    def test_character_file_refuses_mode_owner_and_nonregular_inputs(self):
        staging = self.staging
        path = self.character_file('OTERYN_CHARACTER_SERVICES_ENABLED=true\n')
        checks = ((0o644, 0, 0, 1), (0o600, 1, 0, 1), (0o600, 0, 1, 1),
                  (0o600, 0, 0, 0))
        for mode, uid, gid, size in checks:
            with self.subTest(mode=mode, uid=uid, gid=gid, size=size), patch.object(
                    staging.os, 'fstat', return_value=Mock(st_mode=stat.S_IFREG | mode,
                                                          st_uid=uid, st_gid=gid, st_size=size)):
                with self.assertRaisesRegex(staging.Refusal, 'root-owned regular file'):
                    staging.configure(self.root, SHA)
        path.unlink()
        target = path.with_name('elsewhere')
        target.write_text('OTERYN_CHARACTER_SERVICES_ENABLED=true\n')
        path.symlink_to(target)
        with self.assertRaisesRegex(staging.Refusal, 'root-owned regular file'):
            staging.configure(self.root, SHA)
        path.unlink()
        os.mkfifo(path, 0o600)
        with self.assertRaisesRegex(staging.Refusal, 'root-owned regular file'):
            staging.configure(self.root, SHA)

    def test_character_file_refuses_unknown_and_commerce_keys_without_values(self):
        staging = self.staging
        for key in ('UNKNOWN', 'OTERYN_STORE_ENABLED', 'OTERYN_PAYMENTS_ENABLED', 'OTERYN_BAZAAR_ENABLED',
                    'OTERYN_ADMIN_COMMERCE', 'OTERYN_SHOP_ENABLED', 'OTERYN_SEASON_PASS_ENABLED',
                    'OTERYN_SEASON_PASS_WALLET_ENABLED', 'OTERYN_SEASON_PASS_REWARDS_ENABLED',
                    'OTERYN_REFUNDS_ENABLED', 'PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED', 'OTERYN_ENV',
                    'PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED',
                    'PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_ENABLED',
                    'OTERYN_SHOP_TEST_PAYMENTS_ENABLED', 'OTERYN_SHOP_TEST_PAYMENT_KEY',
                    'OTERYN_SHOP_TOP_UP_PACKAGES', 'PORTAL_COIN_PACKAGES', 'PLATFORM_BUILD_REVISION',
                    'OTERYN_COIN_MATURITY_ENABLED', 'OTERYN_COIN_OP_AUTH_ENABLED',
                    'OTERYN_CHARACTER_SERVICES_SEX_CHANGE_ENABLED',
                    'PORTAL_CHARACTER_SERVICES_SEX_CHANGE_CAPABILITY'):
            with self.subTest(key=key), self.root_character_file(f'{key}=hidden-fixture-value\n'):
                with self.assertRaisesRegex(staging.Refusal, key) as error:
                    staging.configure(self.root, SHA)
                self.assertNotIn('hidden-fixture-value', str(error.exception))
                self.assertFalse((self.root / 'portal.env').exists())

    def rendered(self, name='portal.env'):
        return dict(line.split('=', 1) for line in (self.root / name).read_text().splitlines())

    def test_sandbox_sales_run_without_host_files(self):
        staging = self.staging
        *_, sensitive = staging.configure(self.root, SHA)
        portal = self.rendered()
        for flag in staging.SANDBOX_SALES_FLAGS:
            self.assertEqual(portal[flag], 'true', flag)
        self.assertFalse(set(staging.SANDBOX_SALES_FLAGS) & set(staging.OFF))
        # A pass may only be sold where its Premium rewards can be claimed.
        for flag in ('OTERYN_SEASON_PASS_ENABLED', 'OTERYN_SEASON_PASS_WALLET_ENABLED',
                     'OTERYN_SEASON_PASS_REWARDS_ENABLED', 'OTERYN_PREMIUM_ENABLED'):
            self.assertEqual(portal[flag], 'true', flag)
        for flag in ('OTERYN_BAZAAR_ENABLED', 'OTERYN_REFUNDS_ENABLED',
                     'OTERYN_COIN_MATURITY_ENABLED', 'OTERYN_COIN_OP_AUTH_ENABLED',
                     'OTERYN_COINS_V2_WIRE', 'OTERYN_CHARACTER_SERVICES_SEX_CHANGE_ENABLED',
                     'PORTAL_CHARACTER_SERVICES_SEX_CHANGE_CAPABILITY',
                     'PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED',
                     'PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED',
                     'PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_ENABLED'):
            self.assertEqual(portal[flag], 'false', flag)
        self.assertEqual((portal['OTERYN_ENV'], portal['APP_ENV']), ('testing', 'testing'))
        self.assertEqual(portal['PLATFORM_BUILD_REVISION'], SHA)
        key = portal['OTERYN_SHOP_TEST_PAYMENT_KEY']
        self.assertRegex(key, r'^[0-9a-f]{64}$')
        self.assertEqual(staging.safe_line(f'failed: {key}', sensitive), 'failed: [redacted]')
        self.assertEqual((self.root / staging.STORE_STATUS).read_text(), NO_STORE)
        self.assertFalse((self.root / staging.STORE_CATALOG).exists())
        # The other env files are read by services that do not take payments.
        for path in self.root.glob('*.env'):
            if path.name != 'portal.env':
                self.assertNotIn(key, path.read_text())

    def test_finished_features_switch_on_for_a_test_host_only(self):
        staging = self.staging
        flags = staging.TEST_HOST_FLAGS + staging.TEST_HOST_ADMIN_FLAGS
        self.assertFalse(set(flags) & set(staging.OFF))
        # Without it nobody can approve wiki records on the test host.
        self.assertIn('OTERYN_WORLD_ADMIN', staging.TEST_HOST_ADMIN_FLAGS)
        analytics = ('OTERYN_ADMIN_ANALYTICS_AUTHORITY', 'OTERYN_ADMIN_ANALYTICS_PRIVACY')
        production = self.root / 'production-state'
        production.mkdir()
        for test_host in (True, False):
            (self.root / 'admin-origin').write_text('https://staging-admin.example.com\n')
            with self.subTest(test_host=test_host), self.opted_in(), \
                    patch.object(staging, 'PRODUCTION_STATE',
                                 self.root / 'none' if test_host else production):
                *_, sensitive = staging.configure(self.root, SHA)
                portal, public = self.rendered(), self.rendered('public.env')
                for env in (portal, public):
                    for flag in staging.TEST_HOST_ADMIN_FLAGS:
                        self.assertEqual(env[flag], str(test_host).lower(), flag)
                    self.assertEqual(env['OTERYN_ADMIN_DATA_BROWSER'], 'write' if test_host else 'off')
                for flag in staging.TEST_HOST_FLAGS:
                    self.assertEqual(portal[flag], str(test_host).lower(), flag)
                self.assertEqual([portal.get(key) for key in analytics],
                                 ['staging-sample' if test_host else None] * 2)
                self.assertEqual(portal['OTERYN_ADMIN_ANALYTICS_INGEST'], 'false')
                worker = self.rendered('worker.env')
                for flag in flags:
                    self.assertEqual(worker[flag], 'false', flag)
                self.assertEqual(worker['OTERYN_ADMIN_DATA_BROWSER'], 'off')
                self.assertNotIn('OTERYN_ADMIN_INTEGRITY_FLAGS', portal)
                overlay = self.root / staging.COMMERCE_COMPOSE
                key = self.root / staging.COMMERCE_KEY
                self.assertEqual((overlay.exists(), key.exists()), (test_host, test_host))
                if not test_host:
                    continue
                self.assertRegex(key.read_text(), r'^[0-9a-f]{64}$')
                self.assertEqual(stat.S_IMODE(key.stat().st_mode), 0o400)
                if os.geteuid() == 0:
                    self.assertEqual(key.stat().st_uid, 10001)
                self.assertIn(key.read_text(), sensitive)
                # Only the two serving containers get the key and the setting naming it.
                content = json.loads(overlay.read_text())
                self.assertEqual(set(content['services']), {'portal', 'portal-public'})
                for name in ('portal.env', 'public.env', 'worker.env'):
                    self.assertNotIn('TEST_PROVIDER_KEY_FILE', (self.root / name).read_text())
                for service in content['services'].values():
                    self.assertEqual(service['secrets'], [staging.COMMERCE_KEY])
                    self.assertEqual(service['environment']['OTERYN_COMMERCE_TEST_PROVIDER_KEY_FILE'],
                                     f'/run/secrets/{staging.COMMERCE_KEY}')
                (self.root / 'staging.compose.yml').write_bytes((HERE / 'staging.compose.yml').read_bytes())
                resolved = json.loads(staging.compose(self.root, 'config', '--format', 'json', output=True))
                self.assertEqual(resolved['secrets'][staging.COMMERCE_KEY]['file'], str(key))
                self.assertNotIn('secrets', resolved['services']['worker'])
                self.assertNotIn('OTERYN_COMMERCE_TEST_PROVIDER_KEY_FILE',
                                 resolved['services']['worker']['environment'])

    def opted_in(self, value=True):
        return patch.object(self.staging, 'host_test_host', return_value=value)

    def test_write_access_needs_the_host_file_opt_in(self):
        staging = self.staging
        (self.root / 'admin-origin').write_text('https://staging-admin.example.com\n')
        staging.configure(self.root, SHA)
        for name in ('portal.env', 'public.env'):
            env = self.rendered(name)
            for flag in staging.TEST_HOST_ADMIN_FLAGS:
                self.assertEqual(env[flag], 'false', flag)
            self.assertEqual(env['OTERYN_ADMIN_DATA_BROWSER'], 'off')
        self.assertFalse((self.root / staging.COMMERCE_KEY).exists())
        for value, accepted in ((True, True), (False, True), ('true', False), (1, False)):
            with self.host_file({'test_host': value}):
                if accepted:
                    staging.host_settings()
                else:
                    with self.assertRaisesRegex(staging.Refusal, 'test_host must be'):
                        staging.host_settings()

    def test_the_test_host_opt_in_is_read_from_the_host_file(self):
        with self.host_file({'test_host': True}):
            self.staging.configure(self.root, SHA)
        self.assertEqual(self.rendered()['OTERYN_ADMIN_DATA_BROWSER'], 'write')

    def test_the_commerce_key_reaches_portal_public_only_with_a_staff_host(self):
        staging = self.staging
        with self.opted_in():
            for staff, services in ((False, {'portal'}), (True, {'portal', 'portal-public'})):
                if staff:
                    (self.root / 'admin-origin').write_text('https://staging-admin.example.com\n')
                staging.configure(self.root, SHA)
                content = json.loads((self.root / staging.COMMERCE_COMPOSE).read_text())
                self.assertEqual(set(content['services']), services)

    def test_staff_features_stay_off_without_a_staff_host(self):
        staging = self.staging
        staging.configure(self.root, SHA)
        public = self.rendered('public.env')
        for flag in staging.TEST_HOST_ADMIN_FLAGS:
            self.assertEqual(public[flag], 'false', flag)
        self.assertEqual(public['OTERYN_ADMIN_DATA_BROWSER'], 'off')

    def test_oauth_client_id_must_be_a_uuid(self):
        staging = self.staging
        config = '{"enabled":true,"clients":[{"client_id":"%s","redirect_uris":[]}]}'
        for client in ('desktop-client', '019A0000-0000-7000-8000-0000000C11E7',
                       '019a0000000070008000000000000001', '00000000-0000-0000-0000-000000000000'):
            with self.subTest(client=client), \
                    self.root_character_file(f'PORTAL_OAUTH_CONFIG={config % client}\n'):
                with self.assertRaisesRegex(staging.Refusal, 'RFC 4122'):
                    staging.configure(self.root, SHA)
        for content in ('not-json', '[]', '{"clients":[{}]}'):
            with self.subTest(content=content):
                with self.assertRaisesRegex(staging.Refusal, 'RFC 4122'):
                    staging.require_oauth_clients({'PORTAL_OAUTH_CONFIG': content})
        staging.require_oauth_clients(
            {'PORTAL_OAUTH_CONFIG': config % '019a0000-0000-7000-8000-0000000c11e7'})

    def test_a_test_host_registers_the_oauth_clients_of_an_enabled_login(self):
        staging = self.staging
        client = '019a0000-0000-7000-8000-0000000c11e7'
        entry = f'{{"client_id":"{client}","redirect_uris":[]}}'
        prepared = self.root / staging.OAUTH_CLIENTS

        def configure(enabled):
            content = f'PORTAL_OAUTH_CONFIG={{"enabled":{enabled},"clients":[{entry},{entry}]}}\n'
            with self.root_character_file(content):
                staging.configure(self.root, SHA)

        configure('true')
        self.assertEqual(json.loads(prepared.read_text()), [client])
        with patch.object(staging, 'seed') as seed:
            staging.seed_oauth_clients(self.root)
        seed.assert_called_once_with(self.root, 'oauth-native-client', {'clientId': client})
        with patch.object(staging, 'seed', side_effect=subprocess.CalledProcessError(1, 'seed')), \
                self.assertRaisesRegex(staging.Refusal, 'OAuth native client'):
            staging.seed_oauth_clients(self.root)
        configure('false')
        self.assertFalse(prepared.exists())
        staging.PRODUCTION_STATE.mkdir(parents=True)
        configure('true')
        self.assertFalse(prepared.exists())
        with patch.object(staging, 'seed') as seed:
            staging.seed_oauth_clients(self.root)
        seed.assert_not_called()

    def host_lifecycle_values(self):
        staging = self.staging
        return self.control_values() | {
            staging.HOST_ENABLED: 'true', staging.HOST_ID: 'host-test', staging.HOST_NODE_ID: 'node-1',
            staging.HOST_RELAY: 'relay.fixture.invalid',
            staging.HOST_OPS_KEY_FILE: f'{staging.CHARACTER_TLS_DIRECTORY}/host-ops.seed',
            staging.HOST_OPS_KEY_ID: 'host-ops-1', staging.HOST_OPS_NOT_BEFORE: '1',
            staging.HOST_OPS_NOT_AFTER: '4102444800',
            staging.HOST_RECEIPT_KEY: self.control_agent()['result_key']['public_key'],
            staging.HOST_RECEIPT_KEY_ID: 'host-receipt-1', staging.HOST_RECEIPT_NOT_BEFORE: '1',
            staging.HOST_RECEIPT_NOT_AFTER: '4102444800', staging.HOST_TRANSITIONS: 'true',
        }

    def test_host_lifecycle_reaches_only_the_staff_portal(self):
        staging = self.staging
        values = self.host_lifecycle_values()
        sensitive = self.configure_control(values)
        lifecycle = {key: values[key] for key in staging.HOST_LIFECYCLE_KEYS}
        self.assertIn(values[staging.HOST_RECEIPT_KEY], sensitive)
        for name in ('portal.env', 'public.env', 'worker.env'):
            self.assertNotIn('HOST_LIFECYCLE', (self.root / name).read_text(), name)
        services = json.loads((self.root / staging.CHARACTER_COMPOSE).read_text())['services']
        environment = services['portal-public']['environment']
        self.assertEqual({key: environment[key] for key in lifecycle}, lifecycle)
        target = values[staging.HOST_OPS_KEY_FILE]
        self.assertIn(target, [mount['target'] for mount in services['portal-public']['volumes']])
        for name, service in services.items():
            if name != 'portal-public':
                self.assertNotIn('HOST_LIFECYCLE', json.dumps(service), name)
                self.assertNotIn(target, [m['target'] for m in service.get('volumes', [])], name)

    def test_host_lifecycle_transitions_are_optional(self):
        staging = self.staging
        values = self.host_lifecycle_values()
        del values[staging.HOST_TRANSITIONS]
        self.configure_control(values)
        services = json.loads((self.root / staging.CHARACTER_COMPOSE).read_text())['services']
        environment = services['portal-public']['environment']
        self.assertEqual(environment[staging.HOST_ENABLED], 'true')
        self.assertNotIn(staging.HOST_TRANSITIONS, environment)

    def test_host_lifecycle_is_off_by_default(self):
        staging = self.staging
        values = self.host_lifecycle_values()
        self.configure_control({k: v for k, v in values.items() if k not in staging.HOST_LIFECYCLE_KEYS})
        absent = self.generated_files()
        for settings in (values | {staging.HOST_ENABLED: 'false', staging.HOST_ID: 'not read while off'},
                         {k: v for k, v in values.items() if k != staging.HOST_ENABLED}):
            self.configure_control(settings)
            self.assertEqual(self.generated_files(), absent)

    def test_host_lifecycle_refuses_an_incomplete_or_unsafe_configuration(self):
        staging = self.staging
        base = self.host_lifecycle_values()
        cases = [({key: None}, 'missing') for key in (*staging.HOST_LIFECYCLE_KEYS, staging.CHARACTER_TLS_BIND)
                 if key not in (staging.HOST_ENABLED, staging.HOST_TRANSITIONS)]
        cases += [
            ({staging.HOST_ENABLED: 'TRUE'}, 'must be true or false'),
            ({staging.HOST_TRANSITIONS: 'yes'}, 'TRANSITIONS_ENABLED must be true or false'),
            ({staging.HOST_RELAY: '*.fixture.invalid'}, 'one DNS name'),
            ({staging.HOST_RELAY: 'LCFA.fixture.invalid'}, 'repeats an identity'),
            ({staging.HOST_RELAY: json.loads(base[staging.ADMIN_AGENTS])[0]['identity']['san']},
             'repeats an identity'),
            ({staging.HOST_ID: 'a.b'}, 'HOST_ID'),
            ({staging.HOST_NODE_ID: 'a' * 129}, 'NODE_ID'),
            ({staging.HOST_OPS_KEY_ID: 'platform-admin-signer-1'}, 'OPS_KEY_ID'),
            ({staging.HOST_OPS_NOT_BEFORE: '+1'}, 'NOT_BEFORE'),
            ({staging.HOST_OPS_NOT_AFTER: '2'}, 'current key window'),
            ({staging.HOST_RECEIPT_NOT_BEFORE: '4102444799'}, 'current key window'),
            ({staging.HOST_RECEIPT_KEY: 'A' * 42}, 'RECEIPT_PUBLIC_KEY'),
            ({staging.HOST_OPS_KEY_FILE: '/tmp/hidden'}, 'invalid container path'),
            ({staging.HOST_OPS_KEY_FILE: base[staging.ADMIN_SIGNER_FILE]}, 'distinct'),
        ]
        for change, message in cases:
            values = {k: v for k, v in (base | change).items() if v is not None}
            with self.subTest(change=change), self.assertRaisesRegex(staging.Refusal, message):
                self.configure_control(values)
            self.assertFalse((self.root / 'portal.env').exists())
        with self.assertRaisesRegex(staging.Refusal, 'admin-origin'):
            self.configure_control({k: v for k, v in base.items() if k not in staging.ADMIN_CONTROL_KEYS},
                                   admin=False)
        rest = {k: v for k, v in base.items() if k not in staging.ADMIN_CONTROL_KEYS}
        for seed in ({'st_mode': stat.S_IFREG | 0o640}, {'st_uid': 0}, {'st_size': 33}):
            with self.subTest(seed=seed), self.assertRaisesRegex(staging.Refusal, 'OPS_KEY_FILE|mount'):
                self.configure_control(rest, seed=seed)
        staging.PRODUCTION_STATE.mkdir(parents=True)
        with self.assertRaisesRegex(staging.Refusal, 'is for a test host'):
            staging.host_lifecycle(base, {}, {}, [])

    def test_host_lifecycle_keys_match_the_portal_and_the_guide(self):
        source = (HERE.parents[1] / 'portal-rs/crates/admin/src/host_lifecycle/config.rs').read_text()
        self.assertCountEqual(re.findall(r'"(OTERYN_ADMIN_HOST_LIFECYCLE_\w+)"', source),
                              self.staging.HOST_LIFECYCLE_KEYS)
        lines = (HERE / 'HOST_LIFECYCLE.md').read_text().splitlines()
        self.assertCountEqual([line.split('`', 2)[1] for line in lines if line.startswith('| `')],
                              self.staging.HOST_LIFECYCLE_KEYS)

    def test_custody_block_checks_the_keys_before_its_cleanup_trap(self):
        text = (HERE / 'CHARACTER_SERVICES.md').read_text()
        source = text.index('test -s character-services-tls/admission-wrapping.key')
        target = text.index('test ! -e "$state/custody/admission-wrapping.key"')
        trap = text.index("trap 'rm -f \"$state/custody/admission-wrapping.key\"' EXIT")
        self.assertLess(source, trap)
        self.assertLess(target, trap)

    def test_rotation_block_checks_the_keys_and_restores_the_listeners(self):
        text = (HERE / 'CHARACTER_SERVICES.md').read_text()
        block = text.split('#### Lifetime and rotation of the signing key', 1)[1]
        block = block.split('```sh\n', 1)[1].split('```', 1)[0]
        subprocess.run(['bash', '-n'], input=block.replace('<key id>', 'fixture'), text=True, check=True)
        source = block.index('test -s character-services-tls/admission-wrapping.key')
        target = block.index('test ! -e "$state/custody/admission-wrapping.key"')
        trap = block.index('trap restore EXIT')
        stop = block.index('docker stop oteryn-staging-portal-public-1')
        self.assertTrue(source < target < trap < stop)
        for command in ('rm -f "$state/custody/admission-wrapping.key"',
                        'docker start oteryn-staging-portal-public-1',
                        'docker restart oteryn-staging-staging-gateway-1'):
            self.assertLess(block.index(command), trap, command)

    def test_sandbox_packages_follow_the_portal_rules(self):
        # The portal switches the feature off without an error when a list is
        # malformed: web_payments.rs (top-ups) and payments/src/coin.rs.
        self.staging.configure(self.root, SHA)
        portal = self.rendered()
        topups = json.loads(portal['OTERYN_SHOP_TOP_UP_PACKAGES'])
        coins = json.loads(portal['PORTAL_COIN_PACKAGES'])
        self.assertTrue(topups and coins)
        self.assertEqual(len({package['key'] for package in topups}), len(topups))
        for package in topups:
            self.assertEqual(set(package), {'key', 'coins', 'minor_units', 'currency'})
            self.assertRegex(package['key'], r'^test-[A-Za-z0-9._-]{1,59}$')
            self.assertRegex(package['currency'], r'^[A-Z]{3}$')
            self.assertGreater(min(package['coins'], package['minor_units']), 0)
        self.assertEqual(len({package['id'] for package in coins}), len(coins))
        for package in coins:
            self.assertEqual(set(package), {'id', 'title', 'coins', 'price', 'valid_for_seconds'})
            identifier = uuid.UUID(package['id'])
            self.assertEqual((identifier.version, identifier.variant), (7, uuid.RFC_4122))
            self.assertEqual(str(identifier), package['id'])
            self.assertRegex(package['title'], r'^TEST .{1,59}$')
            self.assertIn(package['valid_for_seconds'], range(1, 301))
            self.assertEqual(set(package['price']), {'minor_units', 'currency', 'exponent'})
            self.assertEqual(package['price']['exponent'], 2)
        self.assertEqual([(package['coins'], package['price']['minor_units'], package['price']['currency'])
                          for package in coins],
                         [(package['coins'], package['minor_units'], package['currency']) for package in topups])

    def test_sandbox_sales_reach_every_portal_service_unchanged(self):
        staging = self.staging
        (self.root / 'staging.compose.yml').write_bytes((HERE / 'staging.compose.yml').read_bytes())
        (self.root / 'public-origin').write_text('https://staging.example.com\n')
        staging.configure(self.root, SHA)
        portal = self.rendered()
        services = json.loads(staging.compose(self.root, 'config', '--format', 'json', output=True))['services']
        for service in ('portal', 'portal-public', 'worker'):
            environment = services[service]['environment']
            for key in staging.sandbox_sales(SHA):
                self.assertEqual(environment[key], portal[key], (service, key))
            self.assertEqual(environment['OTERYN_ENV'], 'testing')

    def test_production_files_have_no_sandbox_sales_settings(self):
        staging = self.staging
        # The build revision is not a sales setting and may serve production too.
        settings = {*staging.sandbox_sales(SHA), *staging.STORE_GAME_KEYS, staging.STORE_KINDS,
                    'PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED',
                    'PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED'} - {'PLATFORM_BUILD_REVISION'}
        production = [path for path in HERE.iterdir()
                      if path.suffix in ('.py', '.sh', '.yml', '.Dockerfile')
                      and not path.name.startswith(('staging', 'test_'))]
        self.assertIn(HERE / 'public-platform.compose.yml', production)
        self.assertIn(HERE / 'prepare-platform.sh', production)
        for path in production:
            content = path.read_text()
            for key in settings:
                self.assertNotIn(key, content, path.name)
        self.assertRegex((HERE / 'public-platform.compose.yml').read_text(),
                         r'(?m)^\s*OTERYN_ENV: production$')

    def store_values(self):
        staging = self.staging
        return {
            staging.STORE_AUTHORITY: 'fixture-store', staging.STORE_IDENTITY: 'store.fixture.invalid',
            staging.PREMIUM_IDENTITY: 'premium.fixture.invalid',
            'PORTAL_LCFA_INTERNAL_IDENTITY': 'lcfa.fixture.invalid',
            'OTERYN_LCFA_SOURCE_AUTHORITY': 'fixture-portfolio',
            staging.CHARACTER_TLS_BIND: '0.0.0.0:18444',
            **{key: f'{staging.CHARACTER_TLS_DIRECTORY}/{key}.pem' for key in staging.CHARACTER_TLS_FILES},
        }

    def configure_store(self, values, directory=None):
        staging = self.staging

        def metadata(path, key):
            if key == 'character-services-tls':
                return Mock(st_mode=stat.S_IFDIR | 0o700, st_uid=0, st_gid=0)
            private = key.endswith('_KEY_FILE')
            return Mock(st_mode=stat.S_IFREG | (0o600 if private else 0o644),
                        st_uid=10001 if private else 0, st_size=1)

        with self.root_character_file(''.join(f'{k}={v}\n' for k, v in values.items())), \
                patch.object(staging, 'staging_character_metadata', side_effect=metadata), \
                self.root_catalogue():
            return staging.configure(directory or self.root, SHA)

    def root_catalogue(self):
        staging = self.staging
        read = staging.store_catalogue
        real = os.fstat

        def fstat(fd):
            info = real(fd)
            return Mock(st_mode=info.st_mode, st_uid=0, st_gid=0, st_size=info.st_size)

        def as_root_file():
            with patch.object(staging.os, 'fstat', side_effect=fstat):
                return read()

        return patch.object(staging, 'store_catalogue', side_effect=as_root_file)

    def catalogue_file(self, content='{"fixture": true}\n', mode=0o600):
        path = self.root / self.staging.STORE_CATALOG
        path.unlink(missing_ok=True)
        path.write_text(content)
        path.chmod(mode)
        return path

    def test_store_needs_the_catalogue_and_uses_items_and_premium_by_default(self):
        staging = self.staging
        prepared = self.root / 'prepared'
        prepared.mkdir()
        purchase = 'PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED'

        def portal():
            return dict(line.split('=', 1) for line in (prepared / 'portal.env').read_text().splitlines())

        *_, sensitive = self.configure_store(self.store_values(), prepared)
        self.assertEqual(portal()[purchase], 'false')
        self.assertEqual(portal()['PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED'], 'true')
        self.assertEqual((prepared / staging.STORE_STATUS).read_text(),
                         'Store purchase off: store-catalog.json is absent\n')
        self.assertFalse((prepared / staging.STORE_CATALOG).exists())

        source = self.catalogue_file()
        *_, sensitive = self.configure_store(self.store_values(), prepared)
        values = portal()
        for key, value in self.store_values().items():
            self.assertEqual(values[key], value)
        for key in (purchase, 'PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED',
                    'PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_ENABLED', 'OTERYN_LCFA_ENABLED'):
            self.assertEqual(values[key], 'true', key)
        self.assertEqual(json.loads(values[staging.STORE_KINDS]), ['ITEM', 'PREMIUM_TIME'])
        self.assertEqual(values['OTERYN_CHARACTER_SERVICES_SEX_CHANGE_ENABLED'], 'false')
        self.assertEqual(values['PLATFORM_BUILD_REVISION'], SHA)
        copy = prepared / staging.STORE_CATALOG
        self.assertEqual(copy.read_bytes(), source.read_bytes())
        self.assertEqual(copy.stat().st_mode & 0o777, 0o444)
        status = (prepared / staging.STORE_STATUS).read_text().strip()
        self.assertEqual(status, 'Store purchase on: ITEM, PREMIUM_TIME')
        self.assertEqual(staging.safe_line(status, sensitive), status)

        # A catalogue alone does not open the Store.
        (self.root / 'character-services.env').unlink()
        staging.configure(prepared, SHA)
        self.assertEqual(portal()[purchase], 'false')
        self.assertFalse(copy.exists())
        self.assertEqual((prepared / staging.STORE_STATUS).read_text(), NO_STORE)

    def test_store_service_kind_needs_an_explicit_value(self):
        staging = self.staging
        self.catalogue_file()
        prepared = self.root / 'prepared'
        prepared.mkdir()
        kinds = ['ITEM', 'PREMIUM_TIME', 'SERVICE']
        self.configure_store({**self.store_values(), staging.STORE_KINDS: json.dumps(kinds)}, prepared)
        self.assertIn(f'{staging.STORE_KINDS}=["ITEM","PREMIUM_TIME","SERVICE"]\n',
                      (prepared / 'portal.env').read_text())
        self.assertEqual((prepared / staging.STORE_STATUS).read_text(),
                         'Store purchase on: ITEM, PREMIUM_TIME, SERVICE\n')
        for bad in ('[]', 'ITEM', '"ITEM"', '["COSMETIC"]', '["ITEM","COSMETIC"]', '["ITEM","ITEM"]',
                    '[["ITEM"]]', '[1]', '{"ITEM":1}'):
            with self.subTest(bad=bad), self.assertRaisesRegex(staging.Refusal, staging.STORE_KINDS):
                self.configure_store({**self.store_values(), staging.STORE_KINDS: bad})

    def test_store_refuses_a_half_configuration(self):
        staging = self.staging
        self.catalogue_file()
        complete = self.store_values()
        for key in complete:
            with self.subTest(missing=key), self.assertRaisesRegex(staging.Refusal, f'missing {key}'):
                self.configure_store({k: v for k, v in complete.items() if k != key})
        with self.assertRaisesRegex(staging.Refusal, 'missing'):
            self.configure_store({staging.STORE_KINDS: '["ITEM"]'})
        with self.assertRaisesRegex(staging.Refusal, 'missing PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY'):
            self.configure_store({**complete, 'PORTAL_GAME_RESTORE_NOTICE_ENABLED': 'true'})
        store, premium = staging.STORE_IDENTITY, staging.PREMIUM_IDENTITY
        commands, services = staging.COMMAND_IDENTITIES, 'PORTAL_CHARACTER_SERVICES_IDENTITY'
        scopes = 'GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_IDENTITIES'
        for changes, named in (
            ({'OTERYN_LCFA_ENABLED': 'false'}, 'OTERYN_LCFA_ENABLED'),
            ({staging.STORE_AUTHORITY: 'hidden value'}, staging.STORE_AUTHORITY),
            ({staging.STORE_AUTHORITY: 'a' * 129}, staging.STORE_AUTHORITY),
            ({'OTERYN_LCFA_SOURCE_AUTHORITY': 'hidden value'}, 'OTERYN_LCFA_SOURCE_AUTHORITY'),
            ({'OTERYN_LCFA_SOURCE_AUTHORITY': 'hidden,value'}, 'OTERYN_LCFA_SOURCE_AUTHORITY'),
            ({store: 'hidden_value.invalid'}, store),
            ({premium: '-hidden.invalid'}, premium),
            ({store: '.'.join(['hidden'] * 40)}, store),
            ({premium: 'STORE.fixture.invalid'}, premium),
            ({store: 'lcfa.fixture.invalid'}, 'PORTAL_LCFA_INTERNAL_IDENTITY'),
            ({commands: '{"premium.fixture.invalid":[]}'}, commands),
            ({commands: 'hidden'}, commands),
            ({'PORTAL_LCFA_INTERNAL_IDENTITY': 'urn:hidden:peer'}, 'PORTAL_LCFA_INTERNAL_IDENTITY'),
            ({services: 'hidden_value.invalid'}, services),
            ({services: 'restore.fixture.invalid',
              'PORTAL_GAME_RESTORE_NOTICE_IDENTITY': 'Restore.fixture.invalid'}, services),
            ({scopes: '{"urn:hidden:peer":[]}'}, scopes),
            ({scopes: '{"scope.fixture.invalid":[],"SCOPE.fixture.invalid":[]}'}, scopes),
            ({scopes: '{"hidden.invalid":[],"hidden.invalid":[]}'}, scopes),
            ({services: 'command.fixture.invalid', commands: '{"command.fixture.invalid":[]}'}, services),
            ({commands: '{"hidden.invalid":[],"hidden.invalid":[]}'}, commands),
            ({commands: '{"Hidden.invalid":[]}'}, commands),
            ({commands: '{"hidden.invalid":["read"]}'}, commands),
            ({commands: '{"hidden.invalid":{}}'}, commands),
            ({commands: '{"' + '.'.join(['h' * 63] * 2) + '.h":[]}'}, commands),
        ):
            with self.subTest(changes=changes), self.assertRaisesRegex(staging.Refusal, named) as error:
                self.configure_store({**complete, **changes})
            self.assertNotIn('hidden', str(error.exception))
        self.assertFalse((self.root / 'portal.env').exists())
        # The longest command name, and grants of the other maps, still pass.
        longest = '.'.join(['a' * 63, 'b' * 60, 'cde'])
        self.assertEqual(len(longest), 128)
        self.configure_store({
            **complete, services: 'services.fixture.invalid', commands: f'{{"{longest}":[]}}',
            scopes: '{"Scope.fixture.invalid":["fixture-world/fixture-channel"]}',
        })
        self.assertTrue((self.root / 'portal.env').exists())

    def test_sandbox_sales_refuse_a_switched_off_wallet(self):
        staging = self.staging
        with self.root_character_file('OTERYN_WALLET_ENABLED=false\n'), \
                self.assertRaisesRegex(staging.Refusal, 'OTERYN_WALLET_ENABLED'):
            staging.configure(self.root, SHA)
        with self.root_character_file('OTERYN_WALLET_ENABLED=true\n'):
            staging.configure(self.root, SHA)
        self.assertEqual(self.rendered()['OTERYN_WALLET_ENABLED'], 'true')

    def test_store_catalogue_accepts_the_contract_shape_and_refuses_unsafe_files(self):
        staging = self.staging
        for content, mode in (('{}', 0o620), ('{}', 0o602), ('', 0o600), ('not json', 0o600), ('[]', 0o600)):
            with self.subTest(content=content, mode=oct(mode)), self.root_catalogue():
                self.catalogue_file(content, mode)
                with self.assertRaisesRegex(staging.Refusal, 'store-catalog.json'):
                    staging.store_catalogue()
        contract = HERE.parents[1] / 'docs/contracts/fixtures/store-price-list-v1/price-list.valid.json'
        self.catalogue_file(contract.read_text())
        with self.root_catalogue():
            self.assertEqual(staging.store_catalogue(), contract.read_bytes())
        path = self.catalogue_file()
        with patch.object(staging, 'STORE_CATALOG_MAX_BYTES', 4), self.root_catalogue(), \
                self.assertRaisesRegex(staging.Refusal, 'store-catalog.json'):
            staging.store_catalogue()
        info = Mock(st_mode=stat.S_IFREG | 0o600, st_uid=1, st_gid=0, st_size=2)
        with patch.object(staging.os, 'fstat', return_value=info), \
                self.assertRaisesRegex(staging.Refusal, 'root-owned'):
            staging.store_catalogue()
        target = path.with_name('elsewhere')
        path.rename(target)
        path.symlink_to(target)
        with self.root_catalogue(), self.assertRaisesRegex(staging.Refusal, 'root-owned'):
            staging.store_catalogue()
        path.unlink()
        os.mkfifo(path, 0o600)
        with self.root_catalogue(), self.assertRaisesRegex(staging.Refusal, 'root-owned'):
            staging.store_catalogue()
        path.unlink()
        path.mkdir()
        with self.root_catalogue(), self.assertRaisesRegex(staging.Refusal, 'root-owned'):
            staging.store_catalogue()

    def replace_with(self, directory, prepared, **patches):
        staging = self.staging
        with patch.object(staging, 'compose', **patches) as compose, patch.object(staging, 'run'), \
                patch.object(staging, 'seed_accounts') as accounts, \
                patch.object(staging, 'install_tls'), patch.object(staging, 'wait_ready'):
            ordering = Mock()
            ordering.attach_mock(compose, 'compose')
            ordering.attach_mock(accounts, 'accounts')
            staging.replace_live_stack(directory, SHA, 'smtp', {}, b'sample SQL', {}, prepared)
        return ordering.mock_calls

    def test_store_catalogue_loads_after_accounts_and_never_survives_a_replay(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        prepared = directory / '.prepare'
        prepared.mkdir(parents=True)
        (prepared / staging.STORE_CATALOG).write_text('{}')
        calls = self.replace_with(directory, prepared)
        seed = call.compose(
            directory, 'run', '--rm', '--no-deps', '-T', '--volume',
            f'{directory / staging.STORE_CATALOG}:{staging.STORE_CATALOG_MOUNT}:ro',
            'portal', 'seed', 'store-catalog', '-',
            data=json.dumps({'file': staging.STORE_CATALOG_MOUNT}).encode())
        accounts = calls.index(call.accounts(directory, {}))
        serve = next(i for i, entry in enumerate(calls) if 'portal-public' in entry.args)
        self.assertEqual(calls[accounts + 1], seed)
        self.assertLess(accounts + 1, serve)
        self.assert_isolated([[str(arg) for arg in seed.args]])

        # The same SHA without a catalogue must not load the previous one.
        calls = self.replace_with(directory, prepared)
        self.assertFalse((directory / staging.STORE_CATALOG).exists())
        self.assertFalse(any('store-catalog' in entry.args for entry in calls))

    def test_a_catalogue_the_portal_rejects_stops_the_deployment(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        prepared = directory / '.prepare'
        prepared.mkdir(parents=True)
        (prepared / staging.STORE_CATALOG).write_text('{}')

        def reject(directory, *args, **kwargs):
            if 'store-catalog' in args:
                raise subprocess.CalledProcessError(1, ['docker'])

        with self.assertRaisesRegex(staging.Refusal, 'did not accept store-catalog.json'):
            self.replace_with(directory, prepared, side_effect=reject)
        self.assertIsNone(staging.pointer('current'))

    def test_images_follow_the_docker_host_architecture(self):
        for architecture, other in (('arm64', 'amd64'), ('amd64', 'arm64')):
            with self.subTest(architecture=architecture):
                staging = load_helper()
                image = [{'Id': 'sha256:' + 'c' * 64, 'Architecture': architecture,
                          'Config': {'Labels': {staging.REVISION: SHA}}}]
                commands = []

                def run(args, **kwargs):
                    commands.append(args)
                    if args[:2] == ['docker', 'version']:
                        return architecture + '\n'
                    return json.dumps(image) if args[:3] == ['docker', 'image', 'inspect'] else ''

                self.install_recipe()
                with patch.object(staging, 'run', side_effect=run), patch.object(staging, 'ROOT', self.root):
                    self.assertEqual(staging.image_tag(SHA), f'oteryn-staging:aaaaaaaa-{architecture}')
                    self.assertEqual(staging.image_tag(SHA, 'browser'),
                                     f'oteryn-staging:aaaaaaaa-browser-{architecture}')
                    staging.build(self.root, SHA, 'builder')
                    build = next(args for args in commands if args[:2] == ['docker', 'build'])
                    self.assertEqual(build[build.index('--platform') + 1], f'linux/{architecture}')
                    self.assertIn(f'oteryn-staging:aaaaaaaa-builder-{architecture}', build)
                    image[0]['Architecture'] = other
                    with self.assertRaisesRegex(staging.Refusal, 'provenance'):
                        staging.verify_image('image', SHA)
                self.assertEqual(sum(args[:2] == ['docker', 'version'] for args in commands), 1)
        for architecture in ('', 'x86_64', 'aarch64', 'riscv64', 'arm'):
            staging = load_helper()
            with self.subTest(architecture=architecture), \
                    patch.object(staging, 'run', return_value=architecture + '\n'), \
                    self.assertRaisesRegex(staging.Refusal, 'arm64 or amd64'):
                staging.image_tag(SHA)

    def host_file(self, content, mode=0o644, owner=(0, 0)):
        # Every reader sees the file as owned by `owner`; its real mode is kept.
        staging = self.staging
        path = self.root / staging.HOST_FILE
        path.unlink(missing_ok=True)
        path.write_text(content if isinstance(content, str) else json.dumps(content))
        path.chmod(mode)
        read = staging.read_host_file
        real = os.fstat

        def fstat(fd):
            info = real(fd)
            return Mock(st_mode=info.st_mode, st_uid=owner[0], st_gid=owner[1], st_size=info.st_size)

        def as_host_file():
            with patch.object(staging.os, 'fstat', side_effect=fstat):
                return read()

        return patch.object(staging, 'read_host_file', side_effect=as_host_file)

    def test_host_file_is_optional_and_refuses_anything_unexpected(self):
        staging = self.staging
        self.assertEqual(staging.host_settings(), (False, {}, False, False))
        limit = {'cpus': 2, 'memory': '4g'}
        with patch.object(staging, 'host_capacity', return_value=(8, 1)):
            for content, expected in (
                ({}, (False, {}, False, False)), ({'keep_database': False}, (False, {}, False, False)),
                ({'keep_database': True}, (True, {}, False, False)),
                ({'limits': {'postgres': limit}}, (False, {'postgres': limit}, False, False)),
                ({'edge': False}, (False, {}, False, False)), ({'edge': True}, (False, {}, True, False)),
                ({'tunnel': 'host'}, (False, {}, False, True)),
            ):
                with self.subTest(content=content), self.host_file(content):
                    self.assertEqual(staging.host_settings(), expected)
            for content in (
                '', '[]', '{', 'null', '{"keep_database": true, "keep_database": false}',
                {'keep_databse': True}, {'keep_database': 1}, {'keep_database': 'false'},
                *({'tunnel': value} for value in ('', 'Host', 'token', None, True, False, ['host'])),
                {'edge': 1}, {'edge': 'true'}, {'edge': ''}, {'edge': None}, {'edge': {}}, {'Edge': True},
                {'keep_database': None}, {'limits': []}, {'limits': None}, {'limits': {'browser': limit}},
                {'limits': {'postgres': {'cpus': 1}}}, {'limits': {'postgres': {'memory': '1g'}}},
                {'limits': {'postgres': limit | {'swap': '1g'}}}, {'limits': {'postgres': '4g'}},
                *({'limits': {'postgres': {'cpus': cpus, 'memory': '1g'}}}
                  for cpus in (0, -1, 8.5, True, '1', None)),
                '{"limits": {"postgres": {"cpus": NaN, "memory": "1g"}}}',
                *({'limits': {'postgres': {'cpus': 1, 'memory': memory}}}
                  for memory in ('', '0', '0g', '15m', '1024', '1G', '1gb', '-1g', ' 1g', '1g\n', 1024)),
            ):
                with self.subTest(content=content), self.host_file(content), \
                        self.assertRaisesRegex(staging.Refusal, 'host.json'):
                    staging.host_settings()
        for options in ({'mode': 0o664}, {'mode': 0o646}, {'owner': (1000, 0)}, {'owner': (0, 1000)}):
            with self.subTest(options=options), self.host_file({}, **options), \
                    self.assertRaisesRegex(staging.Refusal, 'root-owned'):
                staging.host_settings()
        path = self.root / staging.HOST_FILE
        target = self.root / 'target.json'
        path.replace(target)
        path.symlink_to(target)
        with self.assertRaisesRegex(staging.Refusal, 'root-owned'):
            staging.host_settings()

    def test_limits_apply_to_the_serving_stack_only(self):
        staging = self.staging
        staging.configure(self.root, SHA)
        self.assertFalse((self.root / staging.LIMITS_COMPOSE).exists())
        self.assertFalse((self.root / staging.KEEP_DATABASE).exists())
        self.assertFalse((self.root / staging.DATABASE_KEYS).exists())
        limits = {'postgres': {'cpus': 2, 'memory': '4g'}, 'mail': {'cpus': 0.1, 'memory': '192m'}}
        with self.host_file({'limits': limits}), patch.object(staging, 'host_capacity', return_value=(8, 1)):
            staging.configure(self.root, SHA)
        overlay = self.root / staging.LIMITS_COMPOSE
        self.assertEqual(json.loads(overlay.read_text()), {'services': {
            'postgres': {'cpus': 2, 'mem_limit': '4g'}, 'mail': {'cpus': 0.1, 'mem_limit': '192m'}}})
        with patch.object(staging, 'run') as run:
            staging.compose(self.root, 'ps')
            staging.compose(self.root, 'ps', qualification=True)
        serving, qualification = (entry.args[0] for entry in run.call_args_list)
        self.assertEqual(serving[-3:], ['-f', str(overlay), 'ps'])
        self.assertNotIn(str(overlay), qualification)
        # Without the setting, a replay of the same SHA returns to the built-in limits.
        prepared = self.root / '.prepare'
        prepared.mkdir()
        (self.root / 'run').mkdir()
        self.replace_with(self.root, prepared)
        self.assertFalse(overlay.exists())

    def test_readme_host_example_is_accepted_and_adds_up(self):
        staging = self.staging
        section = (HERE / 'README.md').read_text().split('\n## Test host\n', 1)[1]
        example = section.split('```json\n', 1)[1].split('```', 1)[0]
        with self.host_file(example), patch.object(staging, 'host_capacity', return_value=(8, 22 * 1024**3)):
            keep, limits, edge, tunnel = staging.host_settings()
        self.assertTrue(keep and edge and tunnel)
        self.assertCountEqual(limits, staging.LIMITED_SERVICES)
        megabytes = {name: int(limit['memory'][:-1]) * (1024 if limit['memory'][-1] == 'g' else 1)
                     for name, limit in limits.items()}
        self.assertEqual(megabytes.pop('postgres'), 4096)
        portal = sum(megabytes.pop(name) for name in ('portal', 'portal-public', 'worker', 'staging-gateway'))
        self.assertEqual((portal, sum(megabytes.values())), (3072, 576))
        self.assertLessEqual(sum(limit['cpus'] for limit in limits.values()), 8)

    def test_every_serving_service_can_be_limited(self):
        services = (HERE / 'staging.compose.yml').read_text().split('\nservices:\n')[1].split('\nnetworks:\n')[0]
        blocks = re.split(r'^  (\S+):\n', services, flags=re.M)[1:]
        serving = [name for name, body in zip(blocks[::2], blocks[1::2]) if 'profiles: [operations]' not in body]
        self.assertCountEqual(serving, self.staging.LIMITED_SERVICES)

    def test_kept_database_keeps_its_secrets_and_only_those(self):
        staging = self.staging
        names = ('OTERYN_MFA_KEY', 'OTERYN_RESET_DELIVERY_KEY', 'OTERYN_NOTIFY_UNSUBSCRIBE_KEY',
                 'OTERYN_DATABASE_URL')
        path = self.root / staging.DATABASE_KEYS

        def configure():
            smtp, _, _, sensitive = staging.configure(self.root, SHA)
            portal = dict(line.split('=', 1) for line in (self.root / 'portal.env').read_text().splitlines())
            return smtp, portal, sensitive

        output = io.StringIO()
        with self.host_file({'keep_database': True}), patch('sys.stdout', new=output), \
                patch('sys.stderr', new=output):
            with patch.object(staging, 'run', return_value='unrelated\noteryn-staging_data_old\n'):
                smtp, first, _ = configure()
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
            keys = json.loads(path.read_text())
            before = path.read_bytes(), path.stat().st_ino
            with patch.object(staging, 'run', return_value='oteryn-staging_data\n'):
                other_smtp, second, sensitive = configure()
                self.assertEqual((path.read_bytes(), path.stat().st_ino), before)
                self.assertEqual({name: first[name] for name in names}, {name: second[name] for name in names})
                self.assertIn(f"POSTGRES_PASSWORD={keys['password']}\n", (self.root / 'postgres.env').read_text())
                self.assertNotEqual(smtp, other_smtp)
                self.assertNotEqual(first['OTERYN_SHOP_TEST_PAYMENT_KEY'], second['OTERYN_SHOP_TEST_PAYMENT_KEY'])
                self.assertLessEqual(set(keys.values()), set(sensitive))
                self.assertTrue((self.root / staging.KEEP_DATABASE).exists())
                for change in ({'mfa': 'x'}, {'password': 'short'}, {'extra': 'x'}, {'unsubscribe': None}):
                    with self.subTest(change=change):
                        path.write_text(json.dumps(keys | change))
                        with self.assertRaisesRegex(staging.Refusal, 'database-keys.json'):
                            staging.configure(self.root, SHA)
                path.chmod(0o640)
                with self.assertRaisesRegex(staging.Refusal, '0600'):
                    staging.configure(self.root, SHA)
                path.unlink()
                with self.assertRaisesRegex(staging.Refusal, 'exists without database-keys.json'):
                    staging.configure(self.root, SHA)
                self.assertFalse(path.exists())
        self.assertFalse(any(value in output.getvalue() for value in keys.values()))

    def test_kept_database_refuses_new_account_credentials(self):
        staging = self.staging
        staging.write_database_state('complete', SHA, None, 'sample')
        with self.host_file({'keep_database': True}), self.assertRaisesRegex(staging.Refusal, 'test-accounts.json'):
            staging.configure(self.root, SHA)
        self.assertFalse((self.root / 'test-accounts.json').exists())

    def kept_deploy(self, *, keep=True, volume=True, fail=None, catalogue=None, sha=SHA):
        """Runs one replacement against a fake Docker and returns its commands."""
        staging = self.staging
        directory = self.root / 'run' / sha
        prepared = directory / '.prepare'
        prepared.mkdir(parents=True, exist_ok=True)
        (prepared / staging.KEEP_DATABASE).unlink(missing_ok=True)
        if keep:
            (prepared / staging.KEEP_DATABASE).write_text('')
        if catalogue:
            (prepared / staging.STORE_CATALOG).write_text(catalogue)
        mount = self.root / 'volume'
        mount.mkdir(exist_ok=True)
        (mount / 'table').write_bytes(b'x' * 8192)
        commands = []

        def run(args, **kwargs):
            if args[:2] == ['docker', 'compose']:
                args = args[10:]
            commands.append((args, kwargs.get('data')))
            if fail and fail in args:
                raise subprocess.CalledProcessError(1, ['docker'])
            if args[:3] == ['docker', 'volume', 'ls']:
                return 'other\n' + ('oteryn-staging_data\n' if volume else '')
            if '{{.Mountpoint}}' in args:
                return f'{mount}\n'
            if 'pg_dump' in args:
                kwargs['stdout'].write(b'dump bytes')
            if 'pg_restore' in args:
                self.assertEqual(kwargs['stdin'].read(), b'dump bytes')
            if staging.PASSWORD_RANGES_FRESH in args:
                return 't\n'
            return subprocess.CompletedProcess([], 0)

        self.commands = commands
        with patch.object(staging, 'run', side_effect=run), patch.object(staging, 'install_tls'), \
                patch.object(staging, 'wait_ready'), \
                patch.object(staging, 'seed_accounts',
                             side_effect=lambda *_: commands.append((['seed_accounts'], None))):
            staging.replace_live_stack(directory, sha, 'smtp', {}, b'sample SQL', {}, prepared)
        return commands

    def ran(self, word):
        return [index for index, (args, data) in enumerate(self.commands) if word in args or word == data]

    def removed_volumes(self):
        return [args[-1].removeprefix('oteryn-staging_') for args, _ in self.commands
                if args[:3] == ['docker', 'volume', 'rm']]

    def test_first_install_of_a_kept_database_is_recorded_only_when_seeded(self):
        staging = self.staging
        with self.assertRaises(staging.Refusal):
            self.kept_deploy(volume=False, fail='store-catalog', catalogue='{}')
        self.assertTrue(self.ran('seed_accounts'))
        self.assertEqual(staging.database_state(), {'state': 'pending', 'sha': SHA, 'catalogue': None, 'data': 'sample'})
        # The half-seeded volume is dropped, not migrated, dumped or served.
        self.kept_deploy(volume=True, catalogue='{}')
        self.assertEqual(self.removed_volumes(), ['data', 'trust', 'mail_tls', 'browser_tls'])
        self.assertFalse(self.ran('pg_dump'))
        for word in ('seed_accounts', 'store-catalog', staging.REGISTRATION_POLICY, b'sample SQL'):
            self.assertEqual(len(self.ran(word)), 1, word)
        self.assertEqual(staging.database_state(), {
            'state': 'complete', 'sha': SHA, 'catalogue': hashlib.sha256(b'{}').hexdigest(), 'data': 'sample'})
        self.assertEqual(stat.S_IMODE((self.root / staging.DATABASE_STATE).stat().st_mode), 0o600)

    def test_later_deploy_dumps_then_migrates_and_never_seeds_over_users(self):
        staging = self.staging
        self.kept_deploy(volume=False, catalogue='{}')
        newer = 'b' * 40
        self.kept_deploy(sha=newer, catalogue='{}')
        self.assertEqual(self.removed_volumes(), ['trust', 'mail_tls', 'browser_tls'])
        dump, check, migrate = (self.ran(word)[0] for word in ('pg_dump', 'pg_restore', 'migrate'))
        self.assertLess(self.ran('postgres')[0], dump)
        self.assertLess(dump, check)
        self.assertLess(check, migrate)
        self.assertEqual(self.commands[dump][0][3:], ['pg_dump', '-Fc', '-U', 'portal', '-d', staging.PORTAL_DB])
        self.assertEqual(len(self.ran('install-legal-pages')), 1)
        for word in ('seed_accounts', 'store-catalog', staging.REGISTRATION_POLICY, b'sample SQL'):
            self.assertFalse(self.ran(word), word)
        dumps = self.root / staging.DUMPS
        saved, = dumps.iterdir()
        # The name carries the build whose schema the dump holds.
        self.assertRegex(saved.name, r'\A\d{8}T\d{6}Z-aaaaaaaa\.dump\Z')
        self.assertEqual(saved.read_bytes(), b'dump bytes')
        self.assertEqual([stat.S_IMODE(path.stat().st_mode) for path in (dumps, saved)], [0o700, 0o600])
        self.assertEqual(staging.database_state()['sha'], newer)
        # A changed catalogue file is imported once.
        self.kept_deploy(sha=newer, catalogue='{"new": 1}')
        self.assertEqual(len(self.ran('store-catalog')), 1)
        self.kept_deploy(sha=newer, catalogue='{"new": 1}')
        self.assertFalse(self.ran('store-catalog'))

    def test_a_failed_migration_keeps_the_name_of_the_last_migrated_build(self):
        staging = self.staging
        self.kept_deploy(volume=False)
        newer = 'b' * 40
        with self.assertRaises(subprocess.CalledProcessError):
            self.kept_deploy(sha=newer, fail='migrate')
        self.assertEqual(staging.database_state(), {'state': 'complete', 'sha': SHA, 'catalogue': None, 'data': 'sample'})
        dumps = self.root / staging.DUMPS

        def partial():
            return sorted(path.name.endswith('-aaaaaaaa-partial.dump') for path in dumps.iterdir())

        # The dump of the first attempt is clean. The retry dumps what that migration left.
        self.assertEqual(partial(), [False])
        for path in dumps.iterdir():
            path.rename(path.with_name('20260101T000000Z-aaaaaaaa.dump'))
        with self.assertRaises(subprocess.CalledProcessError):
            self.kept_deploy(sha=newer, fail='migrate')
        self.assertEqual(partial(), [False, True])
        # A failure after the migration leaves the newer schema and its name.
        with self.assertRaises(subprocess.CalledProcessError):
            self.kept_deploy(sha=newer, fail='install-legal-pages')
        self.assertEqual(staging.database_state(), {'state': 'complete', 'sha': newer, 'catalogue': None, 'data': 'sample'})
        # That migration succeeded, so the next dump carries no mark.
        self.assertFalse((self.root / staging.MIGRATION_UNFINISHED).exists())
        for path in dumps.iterdir():
            path.unlink()
        self.kept_deploy(sha=newer)
        saved, = dumps.iterdir()
        self.assertRegex(saved.name, r'-bbbbbbbb\.dump\Z')
        # A first install still starts over after either failure.
        for fail in ('migrate', 'install-legal-pages'):
            (self.root / staging.DATABASE_STATE).unlink()
            with self.assertRaises(subprocess.CalledProcessError):
                self.kept_deploy(volume=False, fail=fail)
            self.assertEqual(staging.database_state()['state'], 'pending')

    def test_a_kept_database_has_a_long_migration_limit_that_also_ends_the_container(self):
        staging = self.staging
        self.kept_deploy(volume=False)
        self.assertFalse(self.ran('oteryn-staging_migrate'))
        self.kept_deploy(sha='b' * 40)
        remove = ['docker', 'container', 'rm', '--force', 'oteryn-staging_migrate']
        migrate, = self.ran('migrate')
        self.assertEqual(self.commands[migrate][0], [
            'run', '--rm', '--no-deps', '-T', '--name', 'oteryn-staging_migrate', 'portal', 'migrate'])
        self.assertEqual([args for args, _ in self.commands].index(remove), migrate - 1)
        limits = []

        def expire(args, **kwargs):
            commands.append(args)
            if args[-1] == 'migrate':
                limits.append(kwargs['timeout'])
                raise subprocess.TimeoutExpired(args, kwargs['timeout'])

        commands = []
        with patch.object(staging, 'run', side_effect=expire), \
                self.assertRaisesRegex(staging.Refusal, 'not migrated in time'):
            staging.migrate_kept_database(self.root)
        self.assertGreaterEqual(limits[0], 3600)
        self.assertEqual(commands[-1], remove)

    def test_failed_dump_stops_before_migrations_and_removes_nothing(self):
        staging = self.staging
        self.kept_deploy(volume=False)
        dumps = self.root / staging.DUMPS
        dumps.mkdir(mode=0o700)
        old = [f'2026010{day}T000000Z-aaaaaaaa.dump' for day in range(1, 9)]
        for name in old:
            (dumps / name).write_text('old')
        (dumps / '.partial-stale').write_text('partial')
        for fail in ('pg_dump', 'pg_restore'):
            with self.subTest(fail=fail), self.assertRaisesRegex(staging.Refusal, 'no migration was run'):
                self.kept_deploy(sha='b' * 40, fail=fail)
            self.assertFalse(self.ran('migrate'))
            self.assertNotIn('data', self.removed_volumes())
            self.assertEqual(sorted(path.name for path in dumps.iterdir()), old)
            self.assertEqual(staging.database_state(), {'state': 'complete', 'sha': SHA, 'catalogue': None, 'data': 'sample'})
        self.kept_deploy(sha='b' * 40)
        names = sorted(path.name for path in dumps.iterdir())
        self.assertEqual(len(names), staging.DUMPS_KEPT)
        self.assertEqual(names[:-1], old[-6:])
        dumps.chmod(0o755)
        with self.assertRaisesRegex(staging.Refusal, '0700'):
            self.kept_deploy(sha='b' * 40)
        self.assertFalse(self.ran('migrate'))

    def test_rotation_never_drops_the_newest_dump_without_partial(self):
        staging = self.staging
        self.kept_deploy(volume=False)
        dumps = self.root / staging.DUMPS
        dumps.mkdir(mode=0o700)
        older, clean = '20250101T000000Z-aaaaaaaa.dump', '20250102T000000Z-aaaaaaaa.dump'
        partial = [f'2025020{day}T000000Z-aaaaaaaa-partial.dump' for day in range(1, 8)]
        for name in (older, clean, *partial):
            (dumps / name).write_text('old')
        (self.root / staging.MIGRATION_UNFINISHED).write_text('')
        self.kept_deploy(sha='b' * 40)
        names = sorted(path.name for path in dumps.iterdir())
        self.assertEqual(len(names), staging.DUMPS_KEPT)
        self.assertEqual(names[:-1], [clean, *partial[2:]])
        self.assertTrue(names[-1].endswith('-partial.dump'))

    def test_readme_restore_block_fails_closed(self):
        readme = (HERE / 'README.md').read_text()
        block = readme.split('### Going back to the previous build\n')[1]
        block = block.split('```sh\n')[1].split('```\n')[0]
        tools = self.root / 'tools'
        tools.mkdir()
        calls = self.root / 'calls'
        for name in ('docker', 'python3'):
            (tools / name).write_text(
                '#!/bin/sh\n'
                'if [ "$1" = "-" ]; then exec /usr/bin/python3 -; fi\n'
                'case "$1" in staging-deploy.py) flock -n deployment.lock true || exit 2 ;;\n'
                '  *) if flock -n deployment.lock true; then exit 3; fi ;; esac\n'
                'echo "$0 $*" >> "$CALLS"\n'
                'case "$*" in *"$FAIL"*) exit 1 ;; esac\n'
                'case "$*" in "ps "*worker*) echo id-worker ;; esac\n')
            (tools / name).chmod(0o755)
        marker = self.root / 'migration-unfinished'

        def restore(dump, content='dump', fail='never', partial='no', marked=True):
            calls.write_text('')
            marker.unlink(missing_ok=True)
            if marked:
                marker.write_text('')
            (self.root / 'x.dump').unlink(missing_ok=True)
            if content is not None:
                (self.root / dump).write_text(content)
            script = (block.replace('/opt/oteryn-staging', str(self.root))
                      .replace('dumps/<UTC time>-<build>.dump', dump)
                      .replace('allow_partial=no', f'allow_partial={partial}')
                      .replace('<older full-sha>', SHA))
            result = subprocess.run(['bash', '-c', script], capture_output=True, env={
                'PATH': f'{tools}:/usr/bin:/bin', 'CALLS': str(calls), 'FAIL': fail})
            return result.returncode, calls.read_text()

        receipt = self.root / 'database-state.json'
        state = dict(state='complete', sha=SHA, catalogue='a' * 64, data='real')
        self.staging.write_database_state(**state)
        with (self.root / 'deployment.lock').open('a') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            code, ran = restore('x.dump')
            self.assertNotEqual(code, 0)
            self.assertEqual(ran, '')
        # A container the failed deploy removed is skipped, an existing one stopped.
        code, ran = restore('x.dump')
        self.assertEqual(code, 0)
        self.assertEqual([line for line in ran.splitlines() if ' stop ' in line],
                         [f'{tools}/docker stop id-worker'])
        self.assertIn('--deploy-only', ran)
        self.assertNotIn('dropdb', ran)
        self.assertIn('pg_restore -U portal -d portal_restore_', ran)
        self.assertLess(ran.index('--exit-on-error'), ran.index('ALTER DATABASE'))
        swap, = [line for line in ran.splitlines() if 'ALTER DATABASE' in line]
        self.assertIn('--single-transaction', swap)
        self.assertEqual(swap.count('ALTER DATABASE'), 2)
        self.assertIn('ALTER DATABASE portal_e2e_staging RENAME TO portal_previous_', ran)
        self.assertIn('RENAME TO portal_e2e_staging', ran)
        self.assertEqual(json.loads(receipt.read_text()), dict(state, catalogue=None))
        self.assertEqual(stat.S_IMODE(receipt.stat().st_mode), 0o600)
        self.assertFalse(marker.exists())
        # A restored partial schema keeps the mark, so its dumps are not named clean.
        self.assertEqual(restore('x-partial.dump', partial='yes')[0], 0)
        self.assertTrue(marker.exists())
        for case in ({'dump': 'absent.dump', 'content': None}, {'dump': 'x.dump', 'content': ''},
                     {'dump': 'x-partial.dump'}, {'dump': 'x.dump', 'fail': '--list'},
                     {'dump': 'x.dump', 'fail': 'stop id-worker'}):
            with self.subTest(case=case):
                code, ran = restore(**case)
                self.assertNotEqual(code, 0)
                self.assertNotIn('dropdb', ran)
                self.assertTrue(marker.exists())
        # Going back from a successful deploy starts without the mark.
        for fail in ('ALTER DATABASE', 'createdb', '--exit-on-error'):
            for marked in (True, False):
                with self.subTest(fail=fail, marked=marked):
                    code, ran = restore('x.dump', fail=fail, marked=marked)
                    self.assertNotEqual(code, 0)
                    self.assertNotIn('deploy', ran)
                    self.assertNotIn('dropdb', ran)
                    if fail != 'ALTER DATABASE':
                        self.assertNotIn('ALTER DATABASE', ran)
                    self.assertTrue(marker.exists())

    def test_kept_database_refusals_leave_the_serving_stack(self):
        staging = self.staging
        current = self.root / 'run' / 'current'

        def refused(error, message, **options):
            staging.write(current, SHA + '\n')
            with self.assertRaisesRegex(error, message):
                self.kept_deploy(**options)
            self.assertFalse(self.ran('down'))
            self.assertFalse(self.removed_volumes())
            self.assertEqual(staging.pointer('current'), SHA)

        (self.root / 'run').mkdir()
        refused(staging.Refusal, 'without database-state.json')
        refused(subprocess.CalledProcessError, '', fail='ls')
        self.kept_deploy(volume=False)
        with patch.object(staging.shutil, 'disk_usage', return_value=Mock(free=staging.DUMP_MARGIN)):
            refused(staging.Refusal, 'free disk space')
        refused(subprocess.CalledProcessError, '', fail='{{.Mountpoint}}')
        # Losing or clearing host.json must not silently discard the rows.
        refused(staging.Refusal, 'no longer keeps the database', keep=False)
        for content in ('{', '{}', '{"state": "done", "sha": "%s", "catalogue": null}' % SHA):
            (self.root / staging.DATABASE_STATE).write_text(content)
            refused(staging.Refusal, 'database-state.json is invalid')
        (self.root / staging.DATABASE_STATE).unlink()
        self.kept_deploy(keep=False)
        self.assertIn('data', self.removed_volumes())
        self.assertFalse((self.root / staging.DATABASE_STATE).exists())

    def test_character_file_refuses_duplicates_and_malformed_lines(self):
        staging = self.staging
        key = 'PORTAL_OAUTH_CONFIG'
        for content in (f'{key}=one\n{key}=two\n', f'{key} no separator\n', '# comment only\n'):
            with self.subTest(content=content), self.root_character_file(content):
                with self.assertRaises(staging.Refusal):
                    staging.configure(self.root, SHA)

    def test_character_login_profile_publishes_only_loopback_and_mounts_by_role(self):
        staging = self.staging
        tls = staging.CHARACTER_TLS_DIRECTORY
        state = staging.CHARACTER_STATE_DIRECTORY
        values = {
            'PORTAL_OAUTH_CONFIG': '{"enabled":true,"clients":[{"client_id":"019a0000-0000-7000-8000-0000000c11e7",'
                                   '"redirect_uris":["http://127.0.0.1/$literal"]}]}',
            'GATEWAY_NATIVE_LOGIN_ENABLED': 'true', 'GATEWAY_NATIVE_PROTOCOL3_ENABLED': 'true',
            'PORTAL_NATIVE_PROTOCOL3_ENABLED': 'true', 'PORTAL_GAME_TICKETS_ENABLED': 'true',
            'PORTAL_NATIVE_ADMISSIONS_ENABLED': 'true', 'PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED': 'true',
            'GAME_AUTH_NATIVE_EVIDENCE_ENABLED': 'true',
            'GAME_AUTH_NATIVE_EVIDENCE_MTLS_CLIENT_IDENTITY': 'evidence.fixture.invalid',
            'PORTAL_LCFA_INTERNAL_IDENTITY': 'lcfa.fixture.invalid',
            'OTERYN_LCFA_SOURCE_AUTHORITY': 'fixture-portfolio',
            'OTERYN_PLATFORM_BASE_URL': 'http://127.0.0.1:8091',
            'PORTAL_NATIVE_ADMISSION_BIND': '127.0.0.1:8091', staging.GATEWAY_BIND: '0.0.0.0:18081',
            staging.CHARACTER_TLS_BIND: '0.0.0.0:18444', staging.NATIVE_TLS_BIND: '0.0.0.0:18445',
            'OTERYN_NATIVE_TLS_MAX_CONNECTIONS': '512',
            staging.GATEWAY_TOKEN: f'{tls}/gateway-token', staging.GATEWAY_HASH: f'{tls}/gateway-hash',
            staging.CUSTODY: f'{state}/custody/issuer', staging.WRAPPING_KEY: f'{tls}/wrapping-key',
            staging.WITNESS: f'{state}/witness',
            **{key: f'{tls}/{key}.pem' for key in (*staging.CHARACTER_TLS_FILES, *staging.NATIVE_TLS_FILES)},
        }
        private = {key for key in values if key.endswith('_KEY_FILE')} | {staging.GATEWAY_TOKEN,
                                                                           staging.GATEWAY_HASH}

        def metadata(path, key):
            if key in ('character-services-tls', 'character-services-state'):
                return Mock(st_mode=stat.S_IFDIR | 0o700, st_uid=0, st_gid=0)
            if key in ('witness', 'custody'):
                return Mock(st_mode=stat.S_IFDIR | 0o700, st_uid=10001)
            if key in private:
                return Mock(st_mode=stat.S_IFREG | 0o600, st_uid=10001, st_size=1)
            return Mock(st_mode=stat.S_IFREG | 0o644, st_uid=0, st_size=1)

        with self.root_character_file(''.join(f'{k}={v}\n' for k, v in values.items())), \
                patch.object(staging, 'staging_character_metadata', side_effect=metadata):
            *_, sensitive = staging.configure(self.root, SHA)
        self.assertTrue({value for value in values.values() if len(value) >= 16}.issubset(sensitive))
        overlay = self.root / staging.CHARACTER_COMPOSE
        self.assertEqual(overlay.stat().st_mode & 0o777, 0o600)

        (self.root / 'staging.compose.yml').write_bytes((HERE / 'staging.compose.yml').read_bytes())
        def compose_config(**kwargs):
            return json.loads(staging.compose(self.root, 'config', '--format', 'json', output=True, **kwargs))

        self.assertNotIn('staging-gateway', compose_config()['services'])
        env = {'COMPOSE_PROFILES': 'character-services'}
        services = compose_config(env=env)['services']
        for service in ('portal', 'portal-public'):
            self.assertEqual(services[service]['environment']['OTERYN_ACCOUNT_CHARACTERS_AUTHORITY'],
                             values['OTERYN_LCFA_SOURCE_AUTHORITY'])
        relay = services['character-services']
        self.assertEqual({(port['host_ip'], str(port['published'])) for port in relay['ports']},
                         {('127.0.0.1', '18444'), ('127.0.0.1', '18445'), ('127.0.0.1', '18081')})
        self.assertNotIn('ports', services['portal-public'])
        # Compose escapes dollars when reserializing its resolved model.
        portal = dict(line.split('=', 1) for line in (self.root / 'portal.env').read_text().splitlines())
        self.assertEqual(portal['PORTAL_OAUTH_CONFIG'], values['PORTAL_OAUTH_CONFIG'])
        self.assertEqual(services['portal-public']['environment']['PORTAL_OAUTH_CONFIG'].replace('$$', '$'),
                         values['PORTAL_OAUTH_CONFIG'])
        self.assertEqual(services['portal-public']['environment']['PORTAL_NATIVE_PROTOCOL3_ENABLED'], 'true')
        self.assertEqual(services['portal']['environment']['PORTAL_NATIVE_ADMISSIONS_ENABLED'], 'false')
        self.assertEqual(services['staging-gateway']['network_mode'], 'service:portal-public')
        self.assertEqual(set(services['staging-gateway']['environment']),
                         set(staging.CHARACTER_GATEWAY_KEYS) | {'OTERYN_ENV'})
        self.assertEqual({m['target'] for m in services['staging-gateway']['volumes']},
                         {values[staging.GATEWAY_TOKEN]})
        public_files = {m['target']: m for m in services['portal-public']['volumes']}
        self.assertNotIn(values[staging.GATEWAY_TOKEN], public_files)
        self.assertTrue(public_files[values[staging.GATEWAY_HASH]]['read_only'])
        self.assertFalse(public_files[values[staging.WITNESS]].get('read_only', False))
        self.assertFalse(public_files[f'{state}/custody'].get('read_only', False))

        (self.root / 'run').mkdir()
        tunnel = {'COMPOSE_PROFILES': 'edge-tunnel'}
        prepared = self.root / '.prepare'
        prepared.mkdir()
        # The deploy worker writes this configuration into its prepared directory.
        for name in (staging.CHARACTER_COMPOSE, staging.CHARACTER_GATEWAY_ENV):
            (self.root / name).replace(prepared / name)
        with patch.object(staging, 'tunnel_environment', return_value=tunnel), \
                patch.object(staging, 'compose') as compose, patch.object(staging, 'run'), \
                patch.object(staging, 'qualify'), patch.object(staging, 'verify_build'), \
                patch.object(staging, 'install_tls'), patch.object(staging, 'wait_ready'):
            staging.replace_stack(self.root, SHA, 'smtp', {}, b'sample SQL', prepared=prepared)
        compose.assert_any_call(self.root, *staging.STAGING_PSQL, data=staging.GAME_LCFA_HANDOFF)
        stack, tunnel_up = compose.call_args_list[-2:]
        self.assertEqual(stack.args[-2:], ('character-services', 'staging-gateway'))
        self.assertNotIn('cloudflared', stack.args)
        self.assertEqual(stack.kwargs['env']['COMPOSE_PROFILES'], 'edge-tunnel,character-services')
        # The tunnel opens last, after the origin serves its required assets.
        self.assertEqual(tunnel_up.args[-1], 'cloudflared')
        self.assertEqual(tunnel_up.kwargs['env']['COMPOSE_PROFILES'], 'edge-tunnel,character-services')

        (self.root / 'character-services.env').unlink()
        staging.configure(self.root, SHA)
        self.assertFalse(overlay.exists())
        self.assertFalse((self.root / staging.CHARACTER_GATEWAY_ENV).exists())

    def control_agent(self, name='game-1', **changes):
        agent = {
            'cn': f'oteryn-admin-agent/{name}', 'identity': {'san': f'{name}.agent.fixture.invalid'},
            'allowed_worlds': ['019a0000-0000-7001-8000-000000000001'], 'allowed_nodes': ['node-a$b'],
            'result_key': {'public_key': '11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo',
                           'not_before': 1, 'not_after': 4102444800},
        }
        agent.update(changes)
        return {key: value for key, value in agent.items() if value is not None}

    def control_values(self):
        staging = self.staging
        tls = staging.CHARACTER_TLS_DIRECTORY
        return {
            'PORTAL_ADMIN_CONTROL_ENABLED': 'true',
            'PORTAL_ADMIN_CONTROL_AGENTS_JSON': json.dumps([self.control_agent()]),
            'PORTAL_ADMIN_CONTROL_SIGNER_KEY_FILE': f'{tls}/admin-signer.seed',
            'PORTAL_ADMIN_CONTROL_SIGNER_KEY_ID': 'platform-admin-signer-1',
            'PORTAL_ADMIN_CONTROL_SIGNER_NOT_BEFORE': '1',
            'PORTAL_ADMIN_CONTROL_SIGNER_NOT_AFTER': '4102444800',
            'PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS': '["world.broadcast"]',
            'PORTAL_ADMIN_CONTROL_CATALOG_READS': 'true',
            'PORTAL_ADMIN_CONTROL_AGENT_LOST_AFTER_SECONDS': '45',
            'PORTAL_LCFA_INTERNAL_IDENTITY': 'lcfa.fixture.invalid',
            'OTERYN_LCFA_SOURCE_AUTHORITY': 'fixture-portfolio',
            staging.CHARACTER_TLS_BIND: '0.0.0.0:18444',
            **{key: f'{tls}/{key}.pem' for key in staging.CHARACTER_TLS_FILES},
        }

    def configure_control(self, values, *, admin=True, seed=None):
        staging = self.staging
        (self.root / 'public-origin').write_text('https://portal.fixture.invalid\n')
        if admin:
            (self.root / 'admin-origin').write_text('https://staff.fixture.invalid\n')
        else:
            (self.root / 'admin-origin').unlink(missing_ok=True)
        key_info = {'st_mode': stat.S_IFREG | 0o400, 'st_uid': 10001, 'st_size': 32, **(seed or {})}

        def metadata(path, key):
            if key in ('character-services-tls', 'character-services-state'):
                return Mock(st_mode=stat.S_IFDIR | 0o700, st_uid=0, st_gid=0)
            if key in ('PORTAL_ADMIN_CONTROL_SIGNER_KEY_FILE', staging.HOST_OPS_KEY_FILE):
                return Mock(**key_info)
            if key.endswith('_KEY_FILE'):
                return Mock(st_mode=stat.S_IFREG | 0o600, st_uid=10001, st_size=1)
            return Mock(st_mode=stat.S_IFREG | 0o644, st_uid=0, st_size=1)

        content = ''.join(f'{k}={v}\n' for k, v in values.items())
        with self.root_character_file(content), \
                patch.object(staging, 'staging_character_metadata', side_effect=metadata), \
                patch.object(staging, 'test_accounts', return_value={}), \
                patch.object(staging.secrets, 'token_urlsafe', return_value='fixed'), \
                patch.object(staging, 'random_hex_key', return_value='0' * 64):
            return staging.configure(self.root, SHA)[-1]

    def generated_files(self):
        names = ('portal.env', 'public.env', 'worker.env', self.staging.CHARACTER_COMPOSE)
        return {name: (self.root / name).read_bytes() if (self.root / name).exists() else None
                for name in names}

    def test_ed25519_public_keys_are_checked_as_points(self):
        check = self.staging.ed25519_public_key
        # RFC 8032 test 1 and the base point.
        for good in ('d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a',
                     '5866666666666666666666666666666666666666666666666666666666666666'):
            self.assertTrue(check(bytes.fromhex(good)), good)
        p = 2**255 - 19
        small = [y.to_bytes(32, 'little') for y in (0, 1, p - 1)]
        # y=2 has no x on the curve; p+1 is a non-canonical y.
        for bad in (*small, (2).to_bytes(32, 'little'), (p + 1).to_bytes(32, 'little'),
                    bytes.fromhex('26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc05')):
            self.assertFalse(check(bad), bad.hex())
        with self.assertRaisesRegex(self.staging.Refusal, 'PORTAL_ADMIN_CONTROL_AGENTS_JSON.*curve point'):
            self.staging.require_admin_agent(self.control_agent(
                result_key={'public_key': 'A' * 43, 'not_before': 1, 'not_after': 4102444800}))

    def test_operation_names_are_checked_against_the_catalogue_before_teardown(self):
        staging = self.staging
        source = (HERE.parents[1] / staging.ADMIN_CATALOG).read_text()
        known = staging.admin_operation_names(source)
        for name in ('world.broadcast', 'staff.ban', 'character.transfer.placement',
                     'character.deletion.status.get'):
            self.assertIn(name, known)
        # Phase 1 rows exist in the catalogue but the portal refuses them here.
        self.assertNotIn('world.list', known)
        overlay = self.root / staging.CHARACTER_COMPOSE
        for names, refused in ((['world.broadcast'], None), (['world.invented'], 'world.invented')):
            overlay.write_text(json.dumps({'services': {'portal-public': {'environment': {
                staging.ADMIN_OPERATIONS: json.dumps(names)}}}}))
            with patch.object(staging, 'git', return_value=source) as git:
                if refused:
                    with self.assertRaisesRegex(staging.Refusal, f'{staging.ADMIN_OPERATIONS}.*{refused}'):
                        staging.require_known_operations(self.root, self.root, SHA)
                else:
                    staging.require_known_operations(self.root, self.root, SHA)
            git.assert_called_once_with(self.root, 'show', f'{SHA}:{staging.ADMIN_CATALOG}')
        deploy = (HERE / 'staging-deploy.py').read_text()
        self.assertLess(deploy.index('require_known_operations(prepared, checkout, sha)'),
                        deploy.rindex('replace_stack(directory, sha, smtp_password'))

    def test_admin_control_on_a_production_host_names_the_character_file(self):
        self.staging.PRODUCTION_STATE.mkdir(parents=True)
        with self.assertRaises(self.staging.Refusal) as error:
            self.staging.admin_control(self.control_values(), {}, {})
        self.assertTrue(str(error.exception).startswith('character-services.env: PORTAL_ADMIN_CONTROL_ENABLED'))
        self.assertNotIn('host.json', str(error.exception))

    def test_admin_control_reaches_only_the_staff_portal_and_the_worker_flag(self):
        staging = self.staging
        values = self.control_values() | {
            # Other peers of the same listener keep their own identities.
            'GAME_AUTH_NATIVE_EVIDENCE_MTLS_CLIENT_IDENTITY': 'evidence.fixture.invalid',
            'GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_IDENTITIES': '{"scope.fixture.invalid":["scope"]}',
        }
        sensitive = self.configure_control(values)
        control = {key: values[key] for key in staging.ADMIN_CONTROL_KEYS}
        self.assertIn(control[staging.ADMIN_AGENTS], sensitive)
        self.assertTrue({value for value in control.values() if len(value) >= 16}.issubset(sensitive))
        self.assertFalse({'true', '1', '45'} & set(sensitive))
        for name in ('portal.env', 'public.env', 'worker.env'):
            self.assertNotIn('PORTAL_ADMIN_CONTROL', (self.root / name).read_text(), name)
        services = json.loads((self.root / staging.CHARACTER_COMPOSE).read_text())['services']
        public = services['portal-public']
        # Compose reads "$$" in an overlay as one "$".
        self.assertEqual(public['environment'], {k: v.replace('$', '$$') for k, v in control.items()}
                         | {'OTERYN_ADMIN_INTEGRITY_FLAGS': 'true'})
        target = values['PORTAL_ADMIN_CONTROL_SIGNER_KEY_FILE']
        mount = next(m for m in public['volumes'] if m['target'] == target)
        self.assertTrue(mount['read_only'])
        self.assertEqual(mount['source'], str(self.root / 'character-services-tls' / 'admin-signer.seed'))
        self.assertEqual(services['worker'], {'environment': {
            'PORTAL_ADMIN_CONTROL_ENABLED': 'true', 'OTERYN_ADMIN_INTEGRITY_FLAGS': 'true'}})
        for name, service in services.items():
            if name != 'portal-public':
                self.assertNotIn(target, [m['target'] for m in service.get('volumes', [])], name)
                self.assertNotIn('SIGNER', json.dumps(service), name)

        (self.root / 'staging.compose.yml').write_bytes((HERE / 'staging.compose.yml').read_bytes())
        resolved = json.loads(staging.compose(self.root, 'config', '--format', 'json', output=True))['services']
        self.assertEqual(resolved['portal-public']['environment']['PORTAL_ADMIN_CONTROL_AGENTS_JSON']
                         .replace('$$', '$'), values['PORTAL_ADMIN_CONTROL_AGENTS_JSON'])
        self.assertNotIn('PORTAL_ADMIN_CONTROL_ENABLED', resolved['portal']['environment'])
        self.assertEqual(resolved['worker']['environment']['PORTAL_ADMIN_CONTROL_ENABLED'], 'true')

    def test_admin_control_is_refused_on_a_production_host(self):
        production = self.root / 'production-state'
        production.mkdir()
        with patch.object(self.staging, 'PRODUCTION_STATE', production):
            with self.assertRaisesRegex(self.staging.Refusal, 'PORTAL_ADMIN_CONTROL_ENABLED is for a test host'):
                self.configure_control(self.control_values())

    def test_admin_control_keeps_the_host_tunnel_settings(self):
        with patch.object(self.staging, 'host_settings', return_value=(False, {}, False, True)):
            self.configure_control(self.control_values())
        overlay = json.loads((self.root / self.staging.CHARACTER_COMPOSE).read_text())
        environment = overlay['services']['portal-public']['environment']
        self.assertEqual(environment['OTERYN_TRUSTED_PROXY_MODE'], 'cloudflare-tunnel')
        self.assertEqual(environment['PORTAL_ADMIN_CONTROL_ENABLED'], 'true')

    def test_admin_control_off_leaves_the_configuration_unchanged(self):
        staging = self.staging
        values = self.control_values()
        rest = {key: value for key, value in values.items() if key not in staging.ADMIN_CONTROL_KEYS}
        self.configure_control(rest)
        absent = self.generated_files()
        self.configure_control(values)
        self.assertNotEqual(self.generated_files(), absent)
        off = values | {'PORTAL_ADMIN_CONTROL_ENABLED': 'false',
                        'PORTAL_ADMIN_CONTROL_AGENTS_JSON': 'not read while off'}
        for settings in (off, {k: v for k, v in off.items() if k != 'PORTAL_ADMIN_CONTROL_ENABLED'}):
            self.configure_control(settings)
            self.assertEqual(self.generated_files(), absent)

    def test_admin_control_refuses_an_incomplete_or_unsafe_configuration(self):
        staging = self.staging
        base = self.control_values()
        agents = 'PORTAL_ADMIN_CONTROL_AGENTS_JSON'
        signer = 'PORTAL_ADMIN_CONTROL_SIGNER_'
        required = [*(key for key in staging.ADMIN_CONTROL_KEYS if key != 'PORTAL_ADMIN_CONTROL_ENABLED'),
                    staging.CHARACTER_TLS_BIND, *staging.CHARACTER_TLS_FILES]
        cases = [({key: None}, 'missing') for key in required]
        cases += [
            ({'PORTAL_ADMIN_CONTROL_ENABLED': 'TRUE'}, 'must be true or false'),
            ({signer + 'KEY_ID': 'platform-admin-signer-x'}, 'KEY_ID'),
            ({signer + 'NOT_BEFORE': '+1'}, 'NOT_BEFORE'),
            ({signer + 'NOT_AFTER': '2'}, 'current signer window'),
            ({signer + 'NOT_BEFORE': '4102444799'}, 'current signer window'),
            ({signer + 'KEY_FILE': '/tmp/hidden'}, 'invalid container path'),
            ({signer + 'KEY_FILE': base[staging.CHARACTER_TLS_FILES[1]]}, 'distinct'),
            ({'PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS': 'world.broadcast'}, 'PHASE2'),
            ({'PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS': '["World.Broadcast"]'}, 'PHASE2'),
            ({'PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS': '["world.drain","world.drain"]'}, 'PHASE2'),
            ({'PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS': '[1]'}, 'PHASE2'),
            ({'PORTAL_ADMIN_CONTROL_CATALOG_READS': 'yes'}, 'CATALOG_READS'),
            ({'PORTAL_ADMIN_CONTROL_AGENT_LOST_AFTER_SECONDS': '0'}, 'LOST_AFTER'),
        ]
        good = self.control_agent()
        key = good['result_key']
        documents = [
            'hidden{', '{}', '[]', '[1]',
            '[{"cn":"oteryn-admin-agent/a","cn":"oteryn-admin-agent/a"}]',
            *(json.dumps([self.control_agent(**change)]) for change in (
                {'extra': 1}, {'cn': None}, {'result_key': None}, {'allowed_nodes': None},
                {'cn': 'oteryn-admin-agent/'}, {'cn': 'hidden-agent'},
                {'identity': {'spki': 'A' * 43}},
                {'identity': {'san': 'a.fixture.invalid', 'spki': 'A' * 43}},
                {'identity': {'san': '*.fixture.invalid'}}, {'identity': {'san': ['a.invalid']}},
                {'allowed_worlds': ['world-a']}, {'allowed_worlds': 'x'},
                {'allowed_worlds': ['019A0000-0000-7001-8000-000000000001']},
                {'allowed_nodes': ['']},
                {'result_key': key | {'extra': 1}}, {'result_key': key | {'public_key': 'A' * 42}},
                {'result_key': key | {'public_key': 'A' * 43 + '='}},
                {'result_key': key | {'public_key': 'A' * 42 + 'B'}},
                {'result_key': key | {'not_before': True}}, {'result_key': key | {'not_after': 2}},
                {'result_key': key | {'not_before': 4102444799}},
                {'result_key': key | {'not_after': 4102444800.0}},
            )),
        ]
        cases += [({agents: document}, agents) for document in documents]
        cases += [
            ({agents: json.dumps([good, good])}, 'repeats'),
            ({agents: json.dumps([good, self.control_agent('game-2', identity=good['identity'])])},
             'repeats an identity'),
            ({agents: json.dumps([self.control_agent(identity={'san': 'LCFA.fixture.invalid'})])},
             'repeats an identity'),
        ]
        for change, message in cases:
            values = {k: v for k, v in (base | change).items() if v is not None}
            with self.subTest(change=change):
                with self.assertRaisesRegex(staging.Refusal, message) as error:
                    self.configure_control(values)
                for secret in ('hidden', 'fixture.invalid', 'A' * 42):
                    self.assertNotIn(secret, str(error.exception))
                self.assertFalse((self.root / 'portal.env').exists())
        with self.assertRaisesRegex(staging.Refusal, 'admin-origin'):
            self.configure_control(base, admin=False)

    def test_admin_control_signer_key_must_be_private_and_is_never_read(self):
        staging = self.staging
        for seed in ({'st_mode': stat.S_IFREG | 0o640}, {'st_uid': 0}, {'st_mode': stat.S_IFLNK | 0o400},
                     {'st_size': 0}, {'st_size': 33}):
            with self.subTest(seed=seed), self.assertRaisesRegex(staging.Refusal, 'PORTAL_ADMIN|mount'):
                self.configure_control(self.control_values(), seed=seed)
        directory = self.root / 'character-services-tls'
        directory.mkdir()
        content = b'k' * 32
        (directory / 'admin-signer.seed').write_bytes(content)
        self.configure_control(self.control_values())
        for path in self.root.iterdir():
            if path.is_file():
                self.assertNotIn(content, path.read_bytes(), path.name)

    def test_admin_control_guide_matches_the_accepted_keys(self):
        lines = (HERE / 'ADMIN_CONTROL.md').read_text().splitlines()
        documented = [line.split('`', 2)[1] for line in lines if line.startswith('| `')]
        self.assertCountEqual(documented, self.staging.ADMIN_CONTROL_KEYS)

    def test_character_staff_authority_stays_sample_without_lcfa_handoff(self):
        staging = self.staging
        with self.root_character_file('OTERYN_LCFA_SOURCE_AUTHORITY=fixture-portfolio\n'):
            staging.configure(self.root, SHA)
        portal = dict(line.split('=', 1) for line in (self.root / 'portal.env').read_text().splitlines())
        self.assertEqual(portal['OTERYN_LCFA_SOURCE_AUTHORITY'], 'fixture-portfolio')
        self.assertEqual(portal['OTERYN_ACCOUNT_CHARACTERS_AUTHORITY'], 'staging-sample')

    def test_character_listener_refuses_incomplete_tls_and_non_loopback_gateway_issuer(self):
        staging = self.staging
        with self.root_character_file(f'{staging.NATIVE_TLS_BIND}=0.0.0.0:18445\n'):
            with self.assertRaisesRegex(staging.Refusal, 'missing OTERYN_NATIVE_TLS_CERT_FILE'):
                staging.configure(self.root, SHA)
        config = ('GATEWAY_NATIVE_LOGIN_ENABLED=true\nGATEWAY_LISTEN_ADDR=0.0.0.0:18081\n'
                  'OTERYN_PLATFORM_SERVICE_TOKEN_FILE=fixture\nPORTAL_GATEWAY_TOKEN_SHA256_FILE=fixture\n'
                  'OTERYN_PLATFORM_BASE_URL=https://external.invalid\n')
        with self.root_character_file(config), self.assertRaisesRegex(staging.Refusal, 'loopback admission'):
            staging.configure(self.root, SHA)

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

    def test_staff_email_guard_uses_the_deployed_worker_origin(self):
        staging = self.staging
        guard = 'OTERYN_ADMIN_ACCOUNT_EMAIL_WORKER_ORIGIN'
        setting = 'OTERYN_PUBLIC_ORIGIN'
        for origin in (staging.ORIGIN, 'https://staging.example.com'):
            with self.subTest(origin=origin):
                if origin != staging.ORIGIN:
                    (self.root / 'public-origin').write_text(origin + '\n')
                with patch.object(staging, 'env_file') as write_env, \
                        patch.object(staging, 'test_accounts', return_value={}):
                    staging.configure(self.root, SHA)
                settings = {args[1]: args[2] for args, _ in write_env.call_args_list}
                self.assertEqual(settings['worker.env'][setting], origin)
                self.assertEqual(settings['portal.env'][setting], staging.ORIGIN)
                self.assertEqual(settings['portal.env'][guard], origin)
                self.assertEqual(settings['public.env'].get(guard, settings['portal.env'][guard]), origin)
                self.assertEqual(settings['public.env'][setting], origin)

    def test_worker_email_links_use_public_origin(self):
        staging = self.staging
        compose = (HERE / 'staging.compose.yml').read_text()
        worker = compose.split('\n  worker:\n', 1)[1].split('\n  sample-feed:', 1)[0]
        self.assertIn('env_file:\n      - path: portal.env\n        format: raw', worker)
        self.assertIn('- path: worker.env\n        required: false', worker)
        # The worker exits on a lost database connection.
        self.assertIn('\n    restart: on-failure\n', worker)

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

    def test_a_redeploy_of_a_test_host_starts_nothing_beside_the_serving_stack(self):
        staging = self.staging
        for name, host in (('public-origin', 'test'), ('admin-origin', 'test-staff')):
            (self.root / name).write_text(f'https://{host}.oteryn.com\n')
        overlay = {'services': {'character-services': {'networks': {
            'net': {'ipv4_address': staging.EDGE_RELAY_NET_ADDRESS},
            'edge': {'ipv4_address': staging.EDGE_RELAY_ADDRESS}}}}}
        staging.host_tunnel(overlay)
        fixed = {name for name, service in overlay['services'].items()
                 if any('ipv4_address' in network for network in service['networks'].values())}
        self.assertEqual(fixed, {'portal-public', 'character-services'})
        directory = self.root / 'run' / SHA
        prepared = directory / '.prepare'
        prepared.mkdir(parents=True)
        # The setting is new here or already served: neither may touch the live stack.
        (self.root / staging.HOST_FILE).write_text('{"tunnel": "host"}')
        for attempt in ('switched on', 'redeployed'):
            staging.write(prepared / staging.CHARACTER_COMPOSE, json.dumps(overlay))
            commands, torn_down = [], []

            def run(args, **kwargs):
                if args[:2] == ['docker', 'compose']:
                    files = [args[index + 1] for index, word in enumerate(args) if word == '-f']
                    self.assertIn(staging.CHARACTER_COMPOSE, files[-1])
                    args = args[args.index(files[-1]) + 1:]
                    if args[0] == 'down':
                        torn_down.append(True)
                    elif not torn_down:
                        # Compose applies networks and fixed addresses for run and up.
                        self.assertEqual(args, ['config', '--quiet'])
                    if args[0] == 'run':
                        self.assertFalse(fixed & set(args), args)
                commands.append(args)
                return subprocess.CompletedProcess([], 0)

            with self.subTest(attempt=attempt), patch.object(staging, 'run', side_effect=run), \
                    patch.object(staging, 'production_idle'), patch.object(staging, 'qualify'), \
                    patch.object(staging, 'verify_build'), patch.object(staging, 'install_tls'), \
                    patch.object(staging, 'seed_accounts'), patch.object(staging, 'wait_ready'):
                staging.replace_stack(directory, SHA, 'smtp', {}, b'sample SQL', prepared=prepared)
                check, = (args for args in commands if args[-1] == 'check-image')
                self.assertEqual(check[:5], ['docker', 'run', '--rm', '--network', 'none'])
                self.assertEqual(check[-2], staging.image_tag(SHA))
                self.assertLess(commands.index(check), [args[0] for args in commands].index('down'))
                self.assertTrue([args for args in commands if args[0] == 'run' and args[-1] == 'migrate'])

    def test_stack_replaces_only_exact_volumes_and_migrates_seeds_serves(self):
        staging = self.staging
        directory = self.root / 'run'
        directory.mkdir()
        prepared = directory / '.prepare'
        prepared.mkdir()
        accounts = staging.test_accounts()
        fake_id = '019a0000-0000-7000-8000-000000000001'
        (prepared / staging.OAUTH_CLIENTS).write_text(json.dumps([fake_id]))

        def run(args, **kwargs):
            if args[-3:] == ['seed', 'account', '-']:
                return json.dumps({'accountId': fake_id})
            return subprocess.CompletedProcess([], 0)

        with patch.object(staging, 'run', side_effect=run) as command, \
                patch.object(staging, 'remote_heads', return_value=[('staging/current', SHA)]), \
                patch.object(staging, 'verify_build'), \
                patch.object(staging, 'install_tls'), patch.object(staging, 'wait_ready') as ready:
            staging.replace_stack(directory, SHA, 'smtp', accounts, b'sample SQL', prepared=prepared)
        commands = [entry.args[0] for entry in command.call_args_list]
        compose = [item[10:] for item in commands if item[:2] == ['docker', 'compose']]
        self.assertEqual(compose[:2], [
            ['run', '--rm', '--no-deps', '-T', service, 'check-image']
            for service in ('portal', 'portal-public')
        ])
        self.assertEqual(compose[2][0], 'down')
        self.assertEqual([item[-1] for item in compose[4:6]], ['migrate', 'install-legal-pages'])
        self.assertEqual(compose[6][5:7], ['seed', 'account'])
        registered = [json.loads(entry.kwargs['data']) for entry in command.call_args_list
                      if entry.args[0][-3:] == ['seed', 'oauth-native-client', '-']]
        self.assertEqual(registered, [{'clientId': fake_id}])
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
        self.assertEqual(command.call_args_list[2].kwargs['env'],
                         {'COMPOSE_PROFILES': 'edge-tunnel,character-services'})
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
        prepared = self.root / '.prepare'
        prepared.mkdir()
        tunnel = {'COMPOSE_PROFILES': 'edge-tunnel', 'STAGING_PROXY_MODE': 'cloudflare-tunnel',
                  'STAGING_TUNNEL_TOKEN_FILE': str(self.root / 'tunnel-token')}
        with patch.object(staging, 'tunnel_environment', return_value=tunnel), \
                patch.object(staging, 'compose') as compose, patch.object(staging, 'run'), \
                patch.object(staging, 'remote_heads', return_value=[('staging/current', SHA)]), \
                patch.object(staging, 'verify_build'), \
                patch.object(staging, 'install_tls'), patch.object(staging, 'wait_ready') as ready:
            ordering = Mock()
            ordering.attach_mock(compose, 'compose')
            ordering.attach_mock(ready, 'ready')
            staging.replace_stack(self.root, SHA, 'smtp', {}, b'sample SQL', prepared=prepared)
        self.assertEqual(compose.call_args_list[2], call(prepared, 'pull', 'cloudflared', env=tunnel))
        self.assertEqual(ordering.mock_calls[-3:], [
            call.compose(self.root, 'up', '-d', '--wait', '--wait-timeout', '90',
                         'portal', 'portal-public', 'worker', 'ingress', 'sample-feed', env=tunnel),
            call.ready(self.root),
            call.compose(self.root, 'up', '-d', '--wait', '--wait-timeout', '90',
                         'cloudflared', env=tunnel),
        ])

    def test_refresh_fixtures_uses_current_stack_and_retries_mail_restart(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        staging.write(directory.parent / 'current', SHA + '\n')
        staging.write(directory.parent / 'latest', 'b' * 40 + '\n')
        receipt = directory / staging.MAIL_TLS_RECEIPT
        receipt.touch()
        expired = staging.time.time() - 8 * 24 * 60 * 60
        os.utime(receipt, (expired, expired))
        restart = call(directory, 'restart', 'mail', 'portal', 'portal-public', 'worker')
        with patch.object(staging, 'production_idle'), patch.object(staging, 'install_tls') as tls, \
                patch.object(staging, 'wait_ready') as ready, \
                patch.object(staging.os, 'geteuid', return_value=0), \
                patch.object(staging, 'compose', side_effect=[
                    'f\n', None, subprocess.CalledProcessError(1, ['docker']),
                    't\n', None, 't\n',
                ]) as compose, patch('sys.stderr', new=io.StringIO()):
            self.assertEqual(staging.main(['refresh-fixtures']), 1)
            self.assertEqual(staging.main(['refresh-fixtures']), 0)
            self.assertEqual(staging.main(['refresh-fixtures']), 0)
        self.assertEqual(tls.call_args_list, [call(directory)] * 2)
        ready.assert_called_once_with(directory)
        self.assertEqual(compose.call_args_list[2], restart)
        self.assertEqual(compose.call_args_list[4], restart)
        psql = ('exec', '-T', 'postgres', 'psql', '-X', '-v', 'ON_ERROR_STOP=1',
                '-U', 'portal', '-d', staging.PORTAL_DB)
        self.assertEqual(compose.call_args_list[1],
                         call(directory, *psql, data=staging.PASSWORD_RANGE_FIXTURE, timeout=600))
        self.assertNotIn(b'registration_abuse_policy', staging.PASSWORD_RANGE_FIXTURE)
        self.assertEqual(staging.pointer('current'), SHA)

    def test_refresh_fixtures_refuses_invalid_inputs_and_does_not_race_deploy(self):
        staging = self.staging
        with patch('sys.stderr', new=io.StringIO()), patch.object(staging, 'compose') as compose, \
                patch.object(staging, 'production_idle'), patch.object(staging.os, 'geteuid', return_value=0):
            self.assertEqual(staging.main(['refresh-fixtures']), 0)
            (self.root / 'run').mkdir()
            staging.write(self.root / 'run' / 'current', '../other\n')
            self.assertEqual(staging.main(['refresh-fixtures']), 1)
            with staging.deploy_lock():
                self.assertEqual(staging.main(['refresh-fixtures']), 1)
            with self.assertRaises(SystemExit):
                staging.main(['refresh-fixtures', SHA])
            with patch.object(staging.os, 'geteuid', return_value=1000):
                self.assertEqual(staging.main(['refresh-fixtures']), 1)
            compose.assert_not_called()
        adapter = importlib.util.spec_from_file_location('staging_ssh', HERE / 'staging-ssh.py')
        ssh = importlib.util.module_from_spec(adapter)
        adapter.loader.exec_module(ssh)
        with self.assertRaises(ssh.Refusal):
            ssh.parse('refresh-fixtures')

    def test_rotated_mail_certificate_verifies_mail_host_and_preserves_auth(self):
        staging = self.staging
        with patch.object(staging, 'compose') as compose:
            staging.install_tls(self.root, 'test-smtp-password')
            staging.install_tls(self.root)
        original, rotated = (entry.kwargs['data'] for entry in compose.call_args_list)
        with tarfile.open(fileobj=io.BytesIO(original)) as archive:
            original_ca = archive.extractfile('trust/ca.pem').read()
            self.assertEqual(archive.extractfile('mail/auth').read(), b'portal:test-smtp-password\n')
        with tarfile.open(fileobj=io.BytesIO(rotated)) as archive:
            self.assertCountEqual(archive.getnames(), ['trust/ca.pem', 'mail/key.pem', 'mail/leaf.pem'])
            rotated_ca = archive.extractfile('trust/ca.pem').read()
            self.assertNotEqual(original_ca, rotated_ca)
            (self.root / 'ca.pem').write_bytes(rotated_ca)
            (self.root / 'leaf.pem').write_bytes(archive.extractfile('mail/leaf.pem').read())
        verify = ['openssl', 'verify', '-purpose', 'sslserver', '-CAfile', 'ca.pem', '-verify_hostname']
        staging.run([*verify, 'mail', 'leaf.pem'], cwd=self.root)
        self.assertNotEqual(staging.run([*verify, 'other', 'leaf.pem'], cwd=self.root,
                                        check=False).returncode, 0)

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

    def test_status_checks_the_live_tunnel_connector(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        staging.progress(directory, SHA, 'passed')
        staging.write(directory / 'tunnel-profile', 'enabled\n')
        staging.write(directory.parent / 'current', SHA + '\n')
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
            nonlocal started
            if args[:3] == ['docker', 'exec', connector]:
                self.assertEqual(args[3:], ['cloudflared', 'tunnel', '--metrics',
                                            '127.0.0.1:20241', 'ready'])
                if state == 'worker restarts':
                    started = '2026-11-29T00:00:01Z'
                elif state != 'connected':
                    raise subprocess.CalledProcessError(1, args)
            if args[:2] == ['docker', 'inspect']:
                return started
            return subprocess.CompletedProcess([], 0)

        http = self.enterContext(patch.object(staging.http.client, 'HTTPConnection'))
        http.return_value.getresponse.return_value.status = 200
        with patch.object(staging, 'compose', side_effect=compose), \
                patch.object(staging, 'run', side_effect=run), \
                patch.object(staging, 'character_profile', return_value={}):
            for state in ('missing', 'stopped', 'disconnected'):
                with self.subTest(state=state), patch('sys.stdout', new=io.StringIO()) as out:
                    self.assertEqual(staging.observe('status', SHA), 1)
                    self.assertIn('"ready": false', out.getvalue())
                    # The recorded result stays readable without the live check.
                    self.assertEqual(staging.observe('logs', SHA), 0)
            state = 'connected'
            with patch('sys.stdout', new=io.StringIO()):
                self.assertEqual(staging.observe('status', SHA), 0)
            state = 'worker restarts'
            with patch('sys.stdout', new=io.StringIO()) as out:
                self.assertEqual(staging.observe('status', SHA), 1)
                self.assertIn('"ready": false', out.getvalue())
            # The origin wait runs before the connector is published.
            state = 'missing'
            self.assertTrue(staging.ready(directory, tunnel=False))

    def test_retained_legacy_stack_checks_its_original_tunnel_profile(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        staging.progress(directory, SHA, 'passed')
        staging.write(directory.parent / 'current', SHA + '\n')
        staging.write(directory.parent / 'latest', SHA + '\n')
        ids = {'worker': '1' * 64, 'portal-public': '2' * 64}
        setting = 'enabled'

        def inspect(args, **kwargs):
            if args[-1] == ids['portal-public']:
                self.assertIn('OTERYN_TRUSTED_PROXY_MODE=cloudflare-tunnel', args[-2])
                return setting
            return 'worker-started'

        http = self.enterContext(patch.object(staging.http.client, 'HTTPConnection'))
        http.return_value.getresponse.return_value.status = 200
        self.enterContext(patch.object(staging.os, 'geteuid', return_value=0))
        with patch.object(staging, 'compose', side_effect=lambda *args, **kw: ids.get(args[-1], '')) as compose, \
                patch.object(staging, 'run', side_effect=inspect), \
                patch.object(staging, 'character_profile', return_value={}), \
                patch('sys.stdout', new=io.StringIO()):
            self.assertEqual(staging.main(['status', SHA]), 1)
            self.assertEqual(compose.call_args.args[-1], 'cloudflared')
            compose.reset_mock()
            setting = ''
            self.assertEqual(staging.main(['status', SHA]), 0)
            self.assertNotIn('cloudflared', [item.args[-1] for item in compose.call_args_list])

    def test_status_does_not_report_a_stack_under_replacement(self):
        staging = self.staging
        parent = self.root / 'run'
        old = parent / SHA
        old.mkdir(parents=True)
        staging.progress(old, SHA, 'passed')
        staging.write(parent / 'current', SHA + '\n')
        directory = parent / ('b' * 40)
        directory.mkdir()
        prepared = directory / '.prepare'
        prepared.mkdir()
        (prepared / 'compose.env').write_text('prepared\n')
        # A replay whose new configuration has no listener drops the old overlay.
        (directory / staging.CHARACTER_COMPOSE).write_text('{}\n')
        observed = []

        def compose(path, *args, **kwargs):
            if args[0] in ('down', 'up'):
                with patch('sys.stdout', new=io.StringIO()) as out:
                    observed.append((args[0], staging.observe('status', SHA),
                                     json.loads(out.getvalue().splitlines()[0])))
            return ''

        with patch.object(staging, 'tunnel_environment', return_value={}), \
                patch.object(staging, 'compose', side_effect=compose), patch.object(staging, 'run'), \
                patch.object(staging, 'install_tls'), patch.object(staging, 'wait_ready'), \
                patch.object(staging, 'seed_accounts'), patch.object(staging, 'qualify'), \
                patch.object(staging, 'verify_build'), \
                patch.object(staging, 'character_profile', return_value={}), \
                patch.object(staging, 'ready', return_value=True):
            staging.replace_stack(directory, 'b' * 40, 'smtp', {}, b'sample SQL', prepared=prepared)
            self.assertTrue(observed)
            for phase, code, live in observed:
                with self.subTest(phase=phase):
                    self.assertEqual(code, 1)
                    self.assertEqual(live, {'current_sha': None, 'ready': False})
            self.assertEqual(staging.pointer('current'), 'b' * 40)
            self.assertEqual((directory / 'tunnel-profile').read_text(), 'disabled\n')
            self.assertEqual((directory / 'compose.env').read_text(), 'prepared\n')
            self.assertFalse((directory / staging.CHARACTER_COMPOSE).exists())
            self.assertEqual(list(prepared.iterdir()), [])
            with patch('sys.stdout', new=io.StringIO()):
                self.assertEqual(staging.observe('status', SHA), 1)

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

    def test_staging_gateway_release_check_gates_readiness(self):
        staging = self.staging
        worker = 'a' * 64
        started = '2026-11-29T00:00:00Z'
        gateway_args = ('exec', '-T', 'staging-gateway', '/app/oteryn-portal',
                        'check-readiness', 'gateway')
        refused = subprocess.CalledProcessError(1, gateway_args)
        overlay = self.root / staging.CHARACTER_COMPOSE
        for service, result in (('staging-gateway', refused), ('staging-gateway', None),
                                ('character-services', None)):
            with self.subTest(service=service, result=result), \
                    patch.object(staging.http.client, 'HTTPConnection') as http, \
                    patch.object(staging, 'compose', side_effect=[worker, result]) as compose, \
                    patch.object(staging, 'run', side_effect=[started, None, started]), \
                    patch.object(staging.time, 'monotonic', side_effect=[0, 0, 2]), \
                    patch.object(staging.time, 'sleep'):
                overlay.write_text(json.dumps({'services': {service: {}}}))
                http.return_value.getresponse.return_value.status = 200
                if result is not None:
                    with self.assertRaisesRegex(staging.Refusal, 'readiness deadline expired'):
                        staging.wait_ready(self.root, 1)
                else:
                    staging.wait_ready(self.root, 1)
                if service == 'staging-gateway':
                    compose.assert_called_with(self.root, *gateway_args, timeout=3,
                                               env={'COMPOSE_PROFILES': 'character-services'})
                else:
                    self.assertEqual(compose.call_count, 1)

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
        report.update(suites=[], stats={'expected': 1, 'unexpected': 0, 'flaky': 0, 'skipped': 0},
                      ledgerFiles=1)
        self.assertTrue(staging.playwright_summary(
            subprocess.CompletedProcess([], 0, stdout=json.dumps(report).encode()), [])[0])
        self.assertFalse(staging.playwright_summary(
            subprocess.CompletedProcess([], 1, stdout=b'invalid JSON'), [])[0])
        dockerfile = (HERE / 'staging.Dockerfile').read_text()
        self.assertIn(f'mcr.microsoft.com/playwright:v{staging.PLAYWRIGHT_VERSION}-noble@sha256:', dockerfile)
        staging.build_context(HERE.parents[1])

    def test_playwright_requires_ledger_evidence_for_legal_pages(self):
        staging = self.staging
        report = {'stats': {'expected': 4, 'unexpected': 0, 'flaky': 0, 'skipped': 0},
                  'suites': [], 'errors': []}
        for evidence, expected in (({}, False), ({'ledgerFiles': 0}, False),
                                   ({'ledgerFiles': True}, False), ({'ledgerFiles': 1}, True)):
            with self.subTest(evidence=evidence):
                result = subprocess.CompletedProcess([], 0, stdout=json.dumps(report | evidence).encode())
                with patch.object(staging, 'test_container', return_value=result):
                    ok, summary = staging.playwright(self.root, 'specs/legal-pages.spec.mjs', [])
                self.assertEqual(ok, expected)
                self.assertEqual('Playwright produced no ledger evidence' in summary, not expected)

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
                            browser_preflight=DEFAULT, replace_stack=DEFAULT, playwright=DEFAULT,
                            pg_tests=DEFAULT) as methods, \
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
                    patch.object(staging, 'run', return_value=''), \
                    patch.object(staging, 'qualification_database', side_effect=lambda _: nullcontext()) as db:
                self.assertFalse(staging.deploy(directory, SHA, 'spec', ['oteryn-db'], lock))
                self.assertIsNone(staging.active_qualification())
            self.assertEqual(db.call_args_list, [call(directory), call(directory)])
        self.assertEqual([item[0] for item in sequence.mock_calls], [
            'qualify', 'source', 'build_context', 'require_capacity', 'production_idle',
            'build', 'build_context', 'build', 'browser_preflight', 'qualify',
            'production_idle', 'replace_stack', 'playwright', 'build', 'pg_tests',
        ])
        self.assertEqual((directory / 'summary.txt').read_text(),
                         NO_STORE + 'Playwright failed\nPG oteryn-db PASS\n')
        self.assertEqual(json.loads((directory / 'status.json').read_text())['phase'], 'failed')

    def test_browser_provenance_preflight_refuses_before_replacement_and_can_retry(self):
        staging = self.staging
        self.install_recipe()
        parent = self.root / 'run'
        directory = parent / SHA
        directory.mkdir(parents=True)
        staging.write(parent / 'current', 'b' * 40 + '\n')
        checkout = self.root / 'src' / SHA
        browser = staging.image_tag(SHA, 'browser')
        probe_exit = 1

        def command(args, **kwargs):
            if args[:2] == ['docker', 'build']:
                return
            if args[:3] == ['docker', 'image', 'inspect']:
                return json.dumps([{'Id': 'sha256:' + 'c' * 64, 'Architecture': 'arm64',
                                    'Config': {'Labels': {staging.REVISION: SHA}}}])
            if args[-1] == 'check-image':
                return
            self.assertEqual(args[:2], ['docker', 'run'])
            self.assertEqual(args[-1], SHA)
            self.assertEqual(args[args.index('--input-type=module') - 1], browser)
            self.assertIn('--read-only', args)
            self.assertEqual(args[args.index('--network') + 1], 'none')
            self.assertIn('PORTAL_E2E_BINARY=/usr/local/bin/staging-portal', args)
            self.assertNotIn('--mount', args)
            self.assertNotIn('--volume', args)
            self.assertFalse(kwargs['check'])
            return subprocess.CompletedProcess(args, probe_exit)

        def replace(directory, sha, *args, **kwargs):
            self.assertIn('checking browser provenance', (directory / 'progress.log').read_text())
            staging.write(parent / 'current', sha + '\n')

        with patch.multiple(staging, qualify=DEFAULT, production_idle=DEFAULT,
                            build_context=DEFAULT, require_capacity=DEFAULT), \
                patch.object(staging, 'source', return_value=checkout), \
                patch.object(staging, 'git', return_value='sample SQL'), \
                patch.object(staging, 'configure', return_value=('smtp', 'test', {}, [])), \
                patch.object(staging, 'run', side_effect=command), \
                patch.object(staging, 'replace_stack', side_effect=replace) as replace_stack, \
                patch.object(staging, 'remove_abandoned_jobs'), \
                patch.object(staging, 'qualification_database', side_effect=lambda _: nullcontext()), \
                patch.object(staging, 'playwright', return_value=(True, ['Playwright passed'])) as playwright:
            with staging.qualification_lock(), staging.deploy_lock() as lock:
                self.assertFalse(staging.deploy(directory, SHA, '', [], lock))
            replace_stack.assert_not_called()
            playwright.assert_not_called()
            self.assertEqual(staging.pointer('current'), 'b' * 40)
            with patch.object(staging, 'ready', return_value=True), patch('sys.stdout', new=io.StringIO()) as out:
                self.assertEqual(staging.observe('status', SHA), 1)
                self.assertIn('browser image cannot provide ledger provenance', out.getvalue())
                self.assertIn('"phase": "failed"', out.getvalue())

            probe_exit = 0
            with staging.qualification_lock(), staging.deploy_lock() as lock:
                self.assertTrue(staging.deploy(directory, SHA, '', [], lock))
            replace_stack.assert_called_once()
            playwright.assert_called_once()
            self.assertEqual(staging.pointer('current'), SHA)
            self.assertIsNone(staging.pointer('qualifying'))
            with patch.object(staging, 'ready', return_value=True), patch('sys.stdout', new=io.StringIO()) as out:
                self.assertEqual(staging.observe('status', SHA), 0)
                self.assertIn('"phase": "passed"', out.getvalue())
                self.assertIn('Playwright passed', out.getvalue())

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
        self.assertEqual((directory / 'summary.txt').read_text(), NO_STORE + 'Deployed without test runs\n')
        self.assertEqual(json.loads((directory / 'status.json').read_text())['phase'], 'passed')

    def test_deploy_only_refuses_bad_assets_before_replacing_staging(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        retained = 'b' * 40
        staging.write(directory.parent / 'current', retained + '\n')

        def reject_bad_image(args, service):
            if args[-2:] == (service, 'check-image'):
                raise subprocess.CalledProcessError(1, args)
            self.assertEqual(args[-2:], ('portal', 'check-image'))

        for service in ('portal', 'portal-public'):
            with self.subTest(service=service), \
                 patch.multiple(staging, qualify=DEFAULT, production_idle=DEFAULT, source=DEFAULT,
                                build_context=DEFAULT, require_capacity=DEFAULT, build=DEFAULT,
                                retain=DEFAULT, run_qualification=DEFAULT) as methods, \
                 patch.object(staging, 'git', return_value='sample SQL'), \
                 patch.object(staging, 'compose', side_effect=lambda *args, **kwargs:
                              reject_bad_image(args, service)) as compose:
                with staging.deploy_lock() as lock:
                    self.assertFalse(staging.deploy(directory, SHA, staging.DEPLOY_ONLY, [], lock))
                self.assertEqual(compose.call_args.args[-2:], (service, 'check-image'))
                methods['run_qualification'].assert_not_called()
                self.assertEqual(staging.pointer('current'), retained)
                self.assertEqual(json.loads((directory / 'status.json').read_text())['phase'], 'failed')

    def test_staging_status_and_tunnel_activation_require_served_assets(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        directory.mkdir(parents=True)
        staging.progress(directory, SHA, 'passed')
        tunnel = {'COMPOSE_PROFILES': 'edge-tunnel'}
        worker = 'a' * 64

        def command(directory, *args, **kwargs):
            if args[0] == 'ps':
                return worker

        def run(args, *, output=False, **kwargs):
            if output:
                return 'started'
            return subprocess.CompletedProcess(args, int(args[:3] == ['docker', 'volume', 'inspect']))

        for missing in (None, '/static/js/admin-downloads.js'):
            with self.subTest(missing=missing), \
                 patch.object(staging.http.client, 'HTTPConnection') as http, \
                 patch.object(staging, 'compose', side_effect=command) as compose, \
                 patch.object(staging, 'run', side_effect=run), \
                 patch.object(staging, 'install_tls'), patch.object(staging, 'qualify'), \
                 patch.object(staging, 'verify_build'), \
                 patch.object(staging, 'tunnel_environment', return_value=tunnel), \
                 patch('sys.stdout', new=io.StringIO()) as output:
                prepared = directory / '.prepare'
                prepared.mkdir(exist_ok=True)
                conn = http.return_value
                conn.getresponse.side_effect = lambda: Mock(
                    status=404 if conn.request.call_args.args[-1] == missing else 200)
                open_tunnel = call(directory, 'up', '-d', '--wait', '--wait-timeout', '90',
                                   'cloudflared', env=tunnel)
                if missing:
                    with patch.object(staging.time, 'monotonic', side_effect=(0, 0, 91)), \
                         patch.object(staging.time, 'sleep'), self.assertRaisesRegex(ValueError, 'deadline'):
                        staging.replace_stack(directory, SHA, 'smtp', {}, b'sample SQL', prepared=prepared)
                    self.assertNotIn(open_tunnel, compose.call_args_list)
                else:
                    staging.replace_stack(directory, SHA, 'smtp', {}, b'sample SQL', prepared=prepared)
                    self.assertIn(open_tunnel, compose.call_args_list)
                # An exact-SHA status is successful only while its origin serves every asset.
                self.assertEqual(staging.observe('status', SHA), 0 if missing is None else 1)
                self.assertIs(json.loads(output.getvalue().splitlines()[0])['ready'], missing is None)

    def test_staging_refreshes_head_after_tunnel_pull_before_teardown(self):
        for advanced in (False, True):
            with self.subTest(advanced=advanced):
                self.check_staging_cutover(tunnel=True, advanced=advanced)

    def test_staging_without_tunnel_refreshes_head_and_preserves_config_on_refused_replay(self):
        for advanced in (False, True):
            with self.subTest(advanced=advanced):
                self.check_staging_cutover(tunnel=False, advanced=advanced)

    def check_staging_cutover(self, *, tunnel, advanced):
        staging = self.staging
        with tempfile.TemporaryDirectory() as temporary, patch.object(staging, 'ROOT', Path(temporary)):
            root = Path(temporary)
            directory = root / 'run' / SHA
            directory.mkdir(parents=True)
            (directory.parent / 'current').write_text(SHA)
            config = directory / 'postgres.env'
            config.write_text('retained configuration\n')
            head = SHA
            calls = []
            tunnel_env = {'COMPOSE_PROFILES': 'edge-tunnel'} if tunnel else {}
            configure = staging.configure

            def prepare(path, sha):
                result = configure(path, sha)
                if advanced and not tunnel:
                    change_head()
                return result

            def change_head():
                nonlocal head
                head = 'b' * 40

            def command(args, **kwargs):
                if 'ls-remote' in args:
                    calls.append('head')
                    return f'{head}\trefs/heads/codex/staging\n'
                if args[:2] == ['docker', 'compose']:
                    # The command follows the last "-f <file>" pair.
                    step = args[max(i for i, arg in enumerate(args) if arg == '-f') + 2]
                    calls.append(step)
                    if step == 'pull' and advanced:
                        change_head()
                    if args[-3:] == ['seed', 'account', '-']:
                        return '{"accountId":"019a0000-0000-7000-8000-000000000001"}'
                elif args[:3] == ['docker', 'volume', 'rm']:
                    calls.append('remove-volume')
                return subprocess.CompletedProcess(args, 0)

            with patch.multiple(staging, production_idle=DEFAULT, source=DEFAULT, build_context=DEFAULT,
                                require_capacity=DEFAULT, build=DEFAULT, install_tls=DEFAULT,
                                verify_build=DEFAULT, wait_ready=DEFAULT) as methods, \
                 patch.object(staging, 'run', side_effect=command), \
                 patch.object(staging, 'git', return_value='sample SQL'), \
                 patch.object(staging, 'configure', side_effect=prepare), \
                 patch.object(staging, 'tunnel_environment', return_value=tunnel_env), \
                 staging.deploy_lock() as lock:
                self.assertEqual(staging.deploy(directory, SHA, staging.DEPLOY_ONLY, [], lock), not advanced)
            self.assertEqual(staging.pointer('current'), SHA)
            if advanced:
                # Main validates both portal images before the tunnel pull.
                self.assertEqual(calls, ['head', 'head', 'run', 'run'] + (['pull'] if tunnel else []) + ['head'])
                self.assertEqual(config.read_text(), 'retained configuration\n')
                methods['wait_ready'].assert_not_called()
            else:
                expected = ['head', 'head', 'run', 'run'] + (['pull'] if tunnel else []) + ['head', 'down']
                self.assertEqual(calls[:len(expected)], expected)
                self.assertIn('remove-volume', calls)
                self.assertIn('POSTGRES_DB=', config.read_text())
                methods['wait_ready'].assert_called_once_with(directory)
            for operation in ('status', 'logs'):
                with patch('sys.stdout', new_callable=io.StringIO) as output, \
                     patch.object(staging, 'ready', side_effect=lambda path: path == directory):
                    self.assertEqual(staging.observe(operation, SHA), int(advanced))
                self.assertIn('current head' if advanced else 'passed', output.getvalue())
                if operation == 'status':
                    self.assertIn(f'"current_sha": "{SHA}", "ready": true', output.getvalue())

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
        self.assertTrue(summary.startswith(NO_STORE + '[redacted] [redacted]'))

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
        self.assertEqual([item[-1] for item in commands if 'rm' in item],
                         [*images, f'{staging.PORTAL_IMAGE}:{heads[0]}'])
        self.assertEqual(verify.call_args_list, [call(image, heads[0]) for image in images])
        self.assertEqual(sorted(p.name for p in (self.root / 'src').iterdir()), heads[1:])
        self.assert_isolated(commands)


# CI runs this file by name, so it also runs the tests of prepare-test-host.py.

    REAL_WORLD = '01981111-1111-7111-8111-111111111111'

    def real_data(self):
        return patch.object(self.staging, 'host_sample_data', return_value=False)

    def mtls_values(self):
        staging = self.staging
        return {
            'OTERYN_CHARACTER_SERVICES_ENABLED': 'true', staging.CHARACTER_TLS_BIND: '0.0.0.0:18444',
            'OTERYN_LCFA_SOURCE_AUTHORITY': 'fixture-portfolio',
            **{key: f'{staging.CHARACTER_TLS_DIRECTORY}/{key}.pem' for key in staging.CHARACTER_TLS_FILES},
        }

    def projection_values(self):
        return {
            **self.mtls_values(),
            'PORTAL_PUBLIC_PROJECTIONS_ENABLED': 'true',
            'PORTAL_PUBLIC_PROJECTIONS_AUTHORITY': 'fixture-game',
            'PORTAL_PUBLIC_PROJECTIONS_SAN': 'projections.fixture.invalid',
            'PORTAL_DEATHS_V2_INGEST_ENABLED': 'true',
        }

    def catalog_values(self, **changes):
        publisher = {
            'publisher_id': 'fixture-publisher', 'san': 'catalog.fixture.invalid',
            'worlds': [self.REAL_WORLD], 'authority_epoch': '1',
            'ruleset_id': 'oteryn:ruleset', 'content_profile_id': 'oteryn:profile', **changes,
        }
        return {
            **self.mtls_values(),
            'OTERYN_WORLD_CATALOG_PUSH_ENABLED': 'true',
            'OTERYN_WORLD_CATALOG_PUBLISHERS': json.dumps([publisher], separators=(',', ':')),
            'OTERYN_WORLD_CATALOG_PRIMARY_WORLD': self.REAL_WORLD,
            'OTERYN_WORLD_CATALOG_PUSH_MAX_BYTES': '268435456',
        }

    def test_the_oauth_client_uuid_rule_is_documented(self):
        text = ' '.join((HERE / 'CHARACTER_SERVICES.md').read_text().split())
        self.assertIn('RFC 4122 UUID, version 1 to 8', text)
        self.assertIn('refused before anything is stopped', text)

    def test_the_real_data_guide_names_the_world_step(self):
        guide = (HERE / 'README.md').read_text().split('### Real data instead of sample data', 1)[1]
        guide = guide.split('### Keeping the database', 1)[0]
        self.assertIn('game-route publish', guide)
        removal = self.staging.sample_removal_sql(True).decode()
        self.assertIn('DELETE FROM world_status WHERE id = ANY(v_worlds);', removal)
        self.assertEqual(removal.count('DELETE FROM world_status'), 1)

    def test_host_sample_data_defaults_on_and_only_takes_a_boolean(self):
        staging = self.staging
        self.assertTrue(staging.host_sample_data())
        for value, accepted in ((False, True), (True, True), ('false', False), (0, False), (None, False)):
            with self.host_file({'sample_data': value}):
                if accepted:
                    staging.host_settings()
                else:
                    with self.assertRaisesRegex(staging.Refusal, 'sample_data'):
                        staging.host_settings()

    def test_real_data_renders_nothing_invented_and_no_sample_authority(self):
        staging = self.staging
        with self.real_data():
            staging.configure(self.root, SHA)
        self.assertTrue((self.root / staging.REAL_DATA).exists())
        for name in ('portal.env', 'public.env', 'worker.env'):
            self.assertNotIn('staging-sample', (self.root / name).read_text(), name)
        portal = self.rendered()
        for key in ('PORTAL_STAGING_SAMPLE_DATA', 'OTERYN_ATLAS_DIRECTORY', 'PORTAL_WORLD_DAILY_WORLDS',
                    'PORTAL_PUBLIC_PROJECTIONS_AUTHORITY', 'OTERYN_LCFA_SOURCE_AUTHORITY',
                    'OTERYN_ACCOUNT_CHARACTERS_AUTHORITY', 'PORTAL_CALCULATORS_EXPERIENCE_SOURCE',
                    'OTERYN_ADMIN_ANALYTICS_AUTHORITY', 'OTERYN_ADMIN_ANALYTICS_PRIVACY'):
            self.assertNotIn(key, portal)
        for name in ('portal.env', 'public.env'):
            self.assertEqual(self.rendered(name)['OTERYN_ADMIN_ANALYTICS_PRESENT'], 'false', name)

    def test_real_data_refuses_a_feature_that_would_need_the_sample_roster(self):
        for key in ('OTERYN_CHARACTER_SERVICES_ENABLED', 'OTERYN_LCFA_ENABLED'):
            with self.real_data(), self.assertRaisesRegex(self.staging.Refusal,
                                                          f'{key} needs OTERYN_LCFA_SOURCE_AUTHORITY'):
                self.configure_store({key: 'true'})

    def test_real_data_names_no_sample_authority_in_any_rendered_file(self):
        with self.real_data(), self.roomy():
            self.configure_store({**self.projection_values(), **self.catalog_values()})
        rendered = [path for path in self.root.iterdir()
                    if path.suffix in ('.env', '.json') and path.name != 'character-services.env']
        self.assertIn(self.root / self.staging.CHARACTER_COMPOSE, rendered)
        for path in rendered:
            self.assertNotIn('staging-sample', path.read_text(), path.name)

    def test_the_sample_data_flag_is_read_from_the_host_file(self):
        staging = self.staging
        (self.root / staging.HOST_FILE).write_text('{"sample_data": false}')
        (self.root / staging.HOST_FILE).chmod(0o644)
        real = os.fstat

        def as_root(fd):
            info = real(fd)
            return Mock(st_mode=info.st_mode, st_uid=0, st_gid=0, st_size=info.st_size)

        with patch.object(staging.os, 'fstat', side_effect=as_root):
            self.assertFalse(staging.host_sample_data())

    def test_main_runs_the_removal_dry_unless_told_to_apply(self):
        staging = self.staging
        for argv, apply in ((['remove-sample-data'], False), (['remove-sample-data', '--apply'], True)):
            with patch.object(staging.os, 'geteuid', return_value=0), patch.object(staging.os, 'umask'), \
                    patch.object(staging, 'remove_sample_data', return_value=0) as remove:
                self.assertEqual(staging.main(argv), 0)
            remove.assert_called_once_with(apply)

    def test_the_sample_seeds_no_blocker_table(self):
        seeded = set(re.findall(r'INSERT INTO\s+(\w+)', (HERE / 'staging-sample-data.sql').read_text()))
        self.assertIn('collection_cards', seeded)
        for name, _ in self.staging.SAMPLE_BLOCKERS:
            if name != 'player_reports.sanction_id':
                self.assertNotIn(name.split('.')[0], seeded, name)
        removal = self.staging.sample_removal_sql(True).decode()
        for name, query in self.staging.SAMPLE_BLOCKERS:
            self.assertIn(f'v_total := ({query});', removal, name)

    def test_the_feed_fence_is_reset_only_at_the_sample_epoch(self):
        statement = dict(self.staging.SAMPLE_REMOVAL)['account_character_feed']
        self.assertIn("source_authority IS NULL\n            AND highest_epoch = '1' AND NOT EXISTS", statement)

    def test_the_guide_names_the_rows_that_block_for_good(self):
        text = ' '.join((HERE / 'README.md').read_text().split())
        for words in ('party posts marked removed', 'incidents or maintenance on a sample world',
                      'party reports', 'PvP set grants', 'collection battles', 'character reminders',
                      'appeals of the sample sanction', 'The supported way out is a fresh database'):
            self.assertIn(words, text)

    def test_the_data_mode_stays_with_the_database(self):
        staging = self.staging
        real = self.root / 'run' / SHA / '.prepare' / staging.REAL_DATA

        def deploy(without_samples, **kwargs):
            real.parent.mkdir(parents=True, exist_ok=True)
            real.unlink(missing_ok=True)
            if without_samples:
                real.write_text('')
            return self.kept_deploy(**kwargs)

        # A first install records its mode.
        deploy(True, volume=False)
        self.assertEqual(staging.database_state()['data'], 'real')
        with self.assertRaisesRegex(staging.Refusal, 'sample_data is true'):
            deploy(False)
        self.assertEqual(staging.database_state()['data'], 'real')
        # Turning the samples off does not clean an installed database.
        deploy(False, volume=False)
        self.assertEqual(staging.database_state()['data'], 'sample')
        deploy(True)
        self.assertEqual(staging.database_state()['data'], 'sample')
        deploy(False)
        # A file written before the field existed means sample.
        (self.root / staging.DATABASE_STATE).write_text(
            json.dumps({'state': 'complete', 'sha': SHA, 'catalogue': None}))
        deploy(False)
        self.assertEqual(staging.database_state()['data'], 'sample')
        # A dropped volume holds nothing to protect.
        staging.write_database_state('complete', SHA, None, 'real')
        deploy(False, volume=False)
        self.assertEqual(staging.database_state()['data'], 'sample')

    def test_a_refused_data_mode_stops_nothing(self):
        staging = self.staging
        staging.write_database_state('complete', SHA, None, 'real')
        directory = self.root / 'run' / SHA
        (directory / '.prepare').mkdir(parents=True, exist_ok=True)
        (directory / '.prepare' / staging.KEEP_DATABASE).write_text('')
        calls = []

        def run(args, **kwargs):
            calls.append(args)
            return f'{self.root}\n' if '{{.Mountpoint}}' in args else 'oteryn-staging_data\n'

        with patch.object(staging, 'run', side_effect=run), self.assertRaisesRegex(staging.Refusal, 'real data'):
            staging.replace_live_stack(directory, SHA, 'x', {}, b'', {}, directory / '.prepare')
        self.assertFalse([args for args in calls if 'down' in args or 'rm' in args])

    def test_only_an_applied_removal_records_real_data(self):
        staging = self.staging
        for apply, report, mode in ((False, (), 'sample'), (True, ['blocked pd_party_posts'], 'sample'),
                                    (True, (), 'real')):
            (self.root / staging.DATABASE_STATE).unlink(missing_ok=True)
            with contextlib.suppress(staging.Refusal):
                self.removal(apply, report)
            self.assertEqual(staging.database_state()['data'], mode, (apply, report))

    def test_the_removal_names_only_tables_and_columns_of_the_migrations(self):
        staging = self.staging
        columns = {}
        for path in sorted((HERE.parents[1] / 'portal-rs/migrations').glob('*.sql')):
            sql = re.sub(r'--[^\n]*', '', path.read_text())
            for table, body in re.findall(r'CREATE TABLE (?:IF NOT EXISTS )?(\w+)\s*\((.*?)\n\)', sql, re.S):
                columns.setdefault(table, set()).update(re.findall(r'(?:^|,)\s*([a-z_]+)\s+[a-z]',
                                                                   body, re.M))
            for table, other in re.findall(r'CREATE TABLE (\w+)\s*\(\s*LIKE (\w+)', sql):
                columns.setdefault(table, set()).update(columns[other])
            for table, body in re.findall(r'ALTER TABLE (?:ONLY )?(\w+)([^;]*)', sql):
                columns.setdefault(table, set()).update(re.findall(r'ADD COLUMN (?:IF NOT EXISTS )?(\w+)', body))
        words = {'delete', 'from', 'where', 'or', 'and', 'not', 'exists', 'select', 'count', 'update', 'set', 'any',
                 'is', 'null', 'now', 'split_part', 'nullif', 'in'}
        for _, statement in (*staging.SAMPLE_REMOVAL, *staging.SAMPLE_FINAL, *staging.SAMPLE_BLOCKERS):
            text = re.sub(r"'[^']*'|::\w+(\[\])?|\bv_\w+|\b[ev]\.", ' ', statement)
            tables = re.findall(r'\b(?:FROM|UPDATE)\s+(\w+)', text)
            known = set().union(*(columns[table] for table in tables))
            used = {word.lower() for word in re.findall(r'\b[A-Za-z_]+\b', text)
                    if word not in tables and word not in ('e', 'v')}
            self.assertEqual(used - words - known, set(), statement)

    def test_real_data_takes_authorities_from_the_character_file_only(self):
        values = {**self.projection_values(), 'OTERYN_LCFA_SOURCE_AUTHORITY': 'fixture-portfolio',
                  'PORTAL_LCFA_INTERNAL_IDENTITY': 'lcfa.fixture.invalid',
                  'PORTAL_WORLD_DAILY_WORLDS': self.REAL_WORLD, 'PORTAL_WORLD_DAILY_INGEST_ENABLED': 'true'}
        with self.real_data():
            self.configure_store(values)
        portal = self.rendered()
        self.assertEqual(portal['PORTAL_PUBLIC_PROJECTIONS_AUTHORITY'], 'fixture-game')
        self.assertEqual(portal['OTERYN_ACCOUNT_CHARACTERS_AUTHORITY'], 'fixture-portfolio')
        self.assertEqual(portal['PORTAL_WORLD_DAILY_WORLDS'], self.REAL_WORLD)
        self.assertEqual(portal['PORTAL_DEATHS_V2_INGEST_ENABLED'], 'true')
        with self.real_data(), self.assertRaisesRegex(self.staging.Refusal, 'staging sample authority'):
            self.configure_store({**values, 'PORTAL_PUBLIC_PROJECTIONS_AUTHORITY': 'staging-sample'})

    def test_projection_keys_need_real_data(self):
        with self.assertRaisesRegex(self.staging.Refusal, 'sample_data false'):
            self.configure_store(self.projection_values())

    def test_projection_keys_are_strict(self):
        staging = self.staging
        watches = {'PORTAL_STATS_WATCHES_ENABLED': 'true', 'OTERYN_LCFA_SOURCE_AUTHORITY': None}
        cases = (
            ({'PORTAL_PUBLIC_PROJECTIONS_AUTHORITY': None}, 'AUTHORITY'),
            ({'PORTAL_PUBLIC_PROJECTIONS_AUTHORITY': 'two words'}, 'AUTHORITY'),
            ({'PORTAL_PUBLIC_PROJECTIONS_SAN': None}, 'PROJECTIONS_SAN'),
            ({'PORTAL_PUBLIC_PROJECTIONS_SAN': '*.fixture.invalid'}, 'DNS name'),
            ({'PORTAL_PUBLIC_PROJECTIONS_ENABLED': 'false'}, 'PROJECTIONS_ENABLED'),
            ({'PORTAL_GUILDS_ENABLED': 'yes'}, 'true or false'),
            ({staging.CHARACTER_TLS_BIND: None}, 'missing'),
            ({'PORTAL_PUBLIC_PROJECTIONS_REQUESTS_PER_MINUTE': '6001'}, 'REQUESTS_PER_MINUTE'),
            ({'PORTAL_WORLD_DAILY_INGEST_ENABLED': 'true'}, 'WORLD_DAILY_WORLDS'),
            ({'PORTAL_WORLD_DAILY_WORLDS': '019a0000-0000-7001-8000-000000000001'}, 'real world'),
            ({'PORTAL_WORLD_DAILY_WORLDS': f'{self.REAL_WORLD},{self.REAL_WORLD}'}, 'real world'),
            (watches, 'OTERYN_LCFA_SOURCE_AUTHORITY'),
            ({'PORTAL_GUILDS_ENABLED': 'true'}, 'PORTAL_G4_PUBLIC_SERVING_QUALIFIED'),
            ({'PORTAL_HOUSES_SERVING_ENABLED': 'true'}, 'PORTAL_G4_PUBLIC_SERVING_QUALIFIED'),
            ({'PORTAL_HOUSES_SERVING_ENABLED': 'true', 'PORTAL_G4_PUBLIC_SERVING_QUALIFIED': 'false'},
             'PORTAL_G4_PUBLIC_SERVING_QUALIFIED'),
            ({'PORTAL_STATS_WATCHES_ENABLED': 'true', 'PORTAL_DEATHS_V2_INGEST_ENABLED': 'false'},
             'PORTAL_DEATHS_V2_INGEST_ENABLED=true'),
            ({'PORTAL_STATS_WATCHES_G4_QUALIFIED': 'true', 'PORTAL_DEATHS_V2_INGEST_ENABLED': None},
             'PORTAL_DEATHS_V2_INGEST_ENABLED=true'),
            ({'PORTAL_STATS_WATCHES_ENABLED': 'true', 'OTERYN_LCFA_ENABLED': 'false'},
             'OTERYN_LCFA_ENABLED=true'),
            ({'PORTAL_STATS_WATCHES_ENABLED': 'true', 'OTERYN_LCFA_ENABLED': 'TRUE'},
             'OTERYN_LCFA_ENABLED=true'),
        )
        for changes, message in cases:
            values = {**self.projection_values(), **changes}
            values = {key: value for key, value in values.items() if value is not None}
            with self.real_data(), self.assertRaisesRegex(staging.Refusal, message, msg=changes):
                self.configure_store(values)

    def test_qualified_guild_and_house_serving_is_accepted(self):
        # Death pages have no key in this file, so no rule names one.
        self.assertNotIn('PORTAL_DEATHS_ENABLED', self.staging.CHARACTER_KEYS)
        with self.real_data():
            self.configure_store({**self.projection_values(), 'PORTAL_GUILDS_ENABLED': 'true',
                                  'PORTAL_HOUSES_SERVING_ENABLED': 'true',
                                  'PORTAL_G4_PUBLIC_SERVING_QUALIFIED': 'true'})

    def test_projection_keys_are_names_the_portal_reads(self):
        source = ''.join(path.read_text() for path in (HERE.parents[1] / 'portal-rs/crates').rglob('*.rs'))
        for key in self.staging.PROJECTION_KEYS:
            self.assertIn(key, source)

    @contextlib.contextmanager
    def roomy(self, memory='1g'):
        """A host file whose portal-public limit can take a publication."""
        limits = {'portal-public': {'cpus': 1, 'memory': memory}}
        with patch.object(self.staging, 'host_settings', return_value=(False, limits, False, False)):
            yield

    def test_catalog_push_needs_a_gigabyte_for_portal_public(self):
        staging = self.staging
        with self.assertRaisesRegex(staging.Refusal, r'"portal-public".*"cpus": 0\.1, "memory": "1g".*host\.json'):
            self.configure_store(self.catalog_values())
        for memory in ('1023m', '512m'):
            with self.roomy(memory), self.assertRaisesRegex(staging.Refusal, 'at least 1g', msg=memory):
                self.configure_store(self.catalog_values())
        for memory in ('1g', '1024m', '4g'):
            with self.roomy(memory):
                self.configure_store(self.catalog_values())
        # Off: the default limit will do.
        self.configure_store({**self.catalog_values(), staging.CATALOG_PUSH: 'false'})

    def test_catalog_push_needs_a_build_that_has_it(self):
        staging = self.staging
        overlay = self.root / staging.CHARACTER_COMPOSE
        overlay.write_text(json.dumps({'services': {'portal-public': {'environment': {
            staging.CATALOG_PUSH: 'true'}}}}))
        missing = subprocess.CalledProcessError(128, ['git'])
        for result in ({'side_effect': missing}, {'return_value': 'const OTHER: &str = "x";'}):
            with patch.object(staging, 'git', **result), \
                    self.assertRaisesRegex(staging.Refusal, f'{staging.CATALOG_PUSH}.*no world'):
                staging.require_catalog_build(self.root, self.root, SHA)
        with patch.object(staging, 'git', return_value=f'"{staging.CATALOG_PUSH}"') as git:
            staging.require_catalog_build(self.root, self.root, SHA)
        git.assert_called_once_with(self.root, 'show', f'{SHA}:{staging.CATALOG_SOURCE}')
        overlay.write_text(json.dumps({'services': {}}))
        with patch.object(staging, 'git', side_effect=missing):
            staging.require_catalog_build(self.root, self.root, SHA)
        deploy = (HERE / 'staging-deploy.py').read_text()
        self.assertLess(deploy.index('require_catalog_build(prepared, checkout, sha)'),
                        deploy.rindex('replace_stack(directory, sha, smtp_password'))

    def test_catalog_keys_are_names_the_portal_reads(self):
        root = HERE.parents[1]
        if not (root / self.staging.CATALOG_SOURCE).exists():
            self.skipTest('this portal source has no world catalogue push')
        source = ''.join(path.read_text() for path in (root / 'portal-rs/crates').rglob('*.rs'))
        for key in (*self.staging.CATALOG_KEYS, self.staging.CATALOG_PUBLICATION):
            self.assertIn(f'"{key}"', source)

    def test_the_catalogue_push_limits_are_documented(self):
        text = ' '.join((HERE / 'CHARACTER_SERVICES.md').read_text().split())
        self.assertIn('answer "unavailable" until the first push activates', text)
        self.assertIn('at least 1g', text)

    def test_catalog_push_reaches_portal_public_only(self):
        staging = self.staging
        for sample in (True, False):
            with patch.object(staging, 'host_sample_data', return_value=sample), self.roomy():
                *_, sensitive = self.configure_store(self.catalog_values())
            services = json.loads((self.root / staging.CHARACTER_COMPOSE).read_text())['services']
            self.assertEqual({name for name, service in services.items()
                              if set(staging.CATALOG_KEYS) & set(service.get('environment', {}))},
                             {'portal-public'})
            environment = services['portal-public']['environment']
            given = set(self.catalog_values()) & set(staging.CATALOG_KEYS)
            self.assertLessEqual(given, set(environment))
            self.assertNotIn(staging.CATALOG_UNALLOCATED, environment)
            self.assertEqual(environment[staging.CATALOG_PUBLICATION], 'true')
            for name in ('portal.env', 'public.env', 'worker.env'):
                self.assertNotIn('OTERYN_WORLD_CATALOG', (self.root / name).read_text())
            self.assertIn(self.catalog_values()['OTERYN_WORLD_CATALOG_PUBLISHERS'], sensitive)
        # Off: nothing is added.
        self.configure_store({**self.catalog_values(), 'OTERYN_WORLD_CATALOG_PUSH_ENABLED': 'false'})
        self.assertNotIn('OTERYN_WORLD_CATALOG', (self.root / staging.CHARACTER_COMPOSE).read_text())

    def test_catalog_push_keys_are_strict(self):
        staging = self.staging
        other = '01982222-2222-7222-8222-222222222222'
        cases = [
            {'OTERYN_WORLD_CATALOG_PUSH_ENABLED': '1'},
            {'OTERYN_WORLD_CATALOG_PUBLISHERS': None},
            {'OTERYN_WORLD_CATALOG_PRIMARY_WORLD': None},
            {'OTERYN_WORLD_CATALOG_PRIMARY_WORLD': other},
            {'OTERYN_WORLD_CATALOG_PUSH_MAX_BYTES': '268435457'},
            {'OTERYN_WORLD_CATALOG_PUSH_MAX_BYTES': '0'},
            {'OTERYN_WORLD_CATALOG_PUBLISHERS': '[]'},
            {'OTERYN_WORLD_CATALOG_PUBLISHERS': '{}'},
            {staging.CHARACTER_TLS_BIND: None},
        ]
        cases += [{'OTERYN_WORLD_CATALOG_PUBLISHERS': self.catalog_values(**change)[
            'OTERYN_WORLD_CATALOG_PUBLISHERS']} for change in (
                {'extra': 1}, {'san': '*.fixture.invalid'}, {'worlds': []}, {'worlds': ['x']},
                {'worlds': [self.REAL_WORLD, self.REAL_WORLD]}, {'authority_epoch': '-1'},
                {'ruleset_id': 'plain'}, {'content_profile_id': 7}, {'publisher_id': ''},
                {'publisher_id': 'Upper'}, {'publisher_id': 'a:b'}, {'san': 'Catalog.fixture.invalid'},
                {'worlds': ['00000000-0000-0000-0000-000000000000']}, {'ruleset_id': '1a:b'},
                {'authority_epoch': 'preproduction-unallocated'})]
        cases.append({'OTERYN_WORLD_CATALOG_PUSH_ALLOW_UNALLOCATED_EPOCH': 'yes'})
        # Two publishers may share no id and no SAN.
        first = json.loads(self.catalog_values()['OTERYN_WORLD_CATALOG_PUBLISHERS'])[0]
        for change in ({'publisher_id': 'second'}, {'san': 'second.fixture.invalid'}):
            cases.append({'OTERYN_WORLD_CATALOG_PUBLISHERS': json.dumps(
                [first, {**first, 'worlds': [other], **change}])})
        for changes in cases:
            values = {**self.catalog_values(), **changes}
            values = {key: value for key, value in values.items() if value is not None}
            with self.roomy(), self.assertRaises(staging.Refusal, msg=changes):
                self.configure_store(values)
        # One certificate name is one identity.
        with self.real_data(), self.roomy(), \
                self.assertRaisesRegex(staging.Refusal, 'repeats an identity'):
            self.configure_store({**self.projection_values(),
                                  **self.catalog_values(san='projections.fixture.invalid')})

    def test_an_unallocated_epoch_is_never_the_primary_one(self):
        staging = self.staging
        values = {**self.catalog_values(authority_epoch='preproduction-unallocated'),
                  staging.CATALOG_UNALLOCATED: 'true'}
        with self.roomy(), self.assertRaisesRegex(staging.Refusal, 'wiki at 503 for good'):
            self.configure_store(values)
        first = json.loads(self.catalog_values()['OTERYN_WORLD_CATALOG_PUBLISHERS'])[0]
        second = {**first, 'publisher_id': 'second', 'san': 'second.fixture.invalid',
                  'worlds': ['01982222-2222-7222-8222-222222222222'],
                  'authority_epoch': 'preproduction-unallocated'}
        values = {**self.catalog_values(), 'OTERYN_WORLD_CATALOG_PUBLISHERS': json.dumps([first, second]),
                  staging.CATALOG_UNALLOCATED: 'true'}
        with self.roomy():
            self.configure_store(values)
        services = json.loads((self.root / staging.CHARACTER_COMPOSE).read_text())['services']
        self.assertEqual(services['portal-public']['environment'][staging.CATALOG_UNALLOCATED], 'true')

    def test_a_pinned_catalogue_source_cannot_reach_a_push(self):
        staging = self.staging
        # The portal's pinned-source settings; the push does not start beside one,
        # even an empty one, so no rendered file may name them.
        names = [f'OTERYN_WORLD_CATALOG_{name}' for name in (
            'FILE', 'SOURCE_REVISION', 'AUTHORITY_EPOCH', 'RULESET_ID', 'PROFILE_ID', 'SNAPSHOT_ID',
            'SHA256', 'URL')]
        with self.roomy():
            self.configure_store(self.catalog_values())
        for filename in ('portal.env', 'public.env', 'worker.env', staging.CHARACTER_COMPOSE):
            text = (self.root / filename).read_text()
            for name in names:
                self.assertNotRegex(text, rf'{name}\b', filename)
        for name in names:
            with self.roomy(), self.assertRaisesRegex(staging.Refusal, name, msg=name):
                self.configure_store({**self.catalog_values(), name: 'x'})

    def test_catalog_push_is_refused_on_a_production_host(self):
        self.staging.PRODUCTION_STATE.mkdir(parents=True)
        with self.roomy(), self.assertRaisesRegex(
                self.staging.Refusal,
                'character-services.env: OTERYN_WORLD_CATALOG_PUSH_ENABLED.*production'):
            self.configure_store(self.catalog_values())

    def test_real_data_stack_loads_no_sample_and_starts_no_sample_feed(self):
        staging = self.staging
        directory = self.root / 'run' / SHA
        prepared = directory / '.prepare'
        for real in (True, False):
            prepared.mkdir(parents=True, exist_ok=True)
            if real:
                (prepared / staging.REAL_DATA).write_text('')
            calls = self.replace_with(directory, prepared)
            data = [item.kwargs.get('data') for item in calls]
            up = next(item.args for item in calls if 'up' in item.args and 'portal' in item.args)
            self.assertEqual(b'sample SQL' in data, not real)
            self.assertEqual('sample-feed' in up, not real)
            # The marker of an earlier deploy never outlives it.
            (prepared / staging.REAL_DATA).unlink(missing_ok=True)

    def removal(self, apply, report=(), *, sample=False, fail=None, real_stack=False):
        """Runs remove-sample-data on an installed kept database against a fake Docker."""
        staging = self.staging
        self.kept_deploy(volume=False)
        (self.root / 'run/current').write_text(SHA)
        if real_stack:
            (self.root / 'run' / SHA / staging.REAL_DATA).write_text('')
        commands = self.removal_commands = []
        mount = self.root / 'volume'

        def run(args, **kwargs):
            if args[:2] == ['docker', 'compose']:
                args = args[10:]
            data = kwargs.get('data')
            commands.append((args, data))
            if args[:3] == ['docker', 'volume', 'ls']:
                return 'oteryn-staging_data\n'
            if '{{.Mountpoint}}' in args:
                return f'{mount}\n'
            if 'pg_dump' in args:
                kwargs['stdout'].write(b'dump bytes')
            if data and data.startswith(b'BEGIN;'):
                if fail and data.rstrip().endswith(fail):
                    raise subprocess.CalledProcessError(1, ['docker'])
                return ''.join(f'{line}\n' for line in report)
            return subprocess.CompletedProcess([], 0)

        output = io.StringIO()
        with self.host_file({'keep_database': True}), patch('sys.stdout', new=output), \
                patch.object(staging, 'host_sample_data', return_value=sample), \
                patch.object(staging, 'run', side_effect=run):
            self.removal_output = output
            staging.remove_sample_data(apply)
        return [data.rstrip().rsplit(b'\n', 1)[-1] if data else
                next(word for word in ('volume', 'stop', 'start', 'pg_dump', 'pg_restore') if word in args)
                for args, data in commands]

    def test_remove_sample_data_is_a_dry_run_unless_applied(self):
        steps = self.removal(False, ['remove world_status 3'], sample=True)
        self.assertEqual([step for step in steps if step != 'volume'], [b'ROLLBACK;'])
        self.assertIn('remove world_status 3', self.removal_output.getvalue())
        self.assertIn('--apply', self.removal_output.getvalue())

    def test_remove_sample_data_dumps_before_it_commits(self):
        staging = self.staging
        steps = self.removal(True, ['remove world_status 3'])
        self.assertEqual([step for step in steps if step != 'volume'],
                         [b'ROLLBACK;', 'stop', 'pg_dump', 'pg_restore', b'COMMIT;', 'start'])
        stopped = next(args for args, _ in self.removal_commands if 'stop' in args)
        self.assertEqual(stopped[-2:], ['sample-feed', 'worker'])
        started = next(args for args, _ in self.removal_commands if 'start' in args)
        self.assertEqual(started[-2:], ['start', 'worker'])
        saved, = (self.root / staging.DUMPS).iterdir()
        self.assertEqual(stat.S_IMODE(saved.stat().st_mode), 0o600)

    def test_remove_sample_data_restarts_what_it_stopped_when_it_fails(self):
        with self.assertRaisesRegex(self.staging.Refusal, 'changed nothing'):
            self.removal(True, fail=b'COMMIT;')
        started = next(args for args, _ in self.removal_commands if 'start' in args)
        self.assertEqual(started[-2:], ['sample-feed', 'worker'])

    def test_remove_sample_data_leaves_a_real_stack_without_a_sample_feed(self):
        self.removal(True, real_stack=True)
        self.assertFalse([args for args, _ in self.removal_commands if 'sample-feed' in args])

    def test_remove_sample_data_stops_at_a_reference_it_may_not_break(self):
        with self.assertRaisesRegex(self.staging.Refusal, 'premium_grants.world_id'):
            self.removal(True, ['blocked premium_grants.world_id 0'])
        self.assertFalse([args for args, _ in self.removal_commands if 'pg_dump' in args or 'stop' in args])

    def test_remove_sample_data_apply_needs_the_host_flag_off(self):
        with self.assertRaisesRegex(self.staging.Refusal, '"sample_data": false'):
            self.removal(True, sample=True)
        self.assertEqual(self.removal_commands, [])

    def test_remove_sample_data_needs_a_test_host_with_a_kept_database(self):
        staging = self.staging
        with self.assertRaisesRegex(staging.Refusal, 'keep_database'):
            staging.remove_sample_data(False)
        with self.host_file({'keep_database': True}), \
                self.assertRaisesRegex(staging.Refusal, 'installed kept database'):
            staging.remove_sample_data(False)
        staging.PRODUCTION_STATE.mkdir(parents=True)
        with self.assertRaisesRegex(staging.Refusal, 'production host'):
            staging.remove_sample_data(True)
        self.assertEqual(staging.parse(['remove-sample-data'])[::2], ('remove-sample-data', ''))
        self.assertEqual(staging.parse(['remove-sample-data', '--apply'])[::2], ('remove-sample-data', '--apply'))

    def test_the_removal_knows_every_table_the_sample_sql_writes(self):
        staging = self.staging
        sql = re.sub(r'--[^\n]*', '', (HERE / 'staging-sample-data.sql').read_text())
        temporary = set(re.findall(r'CREATE TEMP(?:ORARY)? TABLE (\w+)', sql))
        written = set(re.findall(r'\b(?:INSERT INTO|UPDATE|COPY|DELETE FROM)\s+(?!SET\b)([\w.]+)', sql)) - temporary
        handled = {table for table, _ in staging.SAMPLE_REMOVAL + staging.SAMPLE_FINAL}
        known = handled | set(staging.SAMPLE_VERSIONED) | set(staging.SAMPLE_KEPT)
        self.assertEqual(written - known, set())
        self.assertEqual(handled & set(staging.SAMPLE_KEPT), set())
        schema = ''.join(path.read_text() for path in (HERE.parents[1] / 'portal-rs/migrations').glob('*.sql'))
        for table in known:
            self.assertRegex(schema, rf'CREATE TABLE (?:IF NOT EXISTS )?(?:public\.)?{table}\b')
        removal = staging.sample_removal_sql(True).decode()
        for table in staging.SAMPLE_KEPT:
            self.assertNotRegex(removal, rf'\b(?:DELETE FROM|UPDATE) {table}\b')
        for forbidden in ('CASCADE', 'TRUNCATE', 'DISABLE', 'session_replication_role'):
            self.assertNotIn(forbidden, removal)
        self.assertIn("SET LOCAL lock_timeout = '5s';", removal)
        # Every fixed id group is named by the removal. Deaths (7004) and league
        # seasons and challenges (7008, 7009) go with their tables' authority.
        groups = set(re.findall(r'019a0000-0000-(\d{4})-', sql))
        self.assertEqual(groups - set(re.findall(r'019a0000-0000-(\d{4})-', removal)) - {'7004', '7008', '7009'}, set())


from test_prepare_test_host import PrepareTestHost  # noqa: E402,F401


if __name__ == '__main__':
    unittest.main()
