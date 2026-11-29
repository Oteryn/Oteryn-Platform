import hashlib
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


class PhysicalPostgresRestore(unittest.TestCase):
    """Rehearse against a disposable PostgreSQL 18.6 container with no network."""

    def setUp(self):
        self.container = 'oteryn-test-restore-' + uuid.uuid4().hex
        self.addCleanup(subprocess.run, ['docker', 'rm', '-f', '-v', self.container],
                        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=60)
        image = os.environ.get('OTERYN_TEST_POSTGRES_IMAGE', 'postgres:18.6-bookworm')
        self.run_command(['docker', 'run', '-d', '--network', 'none', '--name', self.container,
                          '-e', 'POSTGRES_PASSWORD=disposable-fixture', image], timeout=180)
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


if __name__ == '__main__':
    unittest.main()
