"""Real PostgreSQL 18.6 PITR drills with a stand-in R2 transport."""
import contextlib
import datetime as dt
import importlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tarfile
import tempfile
import time
import unittest
from unittest.mock import patch
import uuid

import test_actions_deploy as actions_tests
from test_maintenance import PostgresFixture
from test_offsite_backup import fake_tools, fixture_group, platform_config, sums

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
                    restore.recover('platform', Path(scratch), dt.datetime.now(backup.UTC), 1)
                config.unlink()
            docker.assert_not_called()


class LostWalChecksumTest(unittest.TestCase):
    def test_unused_wal_without_checksum_is_skipped_and_replayed_wal_still_needs_one(self):
        with tempfile.TemporaryDirectory() as temporary:
            root, scratch = Path(temporary) / 'spool', Path(temporary) / 'scratch'
            wal = root / 'wal'
            wal.mkdir(parents=True)
            scratch.mkdir()
            old, kept, lost = ('000000010000000000000001.gz', '000000010000000000000003.gz',
                               '000000010000000000000004.gz')
            for name in old, kept, lost:
                (wal / name).write_bytes(b'WAL ' + name.encode())
                sums(wal, name + '.sha256', (name,))
            for name in old, lost:
                (wal / (name + '.sha256')).unlink()

            archive = restore.wal_archive('platform', root)
            self.assertEqual(set(archive), {old, kept, lost})
            staged = restore.stage_wal(archive, scratch, '000000010000000000000003')
            self.assertEqual(set(staged), {kept, lost})
            self.assertEqual({path.name for path in (scratch / 'wal').iterdir()},
                             {kept, kept + '.sha256', lost})
            backup.fingerprint(staged[kept])
            with self.assertRaisesRegex(backup.BackupError, 'checksum|missing or invalid'):
                backup.fingerprint(staged[lost])

    def test_invalid_wal_checksum_path_is_still_refused(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            wal = root / 'wal'
            wal.mkdir()
            name = '000000010000000000000003.gz'
            (wal / name).write_bytes(b'WAL')
            (wal / (name + '.sha256')).mkdir()
            with self.assertRaisesRegex(backup.BackupError, 'missing checksum'):
                restore.wal_archive('platform', root)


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
        databases = cls.databases = {'platform': 'portal', 'game': 'oteryn_game'}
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
        database.write_text(self.databases['platform'] + '\n')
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

    def test_platform_receipt_failure_still_records_game_recovery(self):
        with contextlib.closing(sqlite3.connect(backup.STATE / 'receipts.sqlite3')) as db:
            receipts = backup.Receipts(db)
            identity = f'platform/base/{self.stamp}'
            item = receipts.get(identity)
            self.assertIsNotNone(item)
            receipts.record(item._replace(cipher='a' * 64))
            try:
                def verify(scratch, receipts, status):
                    status.update(self.result())
                    restore.drill(scratch, receipts, status)

                self.assertEqual(backup.run_job('restore-test', verify), 1)
            finally:
                receipts.record(item)
        evidence = json.loads((backup.STATE / 'restore-test.json').read_text())
        self.assertIn('receipt or plaintext checksum mismatch', evidence['cluster_errors']['platform'])
        self.assertEqual(set(evidence['clusters']), {'game'})
        game = evidence['clusters']['game']
        self.assertEqual(game['row_counts'], {'admin_read.characters': 1})
        self.assertGreater(game['remote_wal_objects'], 0)

    def test_missing_wal_cannot_pass_target_and_scratch_is_cleaned(self):
        volumes = set(docker('volume', 'ls', '-q').splitlines())
        group = restore.newest_base('platform', self.roots['platform'], self.target, {1: (0, None)})
        with backup.staged(group, self.root, backup.fingerprint(group)) as copy:
            (copy.directory / 'wal').mkdir()
            with self.assertRaisesRegex(backup.BackupError, 'PITR to target failed'):
                restore.recover('platform', copy.directory, self.target, 1)
        self.assertEqual(set(docker('volume', 'ls', '-q').splitlines()), volumes)


class RollbackRestoreTest(PostgresFixture, unittest.TestCase):
    postgres_options = ('-c', 'archive_mode=on', '-c', 'listen_addresses=')

    def setUp(self):
        self.enterContext(patch.dict(os.environ, {'OTERYN_TEST_POSTGRES_IMAGE': backup.IMAGE}))
        super().setUp()

    def spool_base(self, root, stamp):
        docker('exec', self.container, 'install', '-d', '-o', 'postgres', '/physical')
        docker('exec', '--user', 'postgres', self.container, 'pg_basebackup',
               '-D', '/physical', '-Ft', '-z', '-X', 'stream', '-c', 'fast',
               '--manifest-checksums=SHA256')
        directory = root / 'base' / stamp
        directory.mkdir(parents=True)
        docker('cp', self.container + ':/physical/.', str(directory))
        docker('exec', self.container, 'rm', '-rf', '/physical')
        sums(directory, 'SHA256SUMS', backup.PHYSICAL)
        (directory / 'backup.info').write_text(f'end_epoch={int(time.time())}\n')

    def configure_spool(self):
        root = self.path.parent
        config, bin_dir = fake_tools(root)
        self.enterContext(patch.object(backup, 'CONFIG', config))
        self.enterContext(patch.object(backup, 'STATE', root / 'state'))
        self.enterContext(patch.object(backup, 'CLUSTERS', ('platform',)))
        self.enterContext(patch.object(backup, 'cluster_spool', return_value=root))
        self.enterContext(patch.dict(os.environ, {'PATH': f'{bin_dir}:{os.environ["PATH"]}'}))
        docker('cp', str(HERE / 'game-postgres/archive-wal.sh'), self.container + ':/archive-wal.sh')
        docker('exec', self.container, 'chmod', '644', '/archive-wal.sh')
        docker('exec', self.container, 'install', '-d', '-o', 'postgres', '-m', '700',
               '/var/lib/oteryn-postgres-backup/wal')
        self.sql("ALTER SYSTEM SET archive_command = '/bin/bash /archive-wal.sh ''%p'' ''%f'''")
        self.sql('SELECT pg_reload_conf()')
        self.sql('CREATE ROLE oteryn_portal LOGIN')
        self.sql('CREATE DATABASE portal')
        sql(self.container, 'portal', 'CREATE TABLE accounts (id int);'
            ' CREATE TABLE account_characters (id int);'
            ' CREATE TABLE _sqlx_migrations (version bigint, success bool);'
            ' GRANT SELECT ON ALL TABLES IN SCHEMA public TO oteryn_portal;'
            ' INSERT INTO _sqlx_migrations VALUES (1, true)')

        return root, bin_dir

    def copy_archive(self, root, timeline):
        wal = self.sql('SELECT pg_walfile_name(pg_switch_wal())')
        self.assertEqual(wal[:8], timeline)
        self.database.wait_archived(self.run_command, f'{timeline}.history', wal)
        (root / 'wal').mkdir(exist_ok=True)
        docker('cp', self.container + ':/var/lib/oteryn-postgres-backup/wal/.', str(root / 'wal'))
        return root / 'wal' / f'{timeline}.history.gz'

    def insert_around_target(self):
        sql(self.container, 'portal', 'INSERT INTO accounts VALUES (1);'
            ' INSERT INTO _sqlx_migrations VALUES (2, true)')
        target = dt.datetime.fromisoformat(self.sql('SELECT clock_timestamp()'))
        sql(self.container, 'portal', 'INSERT INTO accounts VALUES (2);'
            ' INSERT INTO _sqlx_migrations VALUES (3, true)')
        return target

    def run_drill_at(self, target, expected=0):
        def verify(scratch, receipts, status):
            status['started_at'] = (target + dt.timedelta(minutes=10)).isoformat()
            restore.drill(scratch, receipts, status)

        status = backup.STATE / 'restore-test.json'
        self.assertEqual(backup.run_job('restore-test', verify), expected, status.read_text())
        return json.loads(status.read_text())

    def test_drill_skips_base_on_abandoned_timeline_after_deploy_rollback(self):
        root, _ = self.configure_spool()
        # Give the two completed backups distinct names even on a fast host.
        now = dt.datetime.now(backup.UTC)
        predecessor = (now - dt.timedelta(seconds=1)).strftime(backup.FORMAT)
        candidate = now.strftime(backup.FORMAT)
        self.spool_base(root, predecessor)
        self.database.backup(self.path, os.replace)
        sql(self.container, 'portal', 'INSERT INTO accounts VALUES (100), (101);'
            ' INSERT INTO _sqlx_migrations VALUES (99, true)')
        self.spool_base(root, candidate)

        self.database.restore(self.path, self.run_command, self.inspect)
        target = self.insert_around_target()
        history = self.copy_archive(root, '00000002')
        fixture_group(root, 'platform', 'dump', predecessor)
        self.assertEqual(backup.run_job('offsite-backup', backup.sync), 0)
        restored = self.run_drill_at(target)['clusters']['platform']
        self.assertEqual(restored['base'], predecessor)
        self.assertEqual(restored['row_counts']['public.accounts'], 1)
        self.assertEqual(restored['latest_migration'], 2)

        history.write_bytes(history.read_bytes() + b'corruption')
        sums(history.parent, history.name + '.sha256', (history.name,))
        self.assertEqual(self.run_drill_at(target, expected=1)['error'],
                         'R2 receipt or plaintext checksum mismatch for platform/wal/00000002.history.gz')

    def test_drill_uses_verified_streamed_history_after_local_archive_pruning(self):
        root, bin_dir = self.configure_spool()
        self.database.backup(self.path, os.replace)
        self.database.restore(self.path, self.run_command, self.inspect)
        stamp = dt.datetime.now(backup.UTC).strftime(backup.FORMAT)
        self.spool_base(root, stamp)
        base = root / 'base' / stamp
        with tarfile.open(base / 'pg_wal.tar.gz') as stream:
            self.assertIn('00000002.history', stream.getnames())
        target = self.insert_around_target()
        history = self.copy_archive(root, '00000002')
        fixture_group(root, 'platform', 'dump', stamp)
        self.assertEqual(backup.run_job('offsite-backup', backup.sync), 0)
        self.assertTrue(list((bin_dir / 'bucket' / 'platform' / 'wal' / history.name).rglob('*.age')))
        history.unlink()
        history.with_name(history.name + '.sha256').unlink()
        restored = self.run_drill_at(target)['clusters']['platform']
        self.assertEqual(restored['base'], stamp)
        self.assertEqual(restored['row_counts']['public.accounts'], 1)
        self.assertEqual(restored['latest_migration'], 2)

        wal_tar = base / 'pg_wal.tar.gz'
        with wal_tar.open('ab') as stream:
            stream.write(b'corrupt streamed WAL')
        sums(base, 'SHA256SUMS', backup.PHYSICAL)
        self.assertIn('receipt or plaintext checksum mismatch', self.run_drill_at(target, expected=1)['error'])

    def test_failed_deploy_preserves_its_exact_restore_point_for_offsite_pitr(self):
        root, bin_dir = self.configure_spool()
        release = actions_tests.LivePortalDeployment()
        portal, state = release.host(root)
        offsite = importlib.import_module('offsite-backup')
        abandoned = (dt.datetime.now(backup.UTC) - dt.timedelta(seconds=1)).strftime(backup.FORMAT)

        def partial_migration():
            sql(self.container, 'portal', 'INSERT INTO accounts VALUES (100), (101);'
                ' INSERT INTO _sqlx_migrations VALUES (99, true)')
            self.spool_base(root, abandoned)

        with patch.object(offsite, 'spool', return_value=root), \
                self.assertRaises(subprocess.CalledProcessError):
            release.deploy(portal, state, fail=['portal', 'migrate'], save_base=self.database.backup,
                           restore_base=lambda path: self.database.restore(path, self.run_command, self.inspect),
                           on_migration=partial_migration)
        self.assertEqual(json.loads((state / 'platform-pending.json').read_text())['phase'], 'rolled_back')
        self.assertEqual(sql(self.container, 'portal', 'SELECT count(*) FROM accounts'), '0')
        target = self.insert_around_target()
        self.copy_archive(root, '00000002')
        fixture_group(root, 'platform', 'dump', abandoned)
        self.assertEqual(backup.run_job('offsite-backup', backup.sync), 0)
        restored = self.run_drill_at(target)['clusters']['platform']
        self.assertNotEqual(restored['base'], abandoned)
        self.assertTrue(list((bin_dir / 'bucket' / 'platform' / 'base' / restored['base']).rglob('*.age')))
        self.assertEqual(restored['row_counts']['public.accounts'], 1)
        self.assertEqual(restored['latest_migration'], 2)
        self.assertEqual(backup.run_job('offsite-backup', backup.sync), 0)
        self.assertEqual(json.loads((backup.STATE / 'offsite-backup.json').read_text())['uploaded']['platform'], 0)


if __name__ == '__main__':
    unittest.main()
