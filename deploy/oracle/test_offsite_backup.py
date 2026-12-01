"""Spool and R2 tests using stand-in age and rclone executables."""
import contextlib
import datetime as dt
import gzip
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('offsite_backup', HERE / 'offsite-backup.py')
backup = importlib.util.module_from_spec(spec)
spec.loader.exec_module(backup)

SYNTHETIC_A = 'synthetic-access-key'
SYNTHETIC_B = 'synthetic-secret-key'
ENDPOINT = 'https://synthetic-r2.invalid'

RCLONE = r'''
import json
from pathlib import Path
import shutil
import sys

home = Path(__file__).parent
root = home / 'bucket'
root.mkdir(exist_ok=True)
assert sys.argv[1] == '--config'
cfg = Path(sys.argv[2])
assert cfg.stat().st_mode & 0o777 == 0o600
config = cfg.read_text()
assert 'provider = Cloudflare' in config
assert 'access_key_id = synthetic-access-key' in config
assert 'secret_access_key = synthetic-secret-key' in config
assert 'endpoint = https://synthetic-r2.invalid' in config
with (home / 'argv').open('a') as log:
    print(json.dumps(sys.argv), file=log)
args = sys.argv[3:]
remote = root / args[-1].split('/oteryn-pg-v1', 1)[1].lstrip('/')
if (home / 'fail').exists():
    print(config, file=sys.stderr)
    sys.exit(1)
if args[0] == 'lsjson':
    print(json.dumps([{'Path': str(p.relative_to(root))} for p in root.rglob('*') if p.is_file()]))
elif args[0] == 'copyto':
    assert '--immutable' in args
    assert not remote.exists()
    remote.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(args[-2], remote)
    lost_reply = home / 'lost-base-put-reply'
    if lost_reply.exists() and '/base/' in args[-1]:
        lost_reply.unlink()
        sys.exit(1)
elif args[0] == 'cat':
    sys.stdout.buffer.write(remote.read_bytes())
elif args[0] == 'deletefile':
    remote.unlink()
else:
    raise AssertionError(args[0])
'''

AGE = r'''
from pathlib import Path
import sys

assert sys.argv[1] == '-R' and Path(sys.argv[2]).name == 'age-recipient'
sys.stdout.buffer.write(b'fake-age\n' + Path(sys.argv[3]).read_bytes())
'''


def fake_tools(root):
    config = root / 'config'
    config.mkdir(mode=0o700)
    for name, value in {
        'access-key-id': SYNTHETIC_A, 'secret-access-key': SYNTHETIC_B, 'endpoint': ENDPOINT,
        'bucket': 'oteryn-backups', 'age-recipient': 'age1' + 'q' * 58,
    }.items():
        file = config / name
        file.write_text(value + '\n')
        file.chmod(0o600)
    bindir = root / 'bin'
    bindir.mkdir()
    for name, script in [('rclone', RCLONE), ('age', AGE)]:
        file = bindir / name
        file.write_text('#!/usr/bin/env python3\n' + script)
        file.chmod(0o700)
    return config, bindir


def sums(directory, destination, names):
    (directory / destination).write_text(''.join(
        f'{backup.sha256(directory / name)}  {name}\n' for name in names))


def write_ranges(directory, *ranges):
    (directory / 'backup_manifest').write_text(json.dumps({'WAL-Ranges': [
        {'Timeline': timeline, 'Start-LSN': start, 'End-LSN': end} for timeline, start, end in ranges
    ]}))


def fixture_group(root, cluster, kind, stamp):
    if kind == 'wal':
        parent = root / 'wal'
        parent.mkdir(exist_ok=True)
        name = '000000010000000000000007.gz'
        (parent / name).write_bytes(b'archived wal')
        sums(parent, name + '.sha256', (name,))
        return parent / name
    parent = root / ('daily' if cluster == 'game' else kind) / stamp
    parent.mkdir(parents=True, exist_ok=True)
    if cluster == 'platform':
        marker = 'backup.info' if kind == 'base' else 'dump.info'
        files = backup.PHYSICAL if kind == 'base' else ('oteryn_platform.dump', 'oteryn_platform.toc')
        for file in files:
            (parent / file).write_bytes(b'backup data')
        if kind == 'base':
            write_ranges(parent, (1, '0/1000000', '0/2000000'))
        sums(parent, 'SHA256SUMS', files)
        (parent / marker).write_text(f'end_epoch={int(backup.parse_stamp(stamp).timestamp())}\n')
    elif kind == 'base':
        (parent / 'physical').mkdir()
        for file in backup.PHYSICAL:
            (parent / 'physical' / file).write_bytes(b'backup data')
        write_ranges(parent / 'physical', (1, '0/1000000', '0/2000000'))
    else:
        (parent / 'game.dump').write_bytes(b'dump data')
    return parent


