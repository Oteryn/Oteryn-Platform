import hashlib
import importlib.util
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import stat
import subprocess
import tarfile
import tempfile
import time
import unittest
from unittest.mock import Mock, patch
import uuid

import maintenance

spec = importlib.util.spec_from_file_location('actions_deploy', Path(__file__).with_name('actions-deploy.py'))
deploy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(deploy)


class Window(unittest.TestCase):
    def test_timer_marker_opens_at_four_in_winter_and_summer_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            marker = Path(tmp) / 'window'
            with patch.object(maintenance, 'WINDOW', marker), patch.object(maintenance, 'datetime', wraps=datetime) as clock:
                for start in (datetime(2026, 11, 29, 3, tzinfo=timezone.utc),
                              datetime(2026, 7, 1, 2, tzinfo=timezone.utc)):
                    with self.subTest(start=start):
                        clock.now.return_value = start.astimezone(maintenance.WARSAW)
                        self.assertFalse(maintenance.window_open())
                        marker.touch()
                        os.utime(marker, (start.timestamp(), start.timestamp()))
                        self.assertTrue(maintenance.window_open())
                        clock.now.return_value = datetime.fromtimestamp(start.timestamp() - 1, maintenance.WARSAW)
                        self.assertFalse(maintenance.window_open())
                        clock.now.return_value = datetime.fromtimestamp(start.timestamp() + 300, maintenance.WARSAW)
                        self.assertFalse(maintenance.window_open())
                        clock.now.return_value = datetime.fromtimestamp(start.timestamp() + 86400, maintenance.WARSAW)
                        self.assertFalse(maintenance.window_open())
                        marker.unlink()


class EdgePreflight(unittest.TestCase):
    def test_refuses_missing_active_routes_and_checks_the_marker(self):
        route = {'match': [{'host': ['oteryn.com', 'www.oteryn.com', 'gateway.oteryn.com',
                                    'login.oteryn.com', 'api.oteryn.com']}],
                 'handle': [{'handler': 'subroute', 'routes': [
                     {'match': [{'file': {'try_files': ['/portal-maintenance']}}]}]}]}
        active = json.dumps({'apps': {'http': {'servers': {'srv0': {'routes': [route]}}}}})
        missing = json.dumps({'apps': {'http': {'servers': {'srv0': {'routes': []}}}}})
        run = Mock(side_effect=[active, missing])
        with self.assertRaisesRegex(ValueError, 'does not serve'):
            maintenance.edge_preflight(run)
        run = Mock(side_effect=[missing, missing])
        with self.assertRaisesRegex(ValueError, 'routes are missing'):
            maintenance.edge_preflight(run)
        run = Mock(side_effect=[active, active, None])
        maintenance.edge_preflight(run)
        self.assertEqual(run.call_args.args[-1][-1], '/config/portal-maintenance')

    def test_resume_preflight_requires_existing_maintenance_marker(self):
        route = {'match': [{'host': ['oteryn.com', 'www.oteryn.com', 'gateway.oteryn.com',
                                    'login.oteryn.com', 'api.oteryn.com']}],
                 'handle': [{'marker': 'portal-maintenance'}]}
        active = json.dumps({'apps': {'http': {'servers': {'srv0': {'routes': [route]}}}}})
        with tempfile.TemporaryDirectory() as temporary:
            marker = Path(temporary) / 'portal-maintenance'

            def run(args, *, output=False, timeout=15):
                if output:
                    return active
                script = args[-3].replace('/config', temporary)
                subprocess.run(['sh', '-ec', script, 'sh', args[-1]], check=True, timeout=timeout)

            with patch.object(maintenance, 'MARKER', str(marker)):
                with self.assertRaises(subprocess.CalledProcessError):
                    maintenance.edge_preflight(run, in_maintenance=True)
                marker.touch()
                maintenance.edge_preflight(run, in_maintenance=True)
                with self.assertRaises(subprocess.CalledProcessError):
                    maintenance.edge_preflight(run)



