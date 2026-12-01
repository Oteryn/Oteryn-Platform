#!/usr/bin/env python3
"""Publish verified PostgreSQL spool artifacts as immutable age archives."""
import contextlib
import datetime as dt
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import sqlite3
import stat
import subprocess
import sys
import tarfile
import tempfile
from typing import NamedTuple
from urllib.parse import urlsplit

CONFIG = Path('/etc/oteryn/offsite')
STATE = Path('/opt/oteryn-oracle/state/offsite')
IMAGE = ('postgres:18.6@sha256:'
         'e3d24f6906d0760bf4da0dae872415391ededefad23fd471c47dc53b0ddf3c42')
STAMP = r'[0-9]{8}T[0-9]{6}Z'
WAL = r'(?:[0-9A-F]{24}(?:\.partial|\.[0-9A-F]{8}\.backup)?|[0-9A-F]{8}\.history)\.gz'
SHA = r'[0-9a-f]{64}'
CLUSTERS = ('platform', 'game')
PHYSICAL = ('base.tar.gz', 'pg_wal.tar.gz', 'backup_manifest')
UTC = dt.timezone.utc
FORMAT = '%Y%m%dT%H%M%SZ'
PREFIX = 'oteryn-pg-v1'
UNPACK_BASE = '''
mkdir -m 700 /var/lib/postgresql/drill
cd /var/lib/postgresql/drill
tar -xzf /input/base.tar.gz
mkdir -p pg_wal
tar -xzf /input/pg_wal.tar.gz -C pg_wal
cp /input/backup_manifest .
chown -R postgres:postgres .
gosu postgres pg_verifybackup .
'''


class BackupError(Exception):
    pass


class ChecksumError(BackupError):
    pass


class MissingChecksum(ChecksumError):
    pass


class Group(NamedTuple):
    cluster: str
    kind: str
    name: str
    stamp: str
    directory: Path
    names: tuple

    @property
    def identity(self):
        return '/'.join((self.cluster, self.kind, self.name))

    @property
    def checksum(self):
        if self.kind == 'wal':
            return self.names[1]
        if self.cluster == 'platform':
            return 'SHA256SUMS'
        return None

    @property
    def checksummed_names(self):
        return self.names[:1] if self.kind == 'wal' else self.names[:-2]


class RemoteObject(NamedTuple):
    identity: str
    stamp: str
    plain: str
    cipher: str

    @property
    def key(self):
        return f'{self.identity}/{self.stamp}/{self.plain}-{self.cipher}.tar.age'


def parse_stamp(value):
    return dt.datetime.strptime(value, FORMAT).replace(tzinfo=UTC)


def command(args, label, timeout=1800, *, stdout=subprocess.DEVNULL, **options):
    # Subprocess diagnostics can contain credentials, paths, or database data.
    try:
        result = subprocess.run(args, check=True, timeout=timeout, stdout=stdout,
                                stderr=subprocess.DEVNULL, **options)
    except (OSError, subprocess.SubprocessError):
        raise BackupError(label + ' failed') from None
    return result.stdout


def config_value(name):
    path = CONFIG / name
    try:
        directory = CONFIG.lstat()
        if (not stat.S_ISDIR(directory.st_mode) or directory.st_uid != os.geteuid()
                or directory.st_mode & 0o077):
            raise BackupError('unsafe off-site configuration directory permissions')
        mode = path.lstat()
        if not stat.S_ISREG(mode.st_mode) or mode.st_uid != os.geteuid() or mode.st_mode & 0o077:
            raise BackupError(f'unsafe config file permissions for {name}')
        value = path.read_text().strip()
    except (OSError, UnicodeError):
        raise BackupError(f'cannot read config file {name}') from None
    if not value or any(ord(c) < 32 or ord(c) == 127 for c in value):
        raise BackupError(f'invalid config file {name}')
    return value


