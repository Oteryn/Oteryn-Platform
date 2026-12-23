"""Run focused Game certificate renewal and role tests against disposable PostgreSQL 18.6."""
from pathlib import Path
import ssl
import stat
import subprocess
import tempfile
import time
import unittest
from uuid import uuid4
from unittest.mock import patch

from test_game_supervisor import DB


class GameDatabaseCertificatePostgresTests(unittest.TestCase):
    def setUp(self):
        temporary = self.enterContext(tempfile.TemporaryDirectory())
        self.root = Path(temporary) / 'game-db'
        self.container = 'game-db-certificate-test-' + uuid4().hex
        self.cert = self.root / 'server/server.crt'
        self.key = self.root / 'server/server.key'
        self.ca = self.root / 'client/ca.crt'
        self.pending = self.root / 'postgres-tls-reload-pending'

        # Use a private fixture root and keep the fixture files owned by the
        # calling UID, which also runs PostgreSQL inside the container.
        uid, gid = DB.os.getuid(), DB.os.getgid()
        self.enterContext(patch.multiple(DB, ROOT=self.root, POSTGRES=self.container))
        if uid != 0:
            self.enterContext(patch.object(DB.os, 'geteuid', return_value=0))
            self.enterContext(patch.object(DB.os, 'chown'))
            self.enterContext(patch.object(DB.os, 'fchown'))
            real_lstat = Path.lstat

            def fixture_lstat(path):
                metadata = real_lstat(path)
                if path == self.root:
                    fields = list(metadata)
                    fields[stat.ST_UID] = 0
                    return DB.os.stat_result(fields)
                return metadata

            self.enterContext(patch.object(Path, 'lstat', fixture_lstat))
        self.addCleanup(DB.os.umask, DB.os.umask(0o077))
        with patch.object(DB, 'SERVER_DAYS', 1):
            DB.main()

        if uid != 0:
            # The arbitrary fixture UID need not have a passwd entry in the image.
            hba = self.root / 'config/pg_hba.conf'
            hba.write_text(hba.read_text().replace('local all postgres peer', 'local all postgres trust', 1))

        compose = (DB.SOURCE / 'game-db.compose.yml').read_text()
        image = next(line.split()[1] for line in compose.splitlines() if 'image: postgres:' in line)
        (self.root / 'data').mkdir(mode=0o700)
        self.addCleanup(
            subprocess.run, ['docker', 'rm', '-f', self.container], capture_output=True, timeout=30,
        )
        self.docker(
            'run', '-d', '--name', self.container, '--network', 'none', '--user', f'{uid}:{gid}',
            '-e', 'POSTGRES_PASSWORD_FILE=/run/secrets/postgres-password',
            '-e', 'PGDATA=/var/lib/postgresql/data',
            '-e', 'POSTGRES_INITDB_ARGS=--auth-local=peer --auth-host=scram-sha-256 --locale=C.UTF-8',
            '-v', f'{self.root}/data:/var/lib/postgresql/data',
            '-v', f'{self.root}/config:/etc/oteryn:ro',
            '-v', f'{self.root}/server:/run/oteryn-game-db-tls:ro',
            '-v', f'{self.root}/init:/docker-entrypoint-initdb.d:ro',
            '-v', f'{self.root}/secrets/postgres-password:/run/secrets/postgres-password:ro',
            image, 'postgres', '-c', 'config_file=/etc/oteryn/postgresql.conf', '-c', 'archive_mode=off',
        )
        self.wait_for_leaf(self.cert.read_bytes())

    def docker(self, *args, check=True):
        return subprocess.run(['docker', *args], check=check, capture_output=True, timeout=30)

    def served_leaf(self):
        result = self.docker(
            'exec', self.container, 'openssl', 's_client', '-starttls', 'postgres',
            '-connect', '127.0.0.1:5432', '-servername', 'game-postgres', check=False,
        )
        _, separator, tail = result.stdout.partition(b'-----BEGIN CERTIFICATE-----')
        if result.returncode == 0 and separator:
            body, end, _ = tail.partition(b'-----END CERTIFICATE-----')
            if end:
                return ssl.PEM_cert_to_DER_cert((separator + body + end).decode('ascii'))
        return None

    def wait_for_leaf(self, expected):
        expected_der = ssl.PEM_cert_to_DER_cert(expected.decode('ascii'))
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            if self.served_leaf() == expected_der:
                return
            time.sleep(0.2)
        self.fail(self.docker('logs', self.container).stderr.decode())

    def sql(self, statement):
        return self.docker('exec', '--user', 'postgres', self.container, 'psql', '-XqAt', '-v', 'ON_ERROR_STOP=1',
                           '-d', 'postgres', '-c', statement).stdout.decode().splitlines()

    def test_game_roles_are_complete_and_a_second_run_changes_nothing(self):
        names = ', '.join(f"'{role}'" for role in DB.GAME_GROUPS)
        statements = (
            'SELECT rolname, rolinherit, rolcanlogin, rolsuper, rolcreatedb, rolcreaterole, rolreplication,'
            f' rolbypassrls FROM pg_roles WHERE rolname IN ({names}) ORDER BY 1',
            'SELECT roleid::regrole, admin_option, inherit_option, set_option FROM pg_auth_members'
            f" WHERE member = 'oteryn_game_owner'::regrole AND roleid::regrole::text IN ({names})",
            "SELECT parname, has_parameter_privilege('oteryn_game_runtime_login', parname, 'SET'),"
            " has_parameter_privilege('oteryn_game_owner', parname, 'SET') FROM pg_parameter_acl ORDER BY 1",
            "SELECT count(*) FROM pg_hba_file_rules WHERE error IS NULL AND type = 'local'"
            " AND database = '{replication}' AND user_name = '{postgres}'",
        )

        def state():
            return [self.sql(statement) for statement in statements]

        initial = state()
        self.assertEqual(initial[0], [
            f'{role}|{"t" if inherit == "INHERIT" else "f"}|f|f|f|f|f|f' for role, inherit in sorted(DB.GAME_GROUPS.items())])
        self.assertEqual(sorted(initial[1]), [f'{role}|t|f|f' for role in sorted(DB.GAME_GROUPS)])
        self.assertEqual(initial[2], [f'{name}|t|f' for name in (
            'log_min_duration_statement', 'log_parameter_max_length', 'log_statement')])
        self.assertEqual(initial[3], ['1'])
        DB.main('ensure-roles')
        self.assertEqual(state(), initial)
        # A database from before these roles gets them.
        for role in DB.GAME_GROUPS:
            self.sql(f'DROP ROLE {role}')
        DB.main('ensure-roles')
        self.assertEqual(state(), initial)

    def test_renewal_retries_when_postgres_rejects_reloaded_key_permissions(self):
        old_leaf, key, ca = (path.read_bytes() for path in (self.cert, self.key, self.ca))
        self.key.chmod(0o644)
        with self.assertRaisesRegex(RuntimeError, 'published certificate'):
            DB.main('renew-server-certificate')
        self.assertTrue(self.pending.is_file())
        self.assertIn(b'has group or world access', self.docker('logs', self.container).stderr)
        self.assertEqual(self.served_leaf(), ssl.PEM_cert_to_DER_cert(old_leaf.decode('ascii')))
        renewed = self.cert.read_bytes()
        self.assertNotEqual(renewed, old_leaf)

        self.key.chmod(0o600)
        DB.main('renew-server-certificate')
        self.assertFalse(self.pending.exists())
        self.assertEqual(self.served_leaf(), ssl.PEM_cert_to_DER_cert(renewed.decode('ascii')))
        DB.main('renew-server-certificate')
        self.assertEqual(tuple(path.read_bytes() for path in (self.cert, self.key, self.ca)), (renewed, key, ca))

    def test_stopped_postgres_keeps_renewal_pending_until_start_serves_leaf(self):
        self.docker('stop', self.container)
        DB.main('renew-server-certificate')
        renewed = self.cert.read_bytes()
        self.assertTrue(self.pending.is_file())
        DB.main('renew-server-certificate')
        self.assertTrue(self.pending.is_file())
        self.assertEqual(self.cert.read_bytes(), renewed)

        self.docker('start', self.container)
        self.wait_for_leaf(renewed)
        DB.main('renew-server-certificate')
        self.assertFalse(self.pending.exists())
        self.assertEqual(self.cert.read_bytes(), renewed)

    def test_fresh_disk_leaf_without_marker_is_reconciled(self):
        old_leaf = self.served_leaf()
        with tempfile.TemporaryDirectory(dir=self.cert.parent) as work:
            staged = DB.issue_server_certificate(self.root / 'signer', self.key, Path(work))
            DB.publish_certificate(staged, self.cert, 0o644)
        renewed = self.cert.read_bytes()
        self.assertFalse(self.pending.exists())
        self.assertEqual(self.served_leaf(), old_leaf)

        DB.main('renew-server-certificate')
        self.assertEqual(self.served_leaf(), ssl.PEM_cert_to_DER_cert(renewed.decode('ascii')))
        self.assertFalse(self.pending.exists())
        self.assertEqual(self.cert.read_bytes(), renewed)

    def test_reload_refuses_wrong_hostname_even_when_leaf_matches_disk(self):
        with tempfile.TemporaryDirectory(dir=self.cert.parent) as work, \
             patch.object(DB, 'SERVER_NAME', 'wrong-host.test'):
            staged = DB.issue_server_certificate(self.root / 'signer', self.key, Path(work))
            DB.publish_certificate(staged, self.cert, 0o644)
        invalid_leaf = self.cert.read_bytes()

        with self.assertRaisesRegex(RuntimeError, 'published certificate'):
            DB.main('renew-server-certificate')
        self.wait_for_leaf(invalid_leaf)
        self.assertTrue(self.pending.is_file())


if __name__ == '__main__':
    unittest.main()