class PostgresFixture:
    """Rehearse against a disposable PostgreSQL 18.6 container with no network."""

    postgres_options = ()

    def setUp(self):
        self.container = 'oteryn-test-restore-' + uuid.uuid4().hex
        self.addCleanup(subprocess.run, ['docker', 'rm', '-f', '-v', self.container],
                        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=60)
        image = os.environ.get('OTERYN_TEST_POSTGRES_IMAGE', 'postgres:18.6-bookworm')
        self.run_command(['docker', 'run', '-d', '--network', 'none', '--name', self.container,
                          '-e', 'POSTGRES_PASSWORD=disposable-fixture', image, *self.postgres_options], timeout=180)
        self.database = maintenance.PostgresRestorePoint(self.inspect(self.container))
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            try:
                # The Docker entrypoint starts and stops a bootstrap server first.
                self.run_command(self.database.command('sh', '-ec', 'test "$(cat /proc/1/comm)" = postgres'))
                self.sql('SELECT 1')
                break
            except subprocess.CalledProcessError:
                time.sleep(0.2)
        else:
            self.fail('disposable PostgreSQL did not come up')
        self.run_command(['docker', 'exec', self.container, 'sh', '-ec', 'chown postgres "${PGDATA%/*}"'])
        self.database.preflight(self.run_command)
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.path = Path(temporary.name) / 'platform.base.tar'

    @staticmethod
    def run_command(args, *, output=False, timeout=60):
        result = subprocess.run(args, check=True, capture_output=True, text=True, timeout=timeout)
        if output:
            return result.stdout

    def inspect(self, name):
        return json.loads(self.run_command(['docker', 'inspect', name], output=True))[0]

    def sql(self, statement):
        return self.database.sql(self.run_command, statement)


