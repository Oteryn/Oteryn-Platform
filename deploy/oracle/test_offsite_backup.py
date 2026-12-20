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
if cfg.name == 'platform-rclone.conf':
    assert config == '[drill]\ntype = local\n'
    assert sys.argv[-1].startswith('drill:external-copy/oteryn-pg-v1')
    root = home / 'external-copy'
    root.mkdir(exist_ok=True)
else:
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
failure = home / (args[0] + '-fail')
if failure.exists() and remote.relative_to(root).as_posix().startswith(failure.read_text()):
    sys.exit(1)
if args[0] == 'lsjson':
    override = home / 'inventory-json'
    print(override.read_text() if override.exists() else json.dumps([
        {'Path': str(p.relative_to(root))} for p in root.rglob('*') if p.is_file()]))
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

if sys.argv[1] == '--decrypt':
    assert sys.argv[2] == '-i' and Path(sys.argv[3]).name == 'drill.agekey'
    data = Path(sys.argv[4]).read_bytes()
    assert data.startswith(b'fake-age\n')
    sys.stdout.buffer.write(data.removeprefix(b'fake-age\n'))
else:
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


def platform_config(root, legacy_config):
    config = root / 'platform-config'
    config.mkdir(mode=0o700)
    transport = root / 'platform-rclone.conf'
    identity = root / 'drill.agekey'
    for file, value in {
        transport: '[drill]\ntype = local',
        identity: 'synthetic-drill-identity',
        config / 'destination': 'drill:external-copy',
        config / 'rclone-config-file': str(transport),
        config / 'recipient-file': str(legacy_config / 'age-recipient'),
        config / 'identity-file': str(identity),
    }.items():
        file.write_text(value + '\n')
        file.chmod(0o600)
    return config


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
        self.spool_lookup = self.enterContext(
            patch.object(backup, 'cluster_spool', side_effect=self.roots.__getitem__))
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

    def test_unreceipted_platform_wal_allows_game_uploads_and_retries(self):
        name = '000000010000000000000007.gz'
        identity = f'platform/wal/{name}'
        wal_dir = self.roots['platform'] / 'wal'
        checksum = name + '.sha256'
        (wal_dir / checksum).unlink()

        old = '20000101T000000Z'
        item = backup.RemoteObject(f'platform/dump/{old}', old, 'a' * 64, 'b' * 64)
        bucket = self.bin / 'bucket'
        expired = bucket / item.key
        expired.parent.mkdir(parents=True)
        expired.touch()
        self.state.mkdir()
        db_path = self.state / 'receipts.sqlite3'
        with contextlib.closing(sqlite3.connect(db_path)) as db:
            backup.Receipts(db).record(item)

        status = self.run_sync(1)
        error = f'missing checksum for {identity} and no R2 receipt'
        error += '; no completed platform wal backups found'
        self.assertEqual(status['inventory_errors'], {'platform': error})
        self.assertEqual(status['error'], error)
        self.assertEqual(status['missing_wal_checksums'], [identity])
        self.assertEqual(status['uploaded'], {'platform': 2, 'game': 3})
        with contextlib.closing(sqlite3.connect(db_path)) as db:
            receipts = backup.Receipts(db)
            self.assertIsNone(receipts.get(identity))
            platform_uploads = {expired}
            for kind in ('base', 'dump'):
                receipt = receipts.get(f'platform/{kind}/{self.stamp}')
                self.assertIsNotNone(receipt)
                platform_uploads.add(bucket / receipt.key)
            game_uploads = {}
            for game_identity in (f'game/wal/{name}', f'game/base/{self.stamp}',
                                  f'game/dump/{self.stamp}'):
                receipt = receipts.get(game_identity)
                self.assertIsNotNone(receipt)
                game_uploads[bucket / receipt.key] = receipt.cipher
        self.assertEqual(set((bucket / 'platform').rglob('*.tar.age')), platform_uploads)
        self.assertEqual(set((bucket / 'game').rglob('*.tar.age')), game_uploads.keys())

        self.assertEqual(self.run_sync(1)['uploaded'], {'platform': 0, 'game': 0})
        self.assertTrue(expired.exists())
        sums(wal_dir, checksum, (name,))
        status = self.run_sync(0)
        self.assertEqual(status['uploaded'], {'platform': 1, 'game': 0})
        self.assertEqual(status['deleted'], 1)
        self.assertFalse(expired.exists())
        self.assertEqual({path: backup.sha256(path) for path in (bucket / 'game').rglob('*.tar.age')},
                         game_uploads)

    def test_unreceipted_game_wal_allows_other_completed_uploads(self):
        name = '000000010000000000000007.gz'
        identity = f'game/wal/{name}'
        (self.roots['game'] / 'wal' / (name + '.sha256')).unlink()

        status = self.run_sync(1)
        error = f'missing checksum for {identity} and no R2 receipt; no completed game wal backups found'
        self.assertEqual(status['inventory_errors'], {'game': error})
        self.assertEqual(status['error'], error)
        self.assertEqual(status['uploaded'], {'platform': 3, 'game': 2})
        bucket = self.bin / 'bucket'
        self.assertFalse((bucket / 'game' / 'wal').exists())
        for cluster, kinds in (('platform', ('wal', 'base', 'dump')), ('game', ('base', 'dump'))):
            for kind in kinds:
                self.assertEqual(len(list((bucket / cluster / kind).rglob('*.tar.age'))), 1)
        sums(self.roots['game'] / 'wal', name + '.sha256', (name,))
        self.assertEqual(self.run_sync(0)['uploaded'], {'platform': 0, 'game': 1})

    def test_expired_unreceipted_wal_is_still_an_inventory_error(self):
        name = '000000010000000000000007.gz'
        identity = f'platform/wal/{name}'
        wal = self.roots['platform'] / 'wal' / name
        old = backup.parse_stamp('20000101T000000Z').timestamp()
        os.utime(wal, (old, old))
        wal.with_name(name + '.sha256').unlink()

        status = self.run_sync(1)
        self.assertEqual(status['inventory_errors'], {
            'platform': f'missing checksum for {identity} and no R2 receipt; no completed platform wal backups found',
        })
        self.assertEqual(status['uploaded'], {'platform': 2, 'game': 3})
        self.assertFalse((self.bin / 'bucket' / 'platform' / 'wal').exists())

    def test_missing_game_dump_does_not_block_platform_r2_uploads(self):
        game_dump = self.roots['game'] / 'daily' / self.stamp / 'game.dump'
        partial = game_dump.with_suffix('.dump.partial')
        game_dump.rename(partial)

        status = self.run_sync(1)
        self.assertEqual(status.get('uploaded', {}), {'platform': 3, 'game': 0})
        self.assertEqual(status['inventory_errors'], {'game': 'no completed game dump backups found'})
        bucket = self.bin / 'bucket'
        for kind in ('wal', 'base', 'dump'):
            self.assertEqual(len(list((bucket / 'platform' / kind).rglob('*.tar.age'))), 1)
        self.assertFalse((bucket / 'game').exists())
        self.validator.assert_not_called()

        partial.rename(game_dump)
        self.assertEqual(self.run_sync(0)['uploaded'], {'platform': 0, 'game': 3})

    def test_unavailable_game_spool_allows_platform_uploads_but_blocks_retention(self):
        def lookup(cluster):
            if cluster == 'game':
                raise backup.BackupError('Docker backup spool lookup failed')
            return self.roots[cluster]

        self.spool_lookup.side_effect = lookup
        old = '20000101T000000Z'
        item = backup.RemoteObject(f'game/dump/{old}', old, 'a' * 64, 'b' * 64)
        expired = self.bin / 'bucket' / item.key
        expired.parent.mkdir(parents=True)
        expired.touch()
        self.state.mkdir()
        with contextlib.closing(sqlite3.connect(self.state / 'receipts.sqlite3')) as db:
            backup.Receipts(db).record(item)

        status = self.run_sync(1)
        self.assertEqual(status['uploaded'], {'platform': 3, 'game': 0})
        self.assertEqual(status['inventory_errors'], {'game': 'Docker backup spool lookup failed'})
        self.assertTrue(expired.exists())

    def test_interrupt_during_game_inventory_aborts_before_uploads(self):
        def lookup(cluster):
            if cluster == 'game':
                backup.interrupted(None, None)
            return self.roots[cluster]

        self.spool_lookup.side_effect = lookup
        self.assertEqual(self.run_sync(1)['error'], 'backup job interrupted')
        self.assertFalse(list((self.bin / 'bucket').rglob('*.tar.age')))

    def test_missing_game_wal_still_uploads_base_and_dump(self):
        shutil.rmtree(self.roots['game'] / 'wal')
        status = self.run_sync(1)
        self.assertIn('no completed game wal backups found', status['error'])
        self.assertEqual(status['uploaded'], {'platform': 3, 'game': 2})
        self.assertEqual(status['deleted'], 0)

    def test_missing_game_base_still_uploads_wal_and_dump(self):
        shutil.rmtree(self.roots['game'] / 'daily' / self.stamp / 'physical')
        status = self.run_sync(1)
        self.assertIn('no completed game base backups found', status['error'])
        self.assertEqual(status['uploaded'], {'platform': 3, 'game': 2})
        self.assertEqual(status['deleted'], 0)

    def test_bad_base_inventory_keeps_other_completed_artifacts(self):
        root = self.roots['platform']
        group = fixture_group(root, 'platform', 'base', '20200229T000000Z')
        group.rename(group.with_name('20200230T000000Z'))
        status = self.run_sync(1)
        self.assertIn('platform/base/20200230T000000Z inventory failed', status['error'])
        self.assertEqual(status['uploaded'], {'platform': 3, 'game': 3})
        self.assertEqual(status['deleted'], 0)

    def test_bad_wal_inventory_keeps_other_completed_artifacts(self):
        root = self.roots['platform'] / 'wal'
        name = '000000010000000000000001.gz'
        (root / name).write_bytes(b'archived WAL with missing checksum')
        status = self.run_sync(1)
        self.assertIn(f'missing checksum for platform/wal/{name}', status['inventory_errors']['platform'])
        self.assertEqual(status['uploaded'], {'platform': 3, 'game': 3})
        self.assertEqual(status['deleted'], 0)
        sums(root, name + '.sha256', (name,))
        self.assertEqual(self.run_sync(0)['uploaded'], {'platform': 1, 'game': 0})

    def test_restart_recovers_receipt_metadata_after_lost_base_upload_reply(self):
        (self.bin / 'lost-base-put-reply').touch()
        status = self.run_sync(1)
        self.assertIn('R2 upload platform/base/', status['error'])
        # The other artifacts are still published around the lost reply.
        self.assertEqual(status['uploaded'], {'platform': 2, 'game': 3})
        bucket = self.bin / 'bucket' / 'platform'
        base, = (bucket / 'base').rglob('*.age')
        with contextlib.closing(sqlite3.connect(self.state / 'receipts.sqlite3')) as db:
            self.assertIsNotNone(db.execute(
                "SELECT name FROM sqlite_master WHERE name = 'recovery_metadata'").fetchone())
            row, = db.execute('SELECT data FROM recovery_metadata WHERE identity = ?',
                              (f'platform/base/{self.stamp}',)).fetchone()
            self.assertEqual(json.loads(row), [[1, 0x1000000, 0x2000000]])
        self.assertEqual(self.run_sync(0)['uploaded'], {'platform': 0, 'game': 0})
        self.assertEqual(list((bucket / 'base').rglob('*.age')), [base])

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

    def test_seeded_cluster_uploads_wal_and_base_when_dump_coverage_fails(self):
        platform = self.roots['platform']
        self.run_sync(0)
        dump, = (self.bin / 'bucket' / 'platform' / 'dump').rglob('*.age')
        dump.write_bytes(b'damaged remote dump')
        shutil.rmtree(platform / 'dump')
        expired = self.put_remote(backup.RemoteObject(
            'platform/dump/20000101T000000Z', '20000101T000000Z', 'a' * 64, 'b' * 64),
            trusted=True)
        base_stamp = (backup.parse_stamp(self.stamp) - dt.timedelta(seconds=1)).strftime(backup.FORMAT)
        fixture_group(platform, 'platform', 'base', base_stamp)
        wal = platform / 'wal' / '000000010000000000000008.gz'
        wal.write_bytes(b'next WAL')
        sums(wal.parent, wal.name + '.sha256', (wal.name,))

        status = self.run_sync(1)
        self.assertIn('R2 ciphertext checksum mismatch', status['error'])
        self.assertEqual(status['uploaded'], {'platform': 2, 'game': 0})
        self.assertEqual(status['deleted'], 0)
        self.assertTrue(expired.exists())

    def test_stale_remote_coverage_fails_for_each_missing_kind(self):
        game = self.roots['game']
        old = dt.datetime.now(backup.UTC) - dt.timedelta(days=2)
        old_stamp = old.strftime(backup.FORMAT)
        shutil.rmtree(game / 'daily')
        base = fixture_group(game, 'game', 'base', old_stamp) / 'physical'
        fixture_group(game, 'game', 'dump', old_stamp)
        for name in backup.PHYSICAL:
            os.utime(base / name, (old.timestamp(), old.timestamp()))
        wal = game / 'wal' / '000000010000000000000007.gz'
        wal_stamp = (dt.datetime.now(backup.UTC) - dt.timedelta(hours=2)).timestamp()
        os.utime(wal, (wal_stamp, wal_stamp))
        self.run_sync(0)
        shutil.rmtree(game / 'daily')
        shutil.rmtree(game / 'wal')

        status = self.run_sync(1)
        self.assertEqual(set(status['missing_local_types']), {'game/wal', 'game/base', 'game/dump'})
        for kind in ('wal', 'base', 'dump'):
            self.assertIn(f'no completed game {kind} backups found', status['error'])
        self.assertEqual(status['deleted'], 0)

    def test_missing_type_without_coverage_blocks_initial_seed(self):
        shutil.rmtree(self.roots['platform'] / 'dump')
        status = self.run_sync(1)
        self.assertIn('no completed platform dump backups found', status['error'])
        self.assertEqual(status['uploaded']['platform'], 0)

    def test_expired_remote_dump_does_not_count_as_coverage(self):
        dump = self.roots['platform'] / 'dump'
        shutil.rmtree(dump / self.stamp)
        old = (dt.datetime.now(backup.UTC) - dt.timedelta(days=34)).strftime(backup.FORMAT)
        fixture_group(self.roots['platform'], 'platform', 'dump', old)
        self.run_sync(0)
        shutil.rmtree(dump)
        wal = self.roots['platform'] / 'wal' / '000000010000000000000008.gz'
        wal.write_bytes(b'next WAL')
        sums(wal.parent, wal.name + '.sha256', (wal.name,))
        retention = backup.retention
        with patch.object(backup, 'retention', side_effect=lambda objects, now, *args, **kwargs: retention(
                objects, now + dt.timedelta(days=2), *args, **kwargs)):
            status = self.run_sync(1)
        self.assertIn('no completed platform dump backups found', status['error'])
        self.assertEqual(status['uploaded'], {'platform': 1, 'game': 0})
        self.assertEqual(status['deleted'], 0)
        self.assertEqual(len(list((self.bin / 'bucket' / 'platform' / 'dump').rglob('*.tar.age'))), 1)

    def test_refuses_corrupt_wal_and_incomplete_platform_manifest(self):
        root = self.roots['platform']
        wal = root / 'wal' / '000000010000000000000007.gz'
        base = root / 'base' / self.stamp
        wal.write_bytes(b'corrupt WAL')
        (base / 'SHA256SUMS').write_text('a' * 64 + '  base.tar.gz\n')
        status = self.run_sync(1)
        self.assertIn('checksum mismatch', status['error'])
        self.assertIn('incomplete checksum manifest', status['error'])
        self.assertIn('platform', status['cluster_errors'])
        self.assertNotIn('game', status['cluster_errors'])
        self.assertFalse((self.bin / 'bucket' / 'platform' / 'wal').exists())
        self.assertFalse((self.bin / 'bucket' / 'platform' / 'base').exists())
        self.assertEqual(len(list((self.bin / 'bucket' / 'game').rglob('*.tar.age'))), 3)
        sums(wal.parent, wal.name + '.sha256', (wal.name,))
        self.assertIn('incomplete checksum manifest', self.run_sync(1)['error'])
        self.assertFalse(list((self.bin / 'bucket' / 'platform' / 'base').rglob('*.tar.age')))
        sums(base, 'SHA256SUMS', backup.PHYSICAL)
        self.assertEqual(self.run_sync(0)['uploaded'], {'platform': 1, 'game': 0})

    def put_remote(self, item, *, trusted=False):
        path = self.bin / 'bucket' / item.key
        path.parent.mkdir(parents=True, exist_ok=True)
        path.touch()
        if trusted:
            self.state.mkdir(exist_ok=True)
            with contextlib.closing(sqlite3.connect(self.state / 'receipts.sqlite3')) as db:
                backup.Receipts(db).record(item)
        return path

    def test_failed_upload_keeps_receipt_and_other_cluster_retention(self):
        marker = self.bin / 'copyto-fail'
        marker.write_text('platform/wal/')
        old = '20000101T000000Z'
        expired = backup.RemoteObject(f'platform/dump/{old}', old, 'a' * 64, 'b' * 64)
        platform = self.put_remote(expired, trusted=True)
        game = self.put_remote(expired._replace(identity=f'game/dump/{old}'), trusted=True)
        status = self.run_sync(1)
        self.assertIn('R2 upload platform/wal/', status['error'])
        self.assertEqual(status['uploaded'], {'platform': 2, 'game': 3})
        self.assertEqual(set(status['cluster_errors']), {'platform'})
        self.assertFalse((self.bin / 'bucket' / 'platform' / 'wal').exists())
        self.assertEqual(status['deleted'], 1)
        self.assertTrue(platform.exists())
        self.assertFalse(game.exists())
        identity = 'platform/wal/000000010000000000000007.gz'
        with contextlib.closing(sqlite3.connect(self.state / 'receipts.sqlite3')) as db:
            self.assertIsNotNone(backup.Receipts(db).get(identity))
        marker.unlink()
        status = self.run_sync(0)
        self.assertEqual(status['uploaded'], {'platform': 1, 'game': 0})
        self.assertEqual(status['deleted'], 1)
        self.assertFalse(platform.exists())

    def test_bad_game_remote_inventory_refuses_game_and_allows_platform_uploads(self):
        item = backup.RemoteObject(f'game/dump/{self.stamp}', self.stamp, 'a' * 64, 'b' * 64)
        first = self.put_remote(item)
        duplicate = self.put_remote(item._replace(cipher='c' * 64))
        status = self.run_sync(1)
        self.assertIn('duplicate R2 backup identity', status['error'])
        self.assertEqual(status['uploaded'], {'platform': 3, 'game': 0})
        self.assertEqual(set((self.bin / 'bucket' / 'game').rglob('*.age')), {first, duplicate})
        first.unlink()
        duplicate.unlink()
        self.assertEqual(self.run_sync(0)['uploaded'], {'platform': 0, 'game': 3})

    def test_malformed_shared_r2_response_allows_no_mutations(self):
        override = self.bin / 'inventory-json'
        override.write_text('{}')
        self.assertEqual(self.run_sync(1)['error'], 'invalid R2 inventory response')
        self.assertFalse(list((self.bin / 'bucket').rglob('*.age')))
        override.unlink()
        self.assertEqual(self.run_sync(0)['uploaded'], {'platform': 3, 'game': 3})

    def test_locked_platform_retention_does_not_block_game_deletion(self):
        old = '20000101T000000Z'
        paths = {cluster: self.put_remote(
            backup.RemoteObject(f'{cluster}/dump/{old}', old, 'a' * 64, 'b' * 64), trusted=True)
            for cluster in backup.CLUSTERS}
        marker = self.bin / 'deletefile-fail'
        marker.write_text('platform/')
        status = self.run_sync(1)
        self.assertIn('R2 retention delete platform/', status['error'])
        self.assertEqual(status['deleted'], 1)
        self.assertTrue(paths['platform'].exists())
        self.assertFalse(paths['game'].exists())
        marker.unlink()
        self.assertEqual(self.run_sync(0)['deleted'], 1)
        self.assertFalse(paths['platform'].exists())

    def test_rclone_failure_does_not_expose_credentials(self):
        (self.bin / 'fail').touch()
        self.assertEqual(self.run_sync(1)['error'], 'R2 inventory failed')

    def configure_platform_sync(self):
        config = platform_config(self.root, backup.CONFIG)
        self.enterContext(patch.object(backup, 'PLATFORM_CONFIG', config))
        self.enterContext(patch.object(backup, 'platform_spool', return_value=self.roots['platform']))

    def test_platform_reuses_verified_damaged_manifest_without_hashing_or_downloading(self):
        self.configure_platform_sync()
        self.assertEqual(backup.run_job('offsite-backup', backup.sync_platform), 0)
        dump = self.roots['platform'] / 'dump' / self.stamp
        (dump / 'SHA256SUMS').unlink()
        with patch.object(backup, 'payload_hashes', wraps=backup.payload_hashes) as hashes, \
             patch.object(backup.PlatformRemote, 'verify', autospec=True,
                          side_effect=backup.PlatformRemote.verify) as verify:
            self.assertEqual(backup.run_job('offsite-backup', backup.sync_platform), 0)
            hashes.assert_called_once()
            verify.assert_called_once()
            hashes.reset_mock()
            verify.reset_mock()

            self.assertEqual(backup.run_job('offsite-backup', backup.sync_platform), 0)
            hashes.assert_not_called()
            verify.assert_not_called()

            (dump / 'oteryn_platform.dump').write_bytes(b'changed payload')
            self.assertEqual(backup.run_job('offsite-backup', backup.sync_platform), 1)
            hashes.assert_called_once()
            verify.assert_not_called()
            self.assertIn('published plaintext changed',
                          (self.state / 'offsite-backup.json').read_text())

    def test_platform_reuses_verified_coverage_without_downloading(self):
        self.configure_platform_sync()
        self.assertEqual(backup.run_job('offsite-backup', backup.sync_platform), 0)
        shutil.rmtree(self.roots['platform'] / 'dump')
        with patch.object(backup.PlatformRemote, 'verify', autospec=True,
                          side_effect=backup.PlatformRemote.verify) as verify:
            self.assertEqual(backup.run_job('offsite-backup', backup.sync_platform), 0)
            verify.assert_called_once()
            verify.reset_mock()
            self.assertEqual(backup.run_job('offsite-backup', backup.sync_platform), 0)
            verify.assert_not_called()

    def test_platform_sync_uses_configured_destination_and_14_day_retention(self):
        config = platform_config(self.root, backup.CONFIG)
        state = self.root / 'platform-state'
        platform = self.roots['platform']
        old = (dt.datetime.now(backup.UTC) - dt.timedelta(days=15)).strftime(backup.FORMAT)
        fixture_group(platform, 'platform', 'base', old)
        fixture_group(platform, 'platform', 'dump', old)
        with patch.object(backup, 'PLATFORM_CONFIG', config), \
             patch.object(backup, 'platform_spool', return_value=platform):
            with patch.object(backup, 'PLATFORM_RETENTION_DAYS', 16):
                self.assertEqual(backup.run_job('offsite-backup', backup.sync_platform, state=state), 0)
            self.assertTrue((self.bin / 'external-copy' / 'platform' / 'dump' / old).exists())
            self.assertEqual(backup.run_job('offsite-backup', backup.sync_platform, state=state), 0)
            status = json.loads((state / 'offsite-backup.json').read_text())
        self.assertEqual(status['rpo_seconds'], 300)
        self.assertEqual(status['uploaded'], {'platform': 0})
        self.assertEqual(status['deleted'], 1)
        dest = self.bin / 'external-copy'
        self.assertEqual({path.parent.name for path in (dest / 'platform' / 'base').glob('*/*/*.age')},
                         {old, self.stamp})
        self.assertEqual(list((dest / 'platform' / 'dump' / old).rglob('*.age')), [])
        self.assertFalse((dest / 'game').exists())
        self.assertTrue(all(path.read_bytes().startswith(b'fake-age\n')
                            for path in dest.rglob('*.age')))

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