class Remote:
    def __init__(self):
        if not shutil.which('rclone'):
            raise BackupError('rclone is required for R2 access')
        endpoint = config_value('endpoint')
        try:
            url = urlsplit(endpoint)
            valid = (url.scheme == 'https' and url.hostname and not url.username
                     and not url.password and url.path in ('', '/')
                     and not url.query and not url.fragment and not any(c.isspace() for c in endpoint))
        except ValueError:
            valid = False
        if not valid:
            raise BackupError('invalid HTTPS S3 endpoint')
        bucket = config_value('bucket')
        if not re.fullmatch(r'[a-z0-9][a-z0-9-]{1,61}[a-z0-9]', bucket):
            raise BackupError('invalid S3 bucket name')
        access = config_value('access-key-id')
        secret = config_value('secret-access-key')
        self.config = (
            '[offsite]\ntype = s3\nprovider = Cloudflare\nregion = auto\n'
            f'endpoint = {endpoint.rstrip("/")}\naccess_key_id = {access}\n'
            f'secret_access_key = {secret}\nno_check_bucket = true\n'
        )
        self.root = f'offsite:{bucket}/{PREFIX}'
        self.env = {'PATH': os.environ.get('PATH', os.defpath), 'LANG': 'C'}

    def run(self, label, *args, stdout=subprocess.DEVNULL):
        # Supply static credentials through a private in-memory config descriptor.
        with os.fdopen(os.memfd_create('oteryn-rclone'), 'w+') as config:
            fd = config.fileno()
            os.fchmod(fd, 0o600)
            config.write(self.config)
            config.seek(0)
            return command(['rclone', '--config', f'/proc/self/fd/{fd}', *args],
                           label, stdout=stdout, env=self.env, pass_fds=(fd,))

    def inventory(self):
        raw = self.run('R2 inventory', 'lsjson', '--recursive', '--files-only',
                       '--no-mimetype', '--no-modtime', self.root, stdout=subprocess.PIPE)
        objects = {}
        for entry in json.loads(raw):
            path = entry['Path']
            match = re.fullmatch(
                rf'(platform|game)/(base|dump|wal)/([^/]+)/({STAMP})/({SHA})-({SHA})\.tar\.age', path)
            if not match:
                continue
            cluster, kind, name, stamp, plain, cipher = match.groups()
            if not re.fullmatch(WAL if kind == 'wal' else STAMP, name):
                continue
            parse_stamp(stamp)
            if kind == 'dump' and stamp != name:
                continue
            identity = '/'.join((cluster, kind, name))
            if identity in objects:
                raise BackupError(f'duplicate R2 backup identity {identity}')
            objects[identity] = RemoteObject(identity, stamp, plain, cipher)
        return objects

    def upload(self, item, path):
        self.run(f'R2 upload {item.identity}', 'copyto', '--immutable', str(path),
                 f'{self.root}/{item.key}')

    def verify(self, item, scratch):
        path = scratch / 'download.age'
        try:
            with path.open('wb') as out:
                self.run(f'R2 download {item.identity}', 'cat', f'{self.root}/{item.key}', stdout=out)
            if sha256(path) != item.cipher:
                raise BackupError(f'R2 ciphertext checksum mismatch for {item.identity}')
        finally:
            path.unlink(missing_ok=True)

    def delete(self, item):
        self.run(f'R2 retention delete {item.identity}', 'deletefile', f'{self.root}/{item.key}')


def spool(volume):
    raw = command(['docker', 'volume', 'inspect', '--format', '{{.Mountpoint}}', volume],
                  'Docker backup spool lookup', stdout=subprocess.PIPE)
    path = Path(os.fsdecode(raw).strip())
    if not path.is_absolute() or not path.is_dir():
        raise BackupError(f'Docker backup spool {volume} is unavailable on the host')
    return path


def spools():
    platform = 'oteryn-oracle_postgres_backup'
    if (CONFIG / 'platform-volume').exists():
        platform = config_value('platform-volume')
        if not re.fullmatch(r'[a-zA-Z0-9][a-zA-Z0-9_.-]*', platform):
            raise BackupError('invalid Platform spool volume name')
    return {
        'platform': spool(platform),
        'game': spool('oteryn-oracle-game_game_backup'),
    }


def entries(parent):
    try:
        return sorted(parent.iterdir())
    except FileNotFoundError:
        return []


def wal_groups(cluster, root, *, first=None):
    for path in entries(root / 'wal'):
        name = path.name
        if not re.fullmatch(WAL, name):
            continue
        # Compare segment positions across timelines. History files are still needed.
        if first and not name.endswith('.history.gz') and name[8:24] < first[8:]:
            continue
        try:
            info = path.lstat()
        except FileNotFoundError:
            continue
        if not stat.S_ISREG(info.st_mode):
            raise BackupError(f'missing or invalid file in {cluster}/wal/{name}')
        stamp = dt.datetime.fromtimestamp(info.st_mtime, UTC).strftime(FORMAT)
        yield Group(cluster, 'wal', name, stamp, path.parent, (name, name + '.sha256'))