class PhysicalPostgresRestore(PostgresFixture, unittest.TestCase):
    def test_snapshot_probe_detects_frozen_rows_even_after_choices_and_clears_on_restore(self):
        # Use the production snapshot SQL with a legacy conflicting edit in a
        # non-default schema. The restore connection uses its usual search path.
        prepare = (Path(__file__).resolve().parents[2]
                   / 'portal-rs/crates/db/src/prepare_display_name_cutover.sql').read_text()
        self.sql("""
            CREATE SCHEMA portal;
            CREATE TABLE portal.accounts (
                id uuid PRIMARY KEY, status text, display_name text, profile_display_name text
            );
            CREATE TABLE portal.audit_log (target text, actor uuid, action text, after jsonb);
            INSERT INTO portal.accounts VALUES (
                '00000000-0000-0000-0000-000000000001', 'active', 'Staff name', 'Owner name'
            );
            INSERT INTO portal.audit_log
                SELECT id::text, NULL, 'players.account.edited', '{"field":"display-name"}'
                FROM portal.accounts;
        """)
        self.database.backup(self.path, os.replace)
        with patch.object(deploy, 'run', self.run_command):
            self.assertFalse(deploy.display_name_snapshot(self.database))
            self.sql('BEGIN; SET LOCAL search_path = portal; ' + prepare + '\nCOMMIT;')
            self.assertEqual(self.sql('SELECT account_name, profile_name, choice '
                                      'FROM portal.account_display_name_reconciliation'),
                             'Staff name|Owner name|')
            with self.assertRaises(subprocess.CalledProcessError):
                self.sql("SET search_path = portal; UPDATE accounts SET display_name = 'Late edit'")
            self.assertTrue(deploy.display_name_snapshot(self.database))
            self.sql("UPDATE portal.account_display_name_reconciliation SET choice = 'profile'")
            self.assertTrue(deploy.display_name_snapshot(self.database))
            self.sql('ALTER TABLE portal.accounts DISABLE TRIGGER freeze_legacy_display_names')
            self.assertFalse(deploy.display_name_snapshot(self.database))
            self.sql('ALTER TABLE portal.accounts ENABLE TRIGGER freeze_legacy_display_names')
            self.database.restore(self.path, self.run_command, self.inspect)
            self.assertFalse(deploy.display_name_snapshot(self.database))
            self.assertEqual(self.sql('SELECT display_name, profile_display_name FROM portal.accounts'),
                             'Staff name|Owner name')

    def test_restore_rewinds_committed_schema_and_candidate_writes(self):
        self.assertEqual(self.sql('SHOW server_version').split()[0], '18.6')
        self.sql("CREATE ROLE portal LOGIN; CREATE TABLE wallet (amount bigint NOT NULL); "
                 "GRANT SELECT ON wallet TO portal; INSERT INTO wallet VALUES (42)")
        self.database.backup(self.path, os.replace)
        self.assertEqual(stat.S_IMODE(self.path.stat().st_mode), 0o600)
        with tarfile.open(self.path) as archive:
            self.assertIn('./backup_manifest', archive.getnames())
            self.assertTrue(any(name.startswith('./pg_wal/0000') for name in archive.getnames()))
        self.sql('ALTER TABLE wallet ADD COLUMN migration_marker int DEFAULT 7')
        self.sql('UPDATE wallet SET amount = 99')
        with self.assertRaises(subprocess.CalledProcessError):
            self.sql('ALTER TABLE wallet DROP COLUMN missing')
        self.assertEqual(self.sql('SELECT amount, migration_marker FROM wallet'), '99|7')
        self.database.restore(self.path, self.run_command, self.inspect)
        self.assertEqual(self.sql("SET ROLE portal; SELECT amount FROM wallet"), 'SET\n42')
        self.assertEqual(self.sql("SELECT count(*) FROM information_schema.columns "
                                  "WHERE table_name = 'wallet' AND column_name = 'migration_marker'"), '0')
        self.assertEqual(self.sql('SELECT NOT pg_is_in_recovery()'), 't')

    def test_corrupt_backup_cannot_replace_pgdata(self):
        self.sql('CREATE TABLE marker (cut text); INSERT INTO marker VALUES (\'predecessor\')')
        self.database.backup(self.path, os.replace)
        self.sql("INSERT INTO marker VALUES ('candidate')")
        # Corrupt a byte in a manifest-verified relation and preserve valid tar framing.
        filenode = self.sql("SELECT pg_relation_filenode('marker')")
        with tarfile.open(self.path) as archive:
            relation, = [info for info in archive.getmembers()
                         if info.name.endswith('/' + filenode)
                         and info.name.startswith('./base/')]
        with self.path.open('r+b') as archive:
            archive.seek(relation.offset_data)
            byte = archive.read(1)
            archive.seek(relation.offset_data)
            archive.write(bytes([byte[0] ^ 1]))
        with self.assertRaises(subprocess.CalledProcessError) as error:
            self.database.restore(self.path, self.run_command, self.inspect)
        self.assertIn('checksum mismatch', error.exception.stderr)
        self.assertFalse(self.inspect(self.container)['State']['Running'])
        self.run_command(['docker', 'start', self.container])
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            try:
                self.assertEqual(self.sql('SELECT cut FROM marker ORDER BY cut'), 'candidate\npredecessor')
                break
            except subprocess.CalledProcessError:
                time.sleep(0.2)
        else:
            self.fail('preserved PostgreSQL did not come up')

    def test_failed_or_interrupted_backup_leaves_no_final_archive_and_can_retry(self):
        for failure in ('pg_basebackup', 'pg_verifybackup'):
            with self.subTest(failure=failure):
                real_script = maintenance.BACKUP
                script = real_script.replace(failure, 'false')
                with patch.object(maintenance, 'BACKUP', script), self.assertRaises(subprocess.CalledProcessError):
                    self.database.backup(self.path, os.replace)
                self.assertEqual(list(self.path.parent.iterdir()), [])
                # A failed attempt must never call the file publication step.
                self.database.backup(self.path, os.replace)
                first = hashlib.sha256(self.path.read_bytes()).digest()
                self.sql('CHECKPOINT')
                with patch.object(maintenance, 'BACKUP', script), self.assertRaises(subprocess.CalledProcessError):
                    self.database.backup(self.path, os.replace)
                self.assertEqual(hashlib.sha256(self.path.read_bytes()).digest(), first)
                self.database.backup(self.path, os.replace)
                self.assertNotEqual(hashlib.sha256(self.path.read_bytes()).digest(), first)
                self.assertEqual(list(self.path.parent.iterdir()), [self.path])
                self.path.unlink()


