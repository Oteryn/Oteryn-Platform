"""Exercise the Game PostgreSQL archive command against a disposable spool."""
import gzip
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

HERE = Path(__file__).resolve().parent / 'game-postgres'
ARCHIVE_COMMAND = next(line.split("'")[1] for line in
                       (HERE / 'postgresql.conf').read_text().splitlines()
                       if line.startswith('archive_command = '))


class ArchiveWalTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.name = '000000010000000000000007'
        self.source = self.root / self.name
        self.source.write_bytes(b'WAL retained in pg_wal')
        wal = self.root / 'wal'
        wal.mkdir()
        self.target = wal / (self.name + '.gz')
        self.sidecar = wal / (self.target.name + '.sha256')
        shutil.copyfile(HERE / 'archive-wal.sh', self.root / 'archive-wal.sh')

    def archive(self, *, min_free_mb='0', name=None):
        command = (ARCHIVE_COMMAND.replace('/bootstrap/postgres-backup', '.')
                   .replace('/var/lib/oteryn-postgres-backup', '.')
                   .replace('%p', self.source.name).replace('%f', name or self.name))
        return subprocess.run(['/bin/sh', '-c', command], cwd=self.root, capture_output=True,
                              env={**os.environ, 'OTERYN_BACKUP_SPOOL': str(self.root),
                                   'OTERYN_ARCHIVE_MIN_FREE_MB': min_free_mb}, timeout=10)

    def test_retry_repairs_lost_or_bad_checksum_without_replacing_archived_wal(self):
        self.assertEqual(self.archive().returncode, 0)
        archived = self.target.read_bytes()
        checksum = self.sidecar.read_bytes()
        self.assertEqual(gzip.decompress(archived), self.source.read_bytes())
        self.assertEqual(checksum, f'{hashlib.sha256(archived).hexdigest()}  {self.target.name}\n'.encode())
        for damaged in (None, b'', checksum.replace(self.target.name.encode(), b'wrong-name')):
            with self.subTest(damaged=damaged):
                if damaged is None:
                    self.sidecar.unlink()
                else:
                    self.sidecar.write_bytes(damaged)
                retry = self.archive(min_free_mb='9999999')
                self.assertEqual(retry.returncode, 0, retry.stderr)
                self.assertEqual(self.target.read_bytes(), archived)
                self.assertEqual(self.sidecar.read_bytes(), checksum)

    def test_retry_refuses_conflicting_wal_and_unsafe_checksum_path(self):
        self.assertEqual(self.archive().returncode, 0)
        archived = self.target.read_bytes()
        self.sidecar.unlink()
        self.source.write_bytes(b'WAL from a different system')
        self.assertNotEqual(self.archive().returncode, 0)
        self.assertFalse(self.sidecar.exists())
        self.assertEqual(self.target.read_bytes(), archived)
        self.source.write_bytes(gzip.decompress(archived))
        self.sidecar.mkdir()
        self.assertNotEqual(self.archive().returncode, 0)
        self.assertEqual(list(self.sidecar.iterdir()), [])
        self.assertNotEqual(self.archive(name='../unexpected').returncode, 0)