def backup_groups(cluster, root, kind):
    parent = root / ('daily' if cluster == 'game' else kind)
    for directory in entries(parent):
        name = directory.name
        if not re.fullmatch(STAMP, name) or not directory.is_dir() or directory.is_symlink():
            continue
        parse_stamp(name)
        if cluster == 'platform':
            marker = 'backup.info' if kind == 'base' else 'dump.info'
            if not (directory / marker).is_file():
                continue
            payload = PHYSICAL if kind == 'base' else ('oteryn_platform.dump', 'oteryn_platform.toc')
            files = (*payload, 'SHA256SUMS', marker)
        elif kind == 'base':
            directory /= 'physical'
            if not directory.is_dir() or directory.is_symlink():
                continue
            files = PHYSICAL
        else:
            if not (directory / 'game.dump').is_file():
                continue
            files = ('game.dump',)
        group = Group(cluster, kind, name, name, directory, files)
        if kind == 'base':
            finished = backup_end(group)
            if finished < parse_stamp(name):
                raise BackupError(f'backup end precedes start for {group.identity}')
            group = group._replace(stamp=finished.strftime(FORMAT))
        yield group


def backup_end(group):
    if group.cluster == 'game':
        # The physical files are final before publication by directory rename.
        return dt.datetime.fromtimestamp(max((group.directory / name).stat().st_mtime
                                             for name in PHYSICAL), UTC)
    info = (group.directory / 'backup.info').read_text(encoding='ascii')
    match = re.search(r'^end_epoch=([0-9]+)$', info, re.MULTILINE)
    if not match:
        raise BackupError(f'missing backup end time for {group.identity}')
    return dt.datetime.fromtimestamp(int(match[1]), UTC)


def sha256(path):
    digest = hashlib.sha256()
    with path.open('rb') as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(block)
    return digest.hexdigest()


def payload_hashes(group):
    hashes = {}
    for name in group.names:
        if name == group.checksum:
            continue
        path = group.directory / name
        if path.is_symlink() or not path.is_file() or not path.stat().st_size:
            raise BackupError(f'missing or invalid file in {group.identity}')
        hashes[name] = sha256(path)
    return hashes


def verified_hashes(group):
    if group.checksum is None:
        return payload_hashes(group)
    path = group.directory / group.checksum
    try:
        if not stat.S_ISREG(path.lstat().st_mode):
            raise BackupError(f'missing or invalid file in {group.identity}')
        manifest = path.read_bytes()
    except FileNotFoundError:
        raise MissingChecksum(f'missing checksum for {group.identity}') from None
    expected = checksums(group, manifest)
    hashes = payload_hashes(group)
    if any(hashes[name] != digest for name, digest in expected.items()):
        raise ChecksumError(f'plaintext checksum mismatch for {group.identity}')
    hashes[group.checksum] = hashlib.sha256(manifest).hexdigest()
    return hashes


def fingerprint_hashes(hashes):
    canonical = json.dumps(hashes, sort_keys=True).encode('ascii')
    return hashlib.sha256(canonical).hexdigest()


def fingerprint(group):
    return fingerprint_hashes(verified_hashes(group))


def checksums(group, manifest):
    try:
        lines = manifest.decode('ascii').splitlines()
    except UnicodeError:
        raise ChecksumError(f'invalid checksum manifest for {group.identity}') from None
    parsed = {}
    for line in lines:
        match = re.fullmatch(rf'({SHA}) [ *]([^/]+)', line)
        if not match or match[2] in parsed:
            raise ChecksumError(f'invalid checksum manifest for {group.identity}')
        parsed[match[2]] = match[1]
    if parsed.keys() != set(group.checksummed_names):
        raise ChecksumError(f'incomplete checksum manifest for {group.identity}')
    return parsed


def fingerprint_without_checksum(group, recorded_checksum):
    hashes = payload_hashes(group)
    if recorded_checksum is None:
        # Legacy receipts bind the entire file set. Reconstruct the exact checksum
        # manifest emitted by the producers and compare the resulting fingerprint.
        manifest = ''.join(f'{hashes[name]}  {name}\n' for name in group.checksummed_names)
        recorded_checksum = hashlib.sha256(manifest.encode('ascii')).hexdigest()
    hashes[group.checksum] = recorded_checksum
    return fingerprint_hashes(hashes)


@contextlib.contextmanager
def staged(group, scratch, plain):
    with tempfile.TemporaryDirectory(dir=scratch) as directory:
        copy = group._replace(directory=Path(directory))
        for name in group.names:
            shutil.copyfile(group.directory / name, copy.directory / name)
        # Verify the exact bytes sent to age or PostgreSQL, including producer checksums.
        if fingerprint(copy) != plain:
            raise BackupError(f'file changed while staging {group.identity}')
        yield copy


