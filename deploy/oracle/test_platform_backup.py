"""Exercise the Platform backup producer and offsite reader with fake subprocesses."""
import contextlib
import datetime as dt
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent


def load_script(name):
    spec = importlib.util.spec_from_file_location(name.replace('-', '_'), HERE / f'{name}.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


platform = load_script('platform-backup')
offsite = load_script('offsite-backup')


class PlatformBackup(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.spool = self.root / 'spool'
        self.spool.mkdir()
        (self.spool / 'wal').mkdir()
        self.state = self.root / 'state'
        self.enterContext(patch.object(platform, 'STATE', self.state))
        self.enterContext(patch.object(platform.subprocess, 'run', side_effect=self.fake_docker))
        self.addCleanup(os.umask, os.umask(0o077))
        self.failed_command = None
        self.commands = []

    def host_path(self, path):
        return self.spool / Path(path).relative_to('/var/lib/oteryn-postgres-backup')

    def fake_docker(self, argv, *, check, capture_output, text, errors, timeout):
        self.assertEqual(argv[0], 'docker')
        self.assertTrue(check and capture_output and text)
        self.assertEqual(errors, 'replace')
        self.assertEqual(timeout, 3600)
        container = 'oteryn-portal-portal-pg-1'
        if argv[1] == 'inspect':
            self.assertEqual(argv[2:], ['--format', '{{json .Mounts}}', container])
            return subprocess.CompletedProcess(argv, 0, json.dumps([{
                'Type': 'volume', 'Name': 'oteryn-oracle_postgres_backup',
                'Destination': '/var/lib/oteryn-postgres-backup', 'Source': str(self.spool),
                'RW': True,
            }]))
        self.assertEqual(argv[1:3], ['exec', '--user'])
        self.assertEqual(argv[4], container)
        command, *args = argv[5:]
        self.commands.append(command)
        self.assertEqual(argv[3], 'root' if command == 'chown' else 'postgres')
        if command == self.failed_command:
            message = ('no pg_hba.conf entry for replication connection'
                       if command == 'pg_basebackup' else 'backup verification failed')
            raise subprocess.CalledProcessError(1, argv, stderr=message)

        connection = ['-w', '-h', '/var/run/postgresql', '-U', 'oteryn_portal']
        if command == 'chown':
            self.assertEqual(args[0], 'postgres:postgres')
            for path in args[1:]:
                self.assertTrue(self.host_path(path).is_dir())
        elif command == 'pg_basebackup':
            self.assertEqual(args[:6], [*connection, '-D'])
            self.assertEqual(args[7:], ['-Ft', '-z', '-X', 'stream', '-c', 'fast', '--no-clean'])
            for name in offsite.PHYSICAL:
                (self.host_path(args[6]) / name).write_text(f'fake {name}\n')
        elif command == 'mkdir':
            self.host_path(args[-1]).mkdir(parents=args[0] == '-p', exist_ok=args[0] == '-p')
        elif command == 'tar':
            self.assertEqual(args[::2][:2], ['-xzf', '-C'])
            archive = self.host_path(args[1])
            self.assertTrue(archive.is_file())
            (self.host_path(args[3]) / archive.name.removesuffix('.tar.gz')).touch()
        elif command == 'cp':
            shutil.copyfile(*(self.host_path(path) for path in args))
        elif command == 'pg_verifybackup':
            verify = self.host_path(args[0])
            for name in ('base', 'pg_wal/pg_wal', 'backup_manifest'):
                self.assertTrue((verify / name).is_file())
            self.assert_unpublished()
        elif command == 'pg_dump':
            self.assertEqual(args[:-1], [*connection, '-d', 'portal', '-Fc', '-f'])
            self.host_path(args[-1]).write_bytes(b'fake PostgreSQL custom archive')
        elif command == 'pg_restore':
            self.assertEqual(args[:2], ['--list', '--file'])
            self.assertTrue(self.host_path(args[-1]).is_file())
            self.assert_unpublished()
            self.host_path(args[2]).write_text('fake TOC from pg_restore\n')
        else:
            self.fail(f'unexpected subprocess {argv}')
        return subprocess.CompletedProcess(argv, 0, '')

    def run_job(self, code):
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as err:
            self.assertEqual(platform.main(), code, err.getvalue())
        status = json.loads((self.state / 'platform-backup.json').read_text())
        self.assertEqual(set(status), {'ok', 'started_at', 'finished_at', 'error'})
        self.assertEqual(status['ok'], code == 0)
        return status

    def assert_unpublished(self):
        for kind in ('base', 'dump'):
            self.assertEqual(list(offsite.backup_groups('platform', self.spool, kind)), [])
            self.assertFalse(any(re.fullmatch(offsite.STAMP, path.name)
                                 for path in (self.spool / kind).iterdir()))

    def test_produced_groups_are_accepted_by_offsite_backup(self):
        started = offsite.parse_stamp('20261130T023000Z')
        base_end = started + dt.timedelta(seconds=10)
        dump_end = base_end + dt.timedelta(seconds=20)
        finished = dump_end + dt.timedelta(seconds=5)
        with patch.object(platform, 'dt') as clock:
            clock.datetime.now.side_effect = [started, base_end, dump_end, finished]
            status = self.run_job(0)
        self.assertEqual(status['started_at'], started.isoformat())
        self.assertEqual(status['finished_at'], finished.isoformat())
        self.assertIsNone(status['error'])
        base, = offsite.backup_groups('platform', self.spool, 'base')
        dump, = offsite.backup_groups('platform', self.spool, 'dump')
        self.assertEqual(offsite.backup_end(base), base_end)
        self.assertEqual(base.stamp, base_end.strftime(offsite.FORMAT))
        self.assertEqual(dump.name, base.name)
        self.assertEqual((dump.directory / 'dump.info').read_text(),
                         f'end_epoch={int(dump_end.timestamp())}\n')
        self.assertEqual((dump.directory / 'oteryn_platform.toc').read_text(),
                         'fake TOC from pg_restore\n')
        for group in (base, dump):
            self.assertEqual(group.name, started.strftime(offsite.FORMAT))
            self.assertEqual(set(group.names), {path.name for path in group.directory.iterdir()})
            self.assertRegex(offsite.fingerprint(group), rf'^{offsite.SHA}$')
        self.assertFalse(list(self.spool.glob('.*.partial-*')))

    def test_either_verification_failure_preserves_hidden_partials(self):
        for command in ('pg_verifybackup', 'pg_restore'):
            with self.subTest(command=command):
                self.failed_command = command
                self.assertIn(f'{command} failed', self.run_job(1)['error'])
                self.assert_unpublished()
                partials = list(self.spool.glob('.*.partial-*'))
                self.assertEqual(len(partials), 2)
                self.assertTrue(any((path / 'base.tar.gz').is_file() for path in partials))
                self.assertFalse(any((path / marker).exists() for path in partials
                                     for marker in ('backup.info', 'dump.info')))
                for path in partials:
                    shutil.rmtree(path)

    def test_replication_hba_failure_explains_the_required_rule(self):
        self.failed_command = 'pg_basebackup'
        self.assertIn('local replication oteryn_portal peer map=portal_backup',
                      self.run_job(1)['error'])
        self.assertEqual(self.commands, ['chown', 'pg_basebackup'])
        self.assert_unpublished()

    def test_failed_second_rename_rolls_back_the_first(self):
        rename = Path.rename

        def fail_dump_rename(path, destination):
            if destination.parent == self.spool / 'dump':
                self.assertTrue((path / 'dump.info').is_file())
                raise OSError('simulated rename failure')
            return rename(path, destination)

        with patch.object(Path, 'rename', fail_dump_rename):
            self.assertIn('OSError', self.run_job(1)['error'])
        self.assert_unpublished()
        self.assertEqual(len(list(self.spool.glob('.base-*.partial-*/backup.info'))), 1)
        self.assertEqual(len(list(self.spool.glob('.dump-*.partial-*/dump.info'))), 1)


if __name__ == '__main__':
    unittest.main()
