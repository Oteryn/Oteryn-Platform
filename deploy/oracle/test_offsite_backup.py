"""Spool and R2 tests using stand-in age and rclone executables."""
import contextlib
import datetime as dt
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import sqlite3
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
        sums(parent, 'SHA256SUMS', files)
        (parent / marker).write_text(f'end_epoch={int(backup.parse_stamp(stamp).timestamp())}\n')
    elif kind == 'base':
        (parent / 'physical').mkdir()
        for file in backup.PHYSICAL:
            (parent / 'physical' / file).write_bytes(b'backup data')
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

    def test_receipted_wal_missing_local_checksum_allows_later_wal(self):
        self.run_sync(0)
        wal_dir = self.roots['platform'] / 'wal'
        old = '000000010000000000000007.gz'
        new = '000000010000000000000008.gz'
        bucket = self.bin / 'bucket' / 'platform' / 'wal'
        old_object, = (bucket / old).rglob('*.tar.age')
        old_bytes = old_object.read_bytes()
        (wal_dir / (old + '.sha256')).unlink()
        (wal_dir / new).write_bytes(b'next archived WAL')
        sums(wal_dir, new + '.sha256', (new,))

        status = self.run_sync(0)
        self.assertEqual(status['missing_wal_checksums'], [f'platform/wal/{old}'])
        self.assertEqual(status['uploaded'], {'platform': 1, 'game': 0})
        self.assertEqual(list((bucket / old).rglob('*.tar.age')), [old_object])
        self.assertEqual(old_object.read_bytes(), old_bytes)
        self.assertEqual(len(list((bucket / new).rglob('*.tar.age'))), 1)
        self.assertEqual(self.run_sync(0)['uploaded'], {'platform': 0, 'game': 0})

    def test_missing_wal_checksum_requires_a_receipt_even_if_object_exists(self):
        self.run_sync(0)
        name = '000000010000000000000007.gz'
        identity = f'platform/wal/{name}'
        (self.roots['platform'] / 'wal' / (name + '.sha256')).unlink()
        with contextlib.closing(sqlite3.connect(self.state / 'receipts.sqlite3')) as db, db:
            db.execute('DELETE FROM receipts WHERE identity = ?', (identity,))

        status = self.run_sync(1)
        self.assertEqual(status['missing_wal_checksums'], [identity])
        self.assertIn('no R2 receipt', status['error'])
        self.assertEqual(status['uploaded'], {'platform': 0, 'game': 0})

    def test_missing_wal_checksum_requires_intact_receipted_ciphertext(self):
        self.run_sync(0)
        name = '000000010000000000000007.gz'
        (self.roots['platform'] / 'wal' / (name + '.sha256')).unlink()
        bucket = self.bin / 'bucket' / 'platform' / 'wal'
        old_object, = (bucket / name).rglob('*.tar.age')
        old_object.write_bytes(b'corrupt ciphertext')

        status = self.run_sync(1)
        self.assertIn('R2 ciphertext checksum mismatch', status['error'])
        self.assertEqual(status['uploaded'], {'platform': 0, 'game': 0})

    def test_spool_switch_cannot_reuse_receipt_for_different_wal_bytes(self):
        self.run_sync(0)
        replacement = self.root / 'replacement'
        shutil.copytree(self.roots['platform'], replacement)
        self.roots['platform'] = replacement
        wal = replacement / 'wal' / '000000010000000000000007.gz'
        original_stat = wal.stat()
        wal.write_bytes(b'different WAL from a replacement PostgreSQL system')
        os.utime(wal, ns=(original_stat.st_atime_ns, original_stat.st_mtime_ns))
        wal.with_name(wal.name + '.sha256').unlink()

        self.assertIn('published plaintext changed', self.run_sync(1)['error'])
        sums(wal.parent, wal.name + '.sha256', (wal.name,))
        self.assertIn('published plaintext changed', self.run_sync(1)['error'])

    def test_damaged_checksum_manifests_use_legacy_receipts_and_allow_fresh_wal(self):
        self.run_sync(0)
        with contextlib.closing(sqlite3.connect(self.state / 'receipts.sqlite3')) as db, db:
            # Keep only the original four-column receipts, as on upgrade.
            db.execute('DROP TABLE IF EXISTS checksum_receipts')
        platform, game = self.roots.values()
        old = '000000010000000000000007.gz'
        new = '000000010000000000000008.gz'
        (platform / 'wal' / (old + '.sha256')).write_bytes(b'')
        (game / 'wal' / (old + '.sha256')).write_bytes(b'\xffmalformed')
        (platform / 'base' / self.stamp / 'SHA256SUMS').unlink()
        (platform / 'dump' / self.stamp / 'SHA256SUMS').write_text('malformed')
        bucket = self.bin / 'bucket'
        before = {path: path.read_bytes() for path in bucket.rglob('*.tar.age')}
        for root in platform, game:
            (root / 'wal' / new).write_bytes(b'next archived WAL')
            sums(root / 'wal', new + '.sha256', (new,))

        status = self.run_sync(0)
        self.assertEqual(status['uploaded'], {'platform': 1, 'game': 1})
        self.assertEqual(set(status['damaged_local_artifacts']), {
            f'platform/wal/{old}', f'game/wal/{old}',
            f'platform/base/{self.stamp}', f'platform/dump/{self.stamp}',
        })
        self.assertEqual({path: path.read_bytes() for path in before}, before)
        (game / 'wal' / (old + '.sha256')).write_text(f'{"0" * 64}  {old}\n')
        self.assertEqual(self.run_sync(0)['uploaded'], {'platform': 0, 'game': 0})
        (platform / 'dump' / self.stamp / 'oteryn_platform.dump').write_bytes(b'wrong dump')
        self.assertIn('published plaintext changed', self.run_sync(1)['error'])

    def test_receipt_keeps_valid_noncanonical_checksum_format_across_restart(self):
        wal_dir = self.roots['platform'] / 'wal'
        name = '000000010000000000000007.gz'
        sidecar = wal_dir / (name + '.sha256')
        sidecar.write_text(f'{backup.sha256(wal_dir / name)} *{name}')
        self.run_sync(0)
        sidecar.write_text('invalid')
        self.assertEqual(self.run_sync(0)['uploaded'], {'platform': 0, 'game': 0})

    def test_missing_local_types_use_only_verified_retained_remote_coverage(self):
        self.run_sync(0)
        platform, game = self.roots.values()
        (platform / 'dump' / self.stamp / 'dump.info').unlink()
        shutil.rmtree(game / 'daily')
        shutil.rmtree(game / 'wal')
        new = '000000010000000000000008.gz'
        (platform / 'wal' / new).write_bytes(b'next archived WAL')
        sums(platform / 'wal', new + '.sha256', (new,))

        status = self.run_sync(0)
        self.assertEqual(status['uploaded'], {'platform': 1, 'game': 0})
        self.assertEqual(set(status['missing_local_types']), {
            'platform/dump', 'game/wal', 'game/base', 'game/dump',
        })
        bucket = self.bin / 'bucket'
        self.assertEqual(len(list((bucket / 'platform' / 'wal' / new).rglob('*.tar.age'))), 1)
        saved, = (bucket / 'platform' / 'dump').rglob('*.tar.age')
        original = saved.read_bytes()
        saved.write_bytes(b'corrupt ciphertext')
        self.assertIn('R2 ciphertext checksum mismatch', self.run_sync(1)['error'])
        saved.write_bytes(original)
        with contextlib.closing(sqlite3.connect(self.state / 'receipts.sqlite3')) as db, db:
            db.execute('DELETE FROM receipts WHERE identity = ?', (f'platform/dump/{self.stamp}',))
        self.assertIn('no verified retained R2 coverage', self.run_sync(1)['error'])

    def test_missing_type_without_coverage_blocks_initial_seed(self):
        shutil.rmtree(self.roots['platform'] / 'dump')
        self.assertIn('no completed platform dump backups found', self.run_sync(1)['error'])
        self.assertFalse(list((self.bin / 'bucket').rglob('*.tar.age')))

    def test_expired_remote_dump_does_not_count_as_coverage(self):
        dump = self.roots['platform'] / 'dump'
        shutil.rmtree(dump / self.stamp)
        old = (dt.datetime.now(backup.UTC) - dt.timedelta(days=34)).strftime(backup.FORMAT)
        fixture_group(self.roots['platform'], 'platform', 'dump', old)
        self.run_sync(0)
        shutil.rmtree(dump)
        retention = backup.retention
        with patch.object(backup, 'retention', side_effect=lambda objects, now: retention(
                objects, now + dt.timedelta(days=2))):
            self.assertIn('no completed platform dump backups found', self.run_sync(1)['error'])
        self.assertEqual(len(list((self.bin / 'bucket' / 'platform' / 'dump').rglob('*.tar.age'))), 1)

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
        deleted = {item.identity for item in backup.retention(inventory, now)}
        self.assertEqual(deleted, {expired_base, old_month, expired_dump, expired_wal})
        self.assertEqual(set(inventory) - deleted,
                         {recent, cutoff, anchor, monthly, bridge, history, other_anchor, other_bridge})


if __name__ == '__main__':
    unittest.main()