def game_validate(group):
    script = UNPACK_BASE if group.kind == 'base' else 'pg_restore --file=/dev/null /input/game.dump'
    command(['docker', 'run', '--rm', '--network', 'none', '--log-driver', 'none',
             '--mount', f'type=bind,src={group.directory},dst=/input,readonly',
             '--entrypoint', 'bash', IMAGE, '-ec', script],
            f'Game backup validation for {group.identity}')


def publish(group, plain, checksum_hash, receipt, remote, scratch):
    with staged(group, scratch, plain) as copy:
        if group.cluster == 'game' and group.kind != 'wal':
            game_validate(copy)
        archive = copy.directory / 'payload.tar'
        encrypted = copy.directory / 'payload.tar.age'
        with tarfile.open(archive, 'w') as tar:
            for name in copy.names:
                tar.add(copy.directory / name, arcname=name, recursive=False)
        with encrypted.open('wb') as out:
            command(['age', '-R', str(CONFIG / 'age-recipient'), str(archive)],
                    f'age encryption for {group.identity}', stdout=out)
        item = RemoteObject(group.identity, group.stamp, plain, sha256(encrypted))
        # Record the binding before PUT so a crash after PUT still has a trusted receipt.
        receipt.record(item, checksum_hash)
        remote.upload(item, encrypted)
    return item


class Receipts:
    def __init__(self, db):
        self.db = db
        db.execute('CREATE TABLE IF NOT EXISTS receipts (identity TEXT PRIMARY KEY,'
                   ' stamp TEXT NOT NULL, plain TEXT NOT NULL, cipher TEXT NOT NULL)')
        db.execute('CREATE TABLE IF NOT EXISTS checksum_receipts (identity TEXT PRIMARY KEY,'
                   ' checksum TEXT NOT NULL)')

    def get(self, identity):
        row = self.db.execute('SELECT * FROM receipts WHERE identity = ?', (identity,)).fetchone()
        return RemoteObject(*row) if row else None

    def checksum_hash(self, identity):
        row = self.db.execute('SELECT checksum FROM checksum_receipts WHERE identity = ?',
                              (identity,)).fetchone()
        return row[0] if row else None

    def record(self, item, checksum_hash=None):
        with self.db:
            self.db.execute('INSERT OR REPLACE INTO receipts VALUES (?, ?, ?, ?)', item)
            if checksum_hash is None:
                self.db.execute('DELETE FROM checksum_receipts WHERE identity = ?', (item.identity,))
            else:
                self.db.execute('INSERT OR REPLACE INTO checksum_receipts VALUES (?, ?)',
                                (item.identity, checksum_hash))

    def verify(self, identity, plain, inventory):
        item = inventory.get(identity)
        if item is None:
            raise BackupError(f'backup is missing from R2: {identity}')
        if item.plain != plain or item != self.get(identity):
            raise BackupError(f'R2 receipt or plaintext checksum mismatch for {identity}')
        return item


def retention(inventory, now):
    cutoff = now - dt.timedelta(days=35)
    # Compare calendar months, including year boundaries. Recent days are always kept.
    month_floor = now.year * 12 + now.month - 11
    for cluster in CLUSTERS:
        objects = [item for item in inventory.values() if item.identity.startswith(cluster + '/')]
        bases = sorted((item for item in objects if '/base/' in item.identity),
                       key=lambda item: item.stamp, reverse=True)
        # Keep a base usable at the left edge of the window and the WAL after it.
        anchor = next((item for item in bases if parse_stamp(item.stamp) < cutoff), None)
        wal_cutoff = min(cutoff, parse_stamp(anchor.identity.rsplit('/', 1)[-1])) if anchor else cutoff
        months = set()
        for base in bases:
            when = parse_stamp(base.stamp)
            month = when.year * 12 + when.month
            monthly = month >= month_floor and month not in months
            months.add(month)
            if when < cutoff and base != anchor and not monthly:
                yield base
        for item in objects:
            when = parse_stamp(item.stamp)
            if (('/dump/' in item.identity and when < cutoff)
                    or ('/wal/' in item.identity and not item.identity.endswith('.history.gz')
                        and when < wal_cutoff)):
                yield item


def verify_coverage(cluster, kind, inventory, expired, receipts, remote, scratch):
    prefix = f'{cluster}/{kind}/'
    candidates = sorted((item for item in inventory.values() if item.identity.startswith(prefix)
                         and item.identity not in expired
                         and (kind != 'wal' or re.fullmatch(r'[0-9A-F]{24}\.gz',
                                                          item.identity.removeprefix(prefix)))),
                        key=lambda item: (item.stamp, item.identity), reverse=True)
    for item in candidates:
        if receipts.get(item.identity) == item:
            remote.verify(item, scratch)
            return
    raise BackupError(f'no completed {cluster} {kind} backups found and no verified retained R2 coverage')


