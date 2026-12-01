"""Real PostgreSQL 18.6 PITR drills with a stand-in R2 transport."""
import contextlib
import datetime as dt
import importlib.util
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile
import time
import unittest
from unittest.mock import patch
import uuid

from test_offsite_backup import fake_tools, sums

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('restore_test', HERE / 'restore-test.py')
restore = importlib.util.module_from_spec(spec)
spec.loader.exec_module(restore)
backup = restore.backup


def docker(*args):
    return subprocess.run(['docker', *args], check=True, capture_output=True,
                          text=True, timeout=120).stdout.strip()


def sql(container, database, statement):
    return docker('exec', '--user', 'postgres', container, 'psql', '-XAt',
                  '-v', 'ON_ERROR_STOP=1', '-d', database, '-c', statement)


def wait_until(check):
    for _ in range(100):
        try:
            if check():
                return
        except subprocess.CalledProcessError:
            pass
        time.sleep(0.1)
    raise AssertionError('PostgreSQL fixture did not become ready')


class RestoreProbeTest(unittest.TestCase):
    def test_probe_connects_to_the_backup_producers_database_and_role(self):
        for cluster, database, role, row in (
            ('platform', 'portal', 'oteryn_portal', b'f|1|0|2'),
            ('game', 'oteryn_game', 'postgres', b'f|1|2'),
        ):
            with self.subTest(cluster=cluster), patch.object(restore, 'docker', return_value=row) as run:
                self.assertEqual(restore.sql_check('fixture', cluster)['latest_migration'], 2)
                self.assertEqual(run.call_args.args[run.call_args.args.index('-d') + 1], database)
                self.assertEqual(run.call_args.args[run.call_args.args.index('-U') + 1], role)

    def test_legacy_probe_overrides_refuse_hba_metacharacters(self):
        with tempfile.TemporaryDirectory() as scratch, patch.object(backup, 'CONFIG', Path(scratch)), \
             patch.object(restore, 'docker') as docker:
            for key, valid, invalid in (
                ('platform-database', 'oteryn_platform', 'portal,all'),
                ('platform-role', 'postgres', 'postgres all trust'),
            ):
                config = Path(scratch) / key
                config.touch(mode=0o600)
                config.write_text(valid)
                self.assertIn(valid, restore.probe_connection('platform'))
                config.write_text(invalid)
                with self.assertRaisesRegex(backup.BackupError, 'invalid Platform drill'):
                    restore.recover('platform', Path(scratch), dt.datetime.now(backup.UTC))
                config.unlink()
            docker.assert_not_called()


class RestoreTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.root = Path(cls.enterClassContext(tempfile.TemporaryDirectory(dir='/tmp')))
        config, cls.bin = fake_tools(cls.root)
        cls.enterClassContext(patch.object(backup, 'CONFIG', config))
        cls.enterClassContext(patch.object(backup, 'STATE', cls.root / 'state'))
        cls.enterClassContext(patch.dict(os.environ, {'PATH': f'{cls.bin}:{os.environ["PATH"]}'}))
        source = 'oteryn-restore-fixture-' + uuid.uuid4().hex
        cls.addClassCleanup(docker, 'rm', '--force', '--volumes', source)
        docker('run', '-d', '--rm', '--network', 'none', '--name', source,
               '-e', 'POSTGRES_HOST_AUTH_METHOD=trust',
               '--mount', f'type=bind,src={HERE}/game-postgres/archive-wal.sh,dst=/fixture-archive.sh,readonly',
               '--entrypoint', 'bash', backup.IMAGE, '-ec',
               'install -m 644 /fixture-archive.sh /archive-wal.sh;'
               ' install -d -o postgres -m 700 /var/lib/oteryn-postgres-backup/wal /physical;'
               ' exec docker-entrypoint.sh postgres "$@"',
               '--', '-c', 'archive_mode=on',
               '-c', "archive_command=/bin/bash /archive-wal.sh '%p' '%f'", '-c', 'listen_addresses=')
        wait_until(lambda: docker('exec', source, 'bash', '-ec',
                                  'test "$(head -n1 "$PGDATA/postmaster.pid")" = 1 && echo ready'))
        cls.roots = {cluster: cls.root / cluster for cluster in backup.CLUSTERS}
        cls.enterClassContext(patch.object(backup, 'cluster_spool', side_effect=cls.roots.__getitem__))
        stamp = dt.datetime.now(backup.UTC).strftime(backup.FORMAT)
        sql(source, 'postgres', 'CREATE ROLE oteryn_portal LOGIN')
        databases = {'platform': 'portal', 'game': 'oteryn_game'}
        for cluster, db in databases.items():
            sql(source, 'postgres', f'CREATE DATABASE {db}')
            schema = ('CREATE TABLE accounts (id int); CREATE TABLE account_characters (id int);'
                      if cluster == 'platform' else
                      'CREATE SCHEMA admin_read; CREATE TABLE admin_read.characters (id int);')
            sql(source, db, schema + ' CREATE TABLE _sqlx_migrations (version bigint, success bool);'
                ' INSERT INTO _sqlx_migrations VALUES (1, true)')
            if cluster == 'platform':
                sql(source, db, 'GRANT SELECT ON ALL TABLES IN SCHEMA public TO oteryn_portal')
        docker('exec', '--user', 'postgres', source, 'pg_basebackup',
               '-D', '/physical', '-Ft', '-z', '-X', 'stream', '-c', 'fast',
               '--manifest-checksums=SHA256')
        platform = cls.roots['platform']
        game = cls.roots['game']
        base = platform / 'base' / stamp
        base.mkdir(parents=True)
        docker('cp', source + ':/physical/.', str(base))
        sums(base, 'SHA256SUMS', backup.PHYSICAL)
        (base / 'backup.info').write_text(f'end_epoch={int(time.time())}\n')
        physical = game / 'daily' / stamp / 'physical'
        physical.mkdir(parents=True)
        for file in backup.PHYSICAL:
            shutil.copyfile(base / file, physical / file)
        for cluster, table in [('platform', 'accounts'), ('game', 'admin_read.characters')]:
            sql(source, databases[cluster], f'INSERT INTO {table} VALUES (1);'
                ' INSERT INTO _sqlx_migrations VALUES (2, true)')
        target = dt.datetime.now(backup.UTC)
        for cluster, table in [('platform', 'accounts'), ('game', 'admin_read.characters')]:
            sql(source, databases[cluster], f'INSERT INTO {table} VALUES (2);'
                ' INSERT INTO _sqlx_migrations VALUES (3, true)')
        wal = sql(source, 'postgres', 'SELECT pg_walfile_name(pg_switch_wal())')
        try:
            wait_until(lambda: docker('exec', source, 'test', '-s',
                                      f'/var/lib/oteryn-postgres-backup/wal/{wal}.gz') == '')
        except AssertionError as error:
            raise AssertionError(f'missing WAL {wal}: '
                                 + sql(source, 'postgres', 'SELECT * FROM pg_stat_archiver')
                                 + '\n' + sql(source, 'postgres', 'SHOW archive_mode; SHOW archive_command')
                                 + '\n' + docker('exec', source, 'ls', '-l',
                                                 '/var/lib/oteryn-postgres-backup/wal')
                                 + '\n' + docker('logs', source)) from error
        for cluster, root in cls.roots.items():
            (root / 'wal').mkdir()
            docker('cp', source + ':/var/lib/oteryn-postgres-backup/wal/.', str(root / 'wal'))
            docker('exec', '--user', 'postgres', source, 'pg_dump',
                   '-Fc', '-f', f'/tmp/{cluster}.dump', databases[cluster])
        dump = platform / 'dump' / stamp
        dump.mkdir(parents=True)
        docker('cp', source + ':/tmp/platform.dump', str(dump / 'oteryn_platform.dump'))
        toc = docker('exec', source, 'pg_restore', '--list', '/tmp/platform.dump')
        (dump / 'oteryn_platform.toc').write_text(toc + '\n')
        sums(dump, 'SHA256SUMS', ('oteryn_platform.dump', 'oteryn_platform.toc'))
        (dump / 'dump.info').write_text('format=1\n')
        docker('cp', source + ':/tmp/game.dump', str(physical.parent / 'game.dump'))
        cls.target = target
        cls.stamp = stamp
        if backup.run_job('offsite-backup', backup.sync):
            raise AssertionError((backup.STATE / 'offsite-backup.json').read_text())

    def result(self):
        return {'started_at': (self.target + dt.timedelta(minutes=10)).isoformat()}

    def run_drill(self, code):
        def verify(scratch, receipts, status):
            status.update(self.result())
            restore.drill(scratch, receipts, status)

        self.assertEqual(backup.run_job('restore-test', verify), code)
        evidence = json.loads((backup.STATE / 'restore-test.json').read_text())
        self.assertEqual(evidence['ok'], code == 0)
        return evidence

    def assert_restored(self, evidence, cluster):
        self.assertEqual(evidence['target_time'], self.target.isoformat())
        counts = {'platform': {'public.accounts': 1, 'public.account_characters': 0},
                  'game': {'admin_read.characters': 1}}
        database = evidence['clusters'][cluster]
        self.assertEqual(database['base'], self.stamp)
        self.assertEqual(database['row_counts'], counts[cluster])
        self.assertEqual(database['latest_migration'], 2)
        self.assertGreater(database['remote_wal_objects'], 0)

    def test_restores_both_databases_to_target_and_verifies_replayed_r2_wal(self):
        volumes = set(docker('volume', 'ls', '-q').splitlines())
        evidence = self.run_drill(0)
        for cluster in backup.CLUSTERS:
            self.assert_restored(evidence, cluster)
        self.assertEqual(set(docker('volume', 'ls', '-q').splitlines()), volumes)

    def test_refuses_corrupt_ciphertext_and_writes_failure_status(self):
        target = next((self.bin / 'bucket' / 'platform' / 'base').rglob('*.age'))
        original = target.read_bytes()
        self.addCleanup(target.write_bytes, original)
        target.write_bytes(original + b'corruption')

        evidence = self.run_drill(1)
        self.assertIn('R2 ciphertext checksum mismatch', evidence['cluster_errors']['platform'])
        self.assertEqual(set(evidence['clusters']), {'game'})
        self.assert_restored(evidence, 'game')

    def test_unavailable_game_spool_still_records_platform_recovery(self):
        def lookup(cluster):
            if cluster == 'game':
                raise backup.BackupError('Docker backup spool lookup failed')
            return self.roots[cluster]

        with patch.object(backup, 'cluster_spool', side_effect=lookup):
            evidence = self.run_drill(1)
        self.assertEqual(evidence['cluster_errors'], {'game': 'Docker backup spool lookup failed'})
        self.assertEqual(set(evidence['clusters']), {'platform'})
        self.assert_restored(evidence, 'platform')

    def test_bad_game_inventory_still_records_platform_recovery(self):
        base = next((self.bin / 'bucket' / 'game' / 'base').rglob('*.age'))
        duplicate = base.with_name(base.name.split('-')[0] + '-' + 'a' * 64 + '.tar.age')
        for path, diagnostic in ((duplicate, 'duplicate R2 backup identity'),
                                 (base.parents[1] / '20261301T000000Z' / base.name,
                                  'invalid R2 backup timestamp')):
            with self.subTest(diagnostic=diagnostic):
                path.parent.mkdir(exist_ok=True)
                path.touch()
                try:
                    evidence = self.run_drill(1)
                    self.assertIn(diagnostic, evidence['cluster_errors']['game'])
                    self.assertEqual(set(evidence['clusters']), {'platform'})
                    self.assert_restored(evidence, 'platform')
                finally:
                    path.unlink()

    def test_platform_receipt_failure_still_records_game_recovery(self):
        with contextlib.closing(sqlite3.connect(backup.STATE / 'receipts.sqlite3')) as db:
            receipts = backup.Receipts(db)
            identity = f'platform/base/{self.stamp}'
            item = receipts.get(identity)
            self.assertIsNotNone(item)
            receipts.record(item._replace(cipher='a' * 64))
            try:
                evidence = self.run_drill(1)
            finally:
                receipts.record(item)
        self.assertIn('receipt or plaintext checksum mismatch', evidence['cluster_errors']['platform'])
        self.assertEqual(set(evidence['clusters']), {'game'})
        self.assert_restored(evidence, 'game')

    def test_platform_restore_failure_still_records_game_recovery(self):
        wal = self.roots['platform'] / 'wal'
        saved = wal.rename(wal.with_name('wal-saved'))
        wal.mkdir()
        try:
            evidence = self.run_drill(1)
        finally:
            wal.rmdir()
            saved.rename(wal)
        self.assertIn('platform PITR to target failed', evidence['cluster_errors']['platform'])
        self.assertEqual(set(evidence['clusters']), {'game'})
        self.assert_restored(evidence, 'game')

    def test_missing_wal_cannot_pass_target_and_scratch_is_cleaned(self):
        volumes = set(docker('volume', 'ls', '-q').splitlines())
        group = restore.newest_base('platform', self.roots['platform'], self.target)
        with backup.staged(group, self.root, backup.fingerprint(group)) as copy:
            (copy.directory / 'wal').mkdir()
            with self.assertRaisesRegex(backup.BackupError, 'PITR to target failed'):
                restore.recover('platform', copy.directory, self.target)
        self.assertEqual(set(docker('volume', 'ls', '-q').splitlines()), volumes)


if __name__ == '__main__':
    unittest.main()