class OffsiteBackup(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        config, self.bin = fake_tools(self.root)
        self.state = self.root / 'state'
        self.enterContext(patch.object(backup, 'CONFIG', config))
        self.enterContext(patch.object(backup, 'STATE', self.state))
        self.enterContext(patch.dict(os.environ, {'PATH': f'{self.bin}:{os.environ["PATH"]}'}))
        self.validator = self.enterContext(patch.object(backup, 'game_validate'))
        self.roots = {cluster: self.root / cluster for cluster in backup.CLUSTERS}
        self.enterContext(patch.object(backup, 'spools', return_value=self.roots))
        self.stamp = dt.datetime.now(backup.UTC).strftime(backup.FORMAT)
        for cluster, root in self.roots.items():
            root.mkdir()
            for kind in ('wal', 'base', 'dump'):
                fixture_group(root, cluster, kind, self.stamp)

    def run_sync(self, code):
        with contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(io.StringIO()) as err:
            self.assertEqual(backup.run_job('offsite-backup', backup.sync), code, err.getvalue())
        raw = (self.state / 'offsite-backup.json').read_text()
        log = out.getvalue() + err.getvalue() + raw + (self.bin / 'argv').read_text()
        for value in (SYNTHETIC_B, SYNTHETIC_A, ENDPOINT):
            self.assertNotIn(value, log)
        self.assertEqual(json.loads(raw)['ok'], code == 0)
        return json.loads(raw)

    def test_sync_both_spools_idempotently_and_skip_partial_files(self):
        platform, game = self.roots.values()
        (platform / 'wal' / '.000000010000000000000008.gz.tmp.42').touch()
        (platform / 'wal' / '000000010000000000000008.gz.sha256').touch()
        (platform / 'base' / f'.{self.stamp}.partial').mkdir()
        (platform / 'base' / '20200101T000000Z').mkdir()
        (game / 'daily' / '20200101T000000Z' / 'physical.partial').mkdir(parents=True)
        (game / 'daily' / '20200101T000000Z' / 'game.dump.partial').touch()
        self.assertEqual(self.run_sync(0)['uploaded'], {'platform': 3, 'game': 3})
        objects = list((self.bin / 'bucket').rglob('*.tar.age'))
        self.assertEqual(len(objects), 6)
        self.assertTrue(all(path.read_bytes().startswith(b'fake-age\n') for path in objects))
        self.assertEqual(self.run_sync(0)['uploaded'], {'platform': 0, 'game': 0})
        self.assertEqual(self.validator.call_count, 2)

    def test_restart_recovers_receipt_metadata_after_lost_base_upload_reply(self):
        (self.bin / 'lost-base-put-reply').touch()
        self.assertIn('R2 upload platform/base/', self.run_sync(1)['error'])
        bucket = self.bin / 'bucket' / 'platform'
        base, = (bucket / 'base').rglob('*.age')
        with contextlib.closing(sqlite3.connect(self.state / 'receipts.sqlite3')) as db:
            self.assertIsNotNone(db.execute(
                "SELECT name FROM sqlite_master WHERE name = 'recovery_metadata'").fetchone())
            row, = db.execute('SELECT data FROM recovery_metadata WHERE identity = ?',
                              (f'platform/base/{self.stamp}',)).fetchone()
            self.assertEqual(json.loads(row), [[1, 0x1000000, 0x2000000]])
        self.assertEqual(self.run_sync(0)['uploaded'], {'platform': 1, 'game': 3})
        self.assertEqual(list((bucket / 'base').rglob('*.age')), [base])

    def test_refuses_corrupt_wal_and_incomplete_platform_manifest(self):
        root = self.roots['platform']
        wal = root / 'wal' / '000000010000000000000007.gz'
        wal.write_bytes(b'corrupt WAL')
        self.assertIn('checksum mismatch', self.run_sync(1)['error'])
        self.assertFalse(list((self.bin / 'bucket').rglob('*.tar.age')))
        sums(wal.parent, wal.name + '.sha256', (wal.name,))
        (root / 'base' / self.stamp / 'SHA256SUMS').write_text('a' * 64 + '  base.tar.gz\n')
        self.assertIn('incomplete checksum manifest', self.run_sync(1)['error'])
        self.assertFalse(list((self.bin / 'bucket' / 'platform' / 'base').rglob('*.tar.age')))

    def test_rclone_failure_does_not_expose_credentials(self):
        (self.bin / 'fail').touch()
        self.assertEqual(self.run_sync(1)['error'], 'R2 inventory failed')

    def test_retention_deletes_only_receipted_expired_objects_and_leaves_foreign_file(self):
        self.run_sync(0)
        old = '20000101T000000Z'
        item = backup.RemoteObject(f'game/dump/{old}', old, 'a' * 64, 'b' * 64)
        directory = self.bin / 'bucket'
        uploaded = directory / item.key
        uploaded.parent.mkdir(parents=True)
        uploaded.touch()
        foreign = directory / 'independent-archive'
        foreign.touch()
        self.assertIn('receipt', self.run_sync(1)['error'])
        self.assertTrue(uploaded.exists())
        with contextlib.closing(sqlite3.connect(self.state / 'receipts.sqlite3')) as db:
            backup.Receipts(db).record(item)
        fixture_group(self.roots['game'], 'game', 'dump', old)
        status = self.run_sync(0)
        self.assertEqual(status['deleted'], 1)
        self.assertEqual(status['uploaded'], {'platform': 0, 'game': 0})
        self.assertFalse(uploaded.exists())
        self.assertTrue(foreign.exists())

    def test_sync_retains_compatible_remote_only_bridge_and_wal_after_rollback(self):
        root = self.roots['platform']
        now = backup.parse_stamp(self.stamp)
        cutoff = now - dt.timedelta(days=35)
        # Keep both older bases in the same month regardless of today's date.
        start = cutoff.replace(day=1) - dt.timedelta(days=1)
        predecessor = (start - dt.timedelta(days=4)).strftime(backup.FORMAT)
        abandoned = (start - dt.timedelta(days=2)).strftime(backup.FORMAT)
        good = fixture_group(root, 'platform', 'base', predecessor)
        bad = fixture_group(root, 'platform', 'base', abandoned)
        write_ranges(bad, (1, '0/2000000', '0/4000000'))
        sums(bad, 'SHA256SUMS', backup.PHYSICAL)
        write_ranges(root / 'base' / self.stamp, (2, '0/3000000', '0/6000000'))
        sums(root / 'base' / self.stamp, 'SHA256SUMS', backup.PHYSICAL)

        def wal(name, when, payload):
            file = root / 'wal' / name
            file.write_bytes(payload)
            sums(file.parent, name + '.sha256', (name,))
            os.utime(file, (when.timestamp(), when.timestamp()))
            return file

        bridge = wal('000000010000000000000002.gz', start - dt.timedelta(days=3), b'bridge')
        obsolete = wal('000000010000000000000001.gz', start - dt.timedelta(days=5), b'obsolete')
        history = wal('00000002.history.gz', start, gzip.compress(b'1\t0/3000000\trollback\n'))

        # Seed the full remote inventory before either base passes the cutoff.
        class SeedClock(dt.datetime):
            @classmethod
            def now(cls, tz):
                return (start + dt.timedelta(days=15)).astimezone(tz)

        with patch.object(backup.dt, 'datetime', SeedClock):
            self.assertEqual(self.run_sync(0)['uploaded']['platform'], 8)
        for path in (good, bad):
            shutil.rmtree(path)
        for path in (history, bridge):
            path.unlink()
            path.with_name(path.name + '.sha256').unlink()
        bucket = self.bin / 'bucket' / 'platform'
        for _ in range(2):
            self.run_sync(0)
            self.assertTrue(list((bucket / 'base' / predecessor).rglob('*.age')))
            self.assertTrue(list((bucket / 'wal' / bridge.name).rglob('*.age')))
            self.assertFalse(list((bucket / 'wal' / obsolete.name).rglob('*.age')))

    def test_legacy_remote_only_receipts_preserve_bridge_until_metadata_can_be_backfilled(self):
        root = self.roots['platform']
        now = backup.parse_stamp(self.stamp)
        end_of_month = (now - dt.timedelta(days=35)).replace(day=1) - dt.timedelta(days=1)
        old = (end_of_month - dt.timedelta(days=5)).strftime(backup.FORMAT)
        newer = (end_of_month - dt.timedelta(days=2)).strftime(backup.FORMAT)
        base = fixture_group(root, 'platform', 'base', old)
        abandoned = fixture_group(root, 'platform', 'base', newer)
        write_ranges(abandoned, (1, '0/2000000', '0/4000000'))
        sums(abandoned, 'SHA256SUMS', backup.PHYSICAL)
        history = root / 'wal' / '00000002.history.gz'
        history.write_bytes(gzip.compress(b'1\t0/3000000\trollback\n'))
        sums(history.parent, history.name + '.sha256', (history.name,))

        class SeedClock(dt.datetime):
            @classmethod
            def now(cls, tz):
                return end_of_month.astimezone(tz)

        with patch.object(backup.dt, 'datetime', SeedClock):
            self.run_sync(0)
        bucket = self.bin / 'bucket' / 'platform'
        item, = (bucket / 'base' / old).rglob('*.age')
        # Recreate a receipt database as written before the metadata table existed.
        with sqlite3.connect(self.state / 'receipts.sqlite3') as db:
            db.execute('DROP TABLE IF EXISTS recovery_metadata')
        saved = base.with_name('.saved')
        base.rename(saved)
        self.run_sync(0)
        self.assertTrue(item.exists())
        saved.rename(base)
        self.assertEqual(self.run_sync(0)['uploaded']['platform'], 0)
        with contextlib.closing(sqlite3.connect(self.state / 'receipts.sqlite3')) as db:
            receipts = backup.Receipts(db)
            self.assertIsNotNone(receipts.metadata(receipts.get(f'platform/base/{old}')))
            self.assertIsNotNone(receipts.metadata(receipts.get('platform/wal/00000002.history.gz')))


class OperatorRecovery(unittest.TestCase):
    def test_runbook_check_base_rejects_abandoned_ranges_and_accepts_older_base(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            history = root / '00000003.history'
            history.write_text('1\t0/3000000\trollback\n')
            command = ['python3', str(HERE / 'offsite-backup.py'), 'check-base',
                       '--timeline', '3', '--history', str(history), str(root)]

            def check():
                return subprocess.run(command, capture_output=True, text=True, check=False)

            write_ranges(root, (1, '0/2000000', '0/4000000'))
            refused = check()
            self.assertEqual(refused.returncode, 1, refused.stderr)
            self.assertIn('incompatible', refused.stderr)
            write_ranges(root, (1, '0/1000000', '0/2000000'))
            accepted = check()
            self.assertEqual(accepted.returncode, 0, accepted.stderr)
            self.assertIn('is compatible', accepted.stdout)
            write_ranges(root, (1, '0/1000000', '0/2000000'), (2, '0/2000000', '0/2500000'))
            self.assertEqual(check().returncode, 1)
            write_ranges(root, (1, '0/1000000', 'missing'))
            self.assertEqual(check().returncode, 2)
            write_ranges(root, (1, '0/1000000', '0/2000000'))
            history.write_text('2\t0/3000000\tmissing root\n')
            self.assertEqual(check().returncode, 2)



class Retention(unittest.TestCase):
    def test_35_day_window_bridge_monthly_and_history_per_cluster(self):
        now = backup.parse_stamp('20261129T000000Z')
        inventory = {}

        def add(kind, stamp, name=None, cluster='platform'):
            name = name or stamp
            key = f'{cluster}/{kind}/{name}'
            inventory[key] = backup.RemoteObject(key, stamp, 'a' * 64, 'b' * 64)
            return key

        recent = add('base', '20261101T000000Z')
        cutoff = add('base', '20261025T000000Z')
        anchor = add('base', '20261023T000000Z')
        expired_base = add('base', '20261020T000000Z')
        monthly = add('base', '20251229T000000Z')
        old_month = add('base', '20251101T000000Z')
        expired_dump = add('dump', '20261023T000000Z')
        bridge = add('wal', '20261024T000000Z', '000000010000000000000002.gz')
        expired_wal = add('wal', '20261022T000000Z', '000000010000000000000001.gz')
        history = add('wal', '20251101T000000Z', '00000002.history.gz')
        other_anchor = add('base', '20261020T000000Z', cluster='game')
        other_bridge = add('wal', '20261021T000000Z', '000000010000000000000001.gz', 'game')
        def metadata(item):
            if item.identity == history:
                return {'1': (0, 0x3000000), '2': (0x3000000, None)}
            return [(1, 0x1000000, 0x2000000)] if '/base/' in item.identity else None

        deleted = {item.identity for item in backup.retention(inventory, now, metadata)}
        self.assertEqual(deleted, {expired_base, old_month, expired_dump, expired_wal})
        self.assertEqual(set(inventory) - deleted,
                         {recent, cutoff, anchor, monthly, bridge, history, other_anchor, other_bridge})


if __name__ == '__main__':
    unittest.main()