def sync(scratch, receipts, result):
    remote = Remote()
    recipient = config_value('age-recipient')
    if not re.fullmatch(r'age1[023456789acdefghjklmnpqrstuvwxyz]{58}', recipient):
        raise BackupError('age-recipient must contain one native age public key')
    if not shutil.which('age'):
        raise BackupError('age is required to encrypt off-site backups')
    inventory = remote.inventory()
    now = dt.datetime.now(UTC)
    by_type = {}
    for cluster, root in spools().items():
        by_type[cluster, 'wal'] = list(wal_groups(cluster, root))
        for kind in ('base', 'dump'):
            by_type[cluster, kind] = list(backup_groups(cluster, root, kind))
    projected = {
        group.identity: RemoteObject(group.identity, group.stamp, '', '')
        for groups in by_type.values() for group in groups
    }
    projected.update(inventory)
    expired = {item.identity for item in retention(projected, now)}
    missing = [(cluster, kind) for (cluster, kind), groups in by_type.items()
               if all(group.identity in expired for group in groups)]
    if missing:
        result['missing_local_types'] = [f'{cluster}/{kind}' for cluster, kind in missing]
        for cluster, kind in missing:
            print(f'offsite-backup: no retained local {cluster} {kind} copies', file=sys.stderr)
            verify_coverage(cluster, kind, inventory, expired, receipts, remote, scratch)

    uploads = result['uploaded'] = dict.fromkeys(CLUSTERS, 0)
    for group in (group for groups in by_type.values() for group in groups if group.identity not in expired):
        previous = receipts.get(group.identity)
        try:
            hashes = verified_hashes(group)
        except ChecksumError as error:
            result.setdefault('damaged_local_artifacts', {})[group.identity] = str(error)
            if isinstance(error, MissingChecksum) and group.kind == 'wal':
                result.setdefault('missing_wal_checksums', []).append(group.identity)
            print(f'offsite-backup: {error}', file=sys.stderr)
            if previous is None:
                raise BackupError(f'{error} and no R2 receipt') from None
            plain = fingerprint_without_checksum(group, receipts.checksum_hash(group.identity))
            if plain != previous.plain:
                raise BackupError(f'published plaintext changed for {group.identity}') from None
            # A receipt is recorded before upload, so also check the remote bytes.
            item = receipts.verify(group.identity, plain, inventory)
            remote.verify(item, scratch)
            continue
        plain = fingerprint_hashes(hashes)
        if previous and previous.plain != plain:
            raise BackupError(f'published plaintext changed for {group.identity}')
        if group.identity in inventory:
            receipts.verify(group.identity, plain, inventory)
        else:
            inventory[group.identity] = publish(group, plain, hashes.get(group.checksum),
                                                receipts, remote, scratch)
            uploads[group.cluster] += 1
    deletions = list(retention(inventory, now))
    for item in deletions:
        receipts.verify(item.identity, item.plain, inventory)
    result['deleted'] = 0
    for item in deletions:
        remote.delete(item)
        result['deleted'] += 1


def interrupted(_signal, _frame):
    raise BackupError('backup job interrupted')


def run_job(name, operation):
    os.umask(0o077)
    signal.signal(signal.SIGTERM, interrupted)
    result = {'ok': False, 'started_at': dt.datetime.now(UTC).isoformat()}
    try:
        STATE.mkdir(mode=0o700, parents=True, exist_ok=True)
        with (STATE / 'lock').open('a') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with tempfile.TemporaryDirectory(prefix=name + '-', dir=STATE) as directory:
                with contextlib.closing(sqlite3.connect(STATE / 'receipts.sqlite3')) as db:
                    operation(Path(directory), Receipts(db), result)
        result['ok'] = True
    except BackupError as error:
        result['error'] = str(error)
    except (Exception, KeyboardInterrupt) as error:
        result['error'] = f'job failed ({type(error).__name__})'
    result['finished_at'] = dt.datetime.now(UTC).isoformat()
    try:
        with tempfile.NamedTemporaryFile(mode='w', dir=STATE, delete=False) as status:
            pending = Path(status.name)
            json.dump(result, status, indent=2)
            status.write('\n')
        try:
            pending.replace(STATE / f'{name}.json')
        finally:
            pending.unlink(missing_ok=True)
    except OSError:
        print(f'{name}: cannot write status JSON', file=sys.stderr)
        return 1
    if not result['ok']:
        print(f"{name}: {result['error']}", file=sys.stderr)
        return 1
    print(f'{name}: completed')
    return 0


if __name__ == '__main__':
    sys.exit(run_job('offsite-backup', sync))