class ArchivedPostgresRestore(PostgresFixture, unittest.TestCase):
    # Keep the immutable archive outside PGDATA but on the same retained volume.
    postgres_options = (
        '-c', 'archive_mode=on',
        '-c', 'archive_command=mkdir -p ../archive && test ! -e ../archive/blocked && '
        'if test -e "../archive/%f"; then cmp -s "%p" "../archive/%f"; '
        'else cp "%p" "../archive/%f.tmp" && mv "../archive/%f.tmp" "../archive/%f"; fi',
    )

    def wait_archived(self, name):
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            try:
                self.run_command(self.database.command(
                    'sh', '-ec', 'test -s "${PGDATA%/*}/archive/$1"', 'sh', name))
                return
            except subprocess.CalledProcessError:
                time.sleep(0.2)
        self.fail('missing archived file ' + name)

    def test_rollback_branches_at_backup_cut_and_archives_on_each_retry(self):
        self.database.preflight(self.run_command, require_archive=True)
        self.sql("CREATE TABLE marker (cut text); INSERT INTO marker VALUES ('predecessor')")
        self.database.backup(self.path, os.replace)
        self.sql("INSERT INTO marker VALUES ('candidate')")
        candidate_wal = self.sql('SELECT pg_walfile_name(pg_switch_wal())')
        self.wait_archived(candidate_wal)
        timeline = int(candidate_wal[:8], 16)

        for _ in range(2):
            self.database.restore(self.path, self.run_command, self.inspect)
            self.assertEqual(self.sql('TABLE marker'), 'predecessor')
            first_wal, history = self.sql(
                "SELECT last_archived_wal, left(last_archived_wal, 8) || '.history' FROM pg_stat_archiver"
            ).split('|')
            self.assertGreater(int(first_wal[:8], 16), timeline)
            self.run_command(self.database.command(
                'sh', '-ec', 'test -s "${PGDATA%/*}/archive/$1" && test -s "${PGDATA%/*}/archive/$2"',
                'sh', history, first_wal))
            self.sql("INSERT INTO marker VALUES ('after-rollback')")
            recovered_wal = self.sql('SELECT pg_walfile_name(pg_switch_wal())')
            self.assertGreater(int(recovered_wal[:8], 16), timeline)
            timeline = int(recovered_wal[:8], 16)
            self.wait_archived(f'{timeline:08X}.history')
            self.wait_archived(recovered_wal)

    def test_restore_refuses_ready_primary_when_new_wal_is_not_archived(self):
        self.database.preflight(self.run_command, require_archive=True)
        self.database.backup(self.path, os.replace)
        self.run_command(self.database.command(
            'sh', '-ec', 'mkdir -p "${PGDATA%/*}/archive" && touch "${PGDATA%/*}/archive/blocked"'))
        with patch.object(maintenance, 'ARCHIVE_TIMEOUT', 2), \
                self.assertRaisesRegex(ValueError, 'history and WAL did not archive'):
            self.database.restore(self.path, self.run_command, self.inspect)
        self.assertEqual(self.sql('SELECT NOT pg_is_in_recovery()'), 't')


if __name__ == '__main__':
    unittest.main()
