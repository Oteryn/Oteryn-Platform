"""Real PostgreSQL 18.6 PITR drills with a stand-in R2 transport."""
import datetime as dt
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import unittest
from unittest.mock import patch
import uuid

from test_offsite_backup import fake_tools, platform_config, sums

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
        cls.enterClassContext(patch.object(backup, 'spools', return_value=cls.roots))
        stamp = dt.datetime.now(backup.UTC).strftime(backup.FORMAT)
        for cluster in backup.CLUSTERS:
            db = 'oteryn_' + cluster
            sql(source, 'postgres', f'CREATE DATABASE {db}')
            schema = ('CREATE TABLE accounts (id int); CREATE TABLE account_characters (id int);'
                      if cluster == 'platform' else
                      'CREATE SCHEMA admin_read; CREATE TABLE admin_read.characters (id int);')
            sql(source, db, schema + ' CREATE TABLE _sqlx_migrations (version bigint, success bool);'
                ' INSERT INTO _sqlx_migrations VALUES (1, true)')
        sql(source, 'oteryn_platform', 'CREATE ROLE oteryn_portal LOGIN;'
            ' GRANT SELECT ON ALL TABLES IN SCHEMA public TO oteryn_portal')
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
            sql(source, f'oteryn_{cluster}', f'INSERT INTO {table} VALUES (1);'
                ' INSERT INTO _sqlx_migrations VALUES (2, true)')
        target = dt.datetime.now(backup.UTC)
        for cluster, table in [('platform', 'accounts'), ('game', 'admin_read.characters')]:
            sql(source, f'oteryn_{cluster}', f'INSERT INTO {table} VALUES (2);'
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
                   '-Fc', '-f', f'/tmp/{cluster}.dump', f'oteryn_{cluster}')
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
        cls.target_wal = wal
        if backup.run_job('offsite-backup', backup.sync):
            raise AssertionError((backup.STATE / 'offsite-backup.json').read_text())

    def result(self):
        return {'started_at': (self.target + dt.timedelta(minutes=10)).isoformat()}

    def test_restores_both_databases_to_target_and_verifies_replayed_r2_wal(self):
        volumes = set(docker('volume', 'ls', '-q').splitlines())

        def verify(scratch, receipts, status):
            status.update(self.result())
            restore.drill(scratch, receipts, status)

        self.assertEqual(backup.run_job('restore-test', verify), 0)
        evidence = json.loads((backup.STATE / 'restore-test.json').read_text())
        self.assertEqual(evidence['target_time'], self.target.isoformat())
        counts = {'platform': {'public.accounts': 1, 'public.account_characters': 0},
                  'game': {'admin_read.characters': 1}}
        for cluster, rows in counts.items():
            database = evidence['clusters'][cluster]
            self.assertEqual(database['base'], self.stamp)
            self.assertEqual(database['row_counts'], rows)
            self.assertEqual(database['latest_migration'], 2)
            self.assertGreater(database['remote_wal_objects'], 0)
        self.assertEqual(set(docker('volume', 'ls', '-q').splitlines()), volumes)

    def test_platform_drill_restores_from_configured_copy_without_the_spool(self):
        config = platform_config(self.root, backup.CONFIG)
        database = config / 'database'
        database.write_text('oteryn_platform\n')
        database.chmod(0o600)
        state = self.root / 'platform-state'
        with patch.object(backup, 'PLATFORM_CONFIG', config), \
             patch.object(backup, 'platform_spool', return_value=self.roots['platform']):
            self.assertEqual(backup.run_job('offsite-backup', backup.sync_platform, state=state), 0)

        def verify(scratch, receipts, result):
            result['started_at'] = (self.target + dt.timedelta(seconds=300)).isoformat()
            restore.drill_platform(scratch, receipts, result)

        volumes = set(docker('volume', 'ls', '-q').splitlines())
        with patch.object(backup, 'PLATFORM_CONFIG', config), \
             patch.object(backup, 'platform_spool', side_effect=AssertionError('spool unavailable')), \
             patch.object(backup, 'spools', side_effect=AssertionError('spool unavailable')):
            status = state / 'restore-test.json'
            destination = self.bin / 'external-copy' / 'platform'
            later_stamp = (self.target + dt.timedelta(seconds=1)).strftime(backup.FORMAT)
            for kind, name in [('dump', later_stamp), ('wal', '000000010000FFFF000000FE.gz')]:
                existing = next((destination / kind).rglob('*.age'))
                later = destination / kind / name / later_stamp / existing.name
                later.parent.mkdir(parents=True)
                shutil.copyfile(existing, later)
                self.addCleanup(later.unlink, missing_ok=True)
            self.assertEqual(backup.run_job('restore-test', verify, state=state, lock_name='restore.lock'), 0,
                             status.read_text())
            evidence = json.loads(status.read_text())

            required = next((destination / 'wal' / (self.target_wal + '.gz')).rglob('*.age'))
            with tempfile.TemporaryDirectory(dir=state) as work:
                removed = Path(work) / required.name
                required.rename(removed)
                try:
                    self.assertEqual(
                        backup.run_job('restore-test', verify, state=state, lock_name='restore.lock'), 1,
                        status.read_text())
                    self.assertIn('PITR to target failed', status.read_text())
                finally:
                    removed.rename(required)

            base = next((destination / 'base').rglob('*.age'))
            base.write_bytes(base.read_bytes() + b'corruption')
            self.assertEqual(backup.run_job('restore-test', verify, state=state, lock_name='restore.lock'), 1)
            self.assertIn('off-NAS ciphertext checksum mismatch', status.read_text())
        self.assertEqual(evidence['target_time'], self.target.isoformat())
        self.assertEqual(evidence['rpo_seconds'], 300)
        self.assertEqual(evidence['rto_seconds'], 14400)
        self.assertLess(evidence['restore_seconds'], 14400)
        self.assertEqual(list(evidence['clusters']), ['platform'])
        platform = evidence['clusters']['platform']
        self.assertEqual(platform['base'], self.stamp)
        self.assertEqual(platform['dump'], self.stamp)
        self.assertEqual(platform['row_counts'], {'public.accounts': 1, 'public.account_characters': 0})
        self.assertEqual(platform['latest_migration'], 2)
        self.assertGreater(platform['remote_wal_objects'], 0)
        self.assertEqual(set(docker('volume', 'ls', '-q').splitlines()), volumes)

    def test_refuses_corrupt_ciphertext_and_writes_failure_status(self):
        target = next((self.bin / 'bucket' / 'platform' / 'base').rglob('*.age'))
        original = target.read_bytes()
        self.addCleanup(target.write_bytes, original)
        target.write_bytes(original + b'corruption')

        def verify(scratch, receipts, status):
            status.update(self.result())
            restore.drill(scratch, receipts, status)

        self.assertEqual(backup.run_job('restore-test', verify), 1)
        self.assertIn('R2 ciphertext checksum mismatch',
                      (backup.STATE / 'restore-test.json').read_text())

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
