"""Exercise the staging runner's forced SSH command without touching Oracle."""
from contextlib import redirect_stdout
import importlib.util
import io
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
SHA = 'b' * 40
OTHER = 'c' * 40
ATTEMPT = '1' * 32


def load():
    spec = importlib.util.spec_from_file_location('staging_ssh', HERE / 'staging-ssh.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def completed(code, stdout=''):
    return subprocess.CompletedProcess([], code, stdout=stdout)


class StagingSsh(unittest.TestCase):
    def setUp(self):
        self.ssh = load()
        self.version = completed(0, 'staging-attempt-v1\n')

    def test_protocol_refuses_rolled_back_cli_before_any_deploy_or_result(self):
        for old in (completed(2), completed(0, 'staging-previous\n')):
            for command in (f'deploy {SHA}', f'status {SHA}', f'logs {SHA}', 'protocol'):
                with self.subTest(command=command, code=old.returncode), \
                        patch.object(self.ssh.subprocess, 'run', return_value=old) as run:
                    self.assertEqual(self.ssh.main({'SSH_ORIGINAL_COMMAND': command}), 78)
                    run.assert_called_once()
                    self.assertEqual(run.call_args.args[0][-1], 'protocol')
        with patch.object(self.ssh.subprocess, 'run', return_value=self.version) as run, \
                redirect_stdout(io.StringIO()) as output:
            self.assertEqual(self.ssh.main({'SSH_ORIGINAL_COMMAND': 'protocol'}), 0)
            self.assertEqual(output.getvalue(), 'staging-attempt-v1\n')
            run.assert_called_once()

    def test_accepts_only_the_bounded_commands(self):
        parse = self.ssh.parse
        self.assertEqual(parse('status'), ['status'])
        self.assertEqual(parse('logs'), ['logs'])
        self.assertEqual(parse(f'deploy {SHA}'), ['deploy', SHA])
        self.assertEqual(parse(f'deploy {SHA} specs/legal-pages.spec.mjs'),
                         ['deploy', SHA, 'specs/legal-pages.spec.mjs'])
        self.assertEqual(parse(f'deploy {SHA} --pg-tests oteryn-db,oteryn-web'),
                         ['deploy', SHA, '--pg-tests', 'oteryn-db,oteryn-web'])
        self.assertEqual(parse(f'deploy {SHA} specs/a/b.spec.mjs --pg-tests oteryn-db'),
                         ['deploy', SHA, 'specs/a/b.spec.mjs', '--pg-tests', 'oteryn-db'])

    def test_forwards_exact_sha_status_and_logs(self):
        for command, forwarded in (('status', 'runner-status'), ('logs', 'runner-report')):
            with self.subTest(command=command), \
                    patch.object(self.ssh.subprocess, 'run', side_effect=[self.version, completed(2)]) as run:
                self.assertEqual(self.ssh.main({'SSH_ORIGINAL_COMMAND': f'{command} {SHA}'}), 2)
                self.assertEqual(run.call_args.args[0][-2:], [forwarded, SHA])
        for command in ('status', 'logs', 'report'):
            with self.subTest(command=command), \
                    patch.object(self.ssh.subprocess, 'run', side_effect=[self.version, completed(0)]) as run:
                self.assertEqual(self.ssh.main({'SSH_ORIGINAL_COMMAND': f'{command} {SHA} {ATTEMPT}'}), 0)
                self.assertEqual(run.call_args.args[0][-3:], [command, SHA, ATTEMPT])

    def test_refuses_everything_else(self):
        for command in (
            '', 'bash', 'status; id', 'logs extra', 'deploy', f'deploy {SHA.upper()}',
            f'deploy {SHA[:39]}', f'deploy {SHA} ../x.spec.mjs', f'deploy {SHA} specs/../x.spec.mjs',
            f'deploy {SHA} specs/x.js', f'deploy {SHA} /etc/passwd', f'deploy {SHA} --pg-tests',
            f'deploy {SHA} --pg-tests a;b', f'deploy {SHA} specs/a.spec.mjs --other x',
            f'deploy {SHA} specs/a.spec.mjs specs/b.spec.mjs',
            'protocol extra', f'report {SHA}', f'report {SHA} ../receipt',
            f'status {SHA} {ATTEMPT.upper()}g', f'logs {SHA} {ATTEMPT} extra',
        ):
            with self.subTest(command=command), self.assertRaises(self.ssh.Refusal):
                self.ssh.parse(command)

    def test_refused_command_never_reaches_the_cli(self):
        with patch.object(self.ssh.subprocess, 'run') as run:
            self.assertEqual(self.ssh.main({'SSH_ORIGINAL_COMMAND': 'sh -c id'}), 64)
        run.assert_not_called()

    def test_deploy_waits_for_another_pending_sha(self):
        status = f'{{"current_sha": "{OTHER}", "ready": true}}\n{{"sha": "{OTHER}", "phase": "build"}}\n'
        with patch.object(self.ssh.subprocess, 'run', side_effect=[self.version, completed(2, status)]) as run:
            self.assertEqual(self.ssh.main({'SSH_ORIGINAL_COMMAND': f'deploy {SHA}'}), 75)
        self.assertEqual(run.call_count, 2)
        self.assertEqual(run.call_args.args[0][-1], 'status')

    def test_deploy_runs_cli_with_an_argument_list(self):
        results = [self.version, completed(0, f'{{"sha": "{OTHER}", "phase": "passed"}}\n'), completed(0)]
        with patch.object(self.ssh.subprocess, 'run', side_effect=results) as run:
            self.assertEqual(self.ssh.main({'SSH_ORIGINAL_COMMAND': f'deploy {SHA} specs/a.spec.mjs'}), 0)
        argv = run.call_args.args[0]
        self.assertEqual(argv[1:], [self.ssh.CLI, 'runner-deploy', SHA, 'specs/a.spec.mjs'])
        self.assertNotIn('shell', run.call_args.kwargs)
        self.assertNotIn('SSH_ORIGINAL_COMMAND', run.call_args.kwargs['env'])

    def test_same_sha_pending_is_left_to_the_cli(self):
        results = [self.version, completed(2, f'{{"sha": "{SHA}", "phase": "build"}}\n'), completed(1)]
        with patch.object(self.ssh.subprocess, 'run', side_effect=results):
            self.assertEqual(self.ssh.main({'SSH_ORIGINAL_COMMAND': f'deploy {SHA}'}), 1)

    def test_status_return_code_is_forwarded(self):
        with patch.object(self.ssh.subprocess, 'run', side_effect=[self.version, completed(2)]):
            self.assertEqual(self.ssh.main({'SSH_ORIGINAL_COMMAND': 'status'}), 2)


if __name__ == '__main__':
    unittest.main()
