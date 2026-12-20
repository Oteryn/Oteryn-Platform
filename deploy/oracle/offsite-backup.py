#!/usr/bin/env python3
"""Publish verified PostgreSQL spool artifacts as immutable age archives."""
import argparse
import contextlib
import datetime as dt
import fcntl
import gzip
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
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
PLATFORM_CONFIG = Path('/etc/oteryn/platform-offsite')
PLATFORM_STATE = STATE.with_name('platform-offsite')
PLATFORM_RETENTION_DAYS = 14
PLATFORM_RPO_SECONDS = 300
PLATFORM_RTO_SECONDS = 14400
# Allow for the hourly off-site copy and the daily backup schedules.
COVERAGE_MAX_AGE = {
    'wal': dt.timedelta(minutes=75),
    'base': dt.timedelta(hours=26),
    'dump': dt.timedelta(hours=26),
}
IMAGE = ('postgres:18.6@sha256:'
         'e3d24f6906d0760bf4da0dae872415391ededefad23fd471c47dc53b0ddf3c42')
STAMP = r'[0-9]{8}T[0-9]{6}Z'
WAL = r'(?:[0-9A-F]{24}(?:\.partial|\.[0-9A-F]{8}\.backup)?|[0-9A-F]{8}\.history)\.gz'
WAL_SEGMENT = r'[0-9A-F]{24}\.gz'
SHA = r'[0-9a-f]{64}'
CLUSTERS = ('platform', 'game')
PHYSICAL = ('base.tar.gz', 'pg_wal.tar.gz', 'backup_manifest')
PLATFORM_FILES = {
    'base': (*PHYSICAL, 'SHA256SUMS', 'backup.info'),
    'dump': ('oteryn_platform.dump', 'oteryn_platform.toc', 'SHA256SUMS', 'dump.info'),
}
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


class BackupInterrupted(Exception):
    pass


@contextlib.contextmanager
def collect_failure(errors, label):
    try:
        yield
    except BackupError as error:
        if errors is None:
            raise
        errors.append(str(error))
    except (OSError, ValueError, OverflowError, KeyError, TypeError, EOFError,
            tarfile.TarError, sqlite3.Error) as error:
        if errors is None:
            raise
        errors.append(f'{label} failed ({type(error).__name__})')


def cluster_errors(failures):
    return {cluster: '; '.join(errors) for cluster, errors in failures.items() if errors}


def require_cluster_success(result, failures):
    errors = cluster_errors(failures)
    if errors:
        result['cluster_errors'] = errors
        raise BackupError('; '.join(dict.fromkeys(errors.values())))


class ChecksumError(BackupError):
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


def private_file(path, label):
    try:
        mode = path.lstat()
    except OSError:
        raise BackupError(f'cannot read {label}') from None
    if (not stat.S_ISREG(mode.st_mode) or mode.st_uid != os.geteuid() or mode.st_mode & 0o077):
        raise BackupError(f'unsafe permissions for {label}')
    return path


def config_value(name, directory=None):
    directory = CONFIG if directory is None else directory
    try:
        mode = directory.lstat()
        if (not stat.S_ISDIR(mode.st_mode) or mode.st_uid != os.geteuid()
                or mode.st_mode & 0o077):
            raise BackupError('unsafe off-site configuration directory permissions')
        value = private_file(directory / name, name).read_text().strip()
    except (OSError, UnicodeError):
        raise BackupError(f'cannot read config file {name}') from None
    if not value or any(ord(c) < 32 or ord(c) == 127 for c in value):
        raise BackupError(f'invalid config file {name}')
    return value


class RemoteObjects:
    def list_paths(self):
        raw = self.run(f'{self.label} inventory', 'lsjson', '--recursive', '--files-only',
                       '--no-mimetype', '--no-modtime', self.root, stdout=subprocess.PIPE)
        entries = json.loads(raw)
        if not isinstance(entries, list) or any(
                not isinstance(entry, dict) or not isinstance(entry.get('Path'), str)
                for entry in entries):
            raise BackupError(f'invalid {self.label} inventory response')
        return [entry['Path'] for entry in entries]

    def inventory(self, clusters=CLUSTERS):
        paths = self.list_paths()
        objects = {}
        for cluster in clusters:
            objects.update(remote_inventory(paths, cluster, self.label))
        return objects

    def upload(self, item, path):
        self.run(f'{self.label} upload {item.identity}', 'copyto', '--immutable', str(path),
                 f'{self.root}/{item.key}')

    def download(self, item, path):
        with path.open('wb') as out:
            self.run(f'{self.label} download {item.identity}', 'cat',
                     f'{self.root}/{item.key}', stdout=out)
        if sha256(path) != item.cipher:
            raise BackupError(f'{self.label} ciphertext checksum mismatch for {item.identity}')

    def verify(self, item, scratch):
        path = scratch / 'download.age'
        try:
            self.download(item, path)
        finally:
            path.unlink(missing_ok=True)

    def delete(self, item):
        self.run(f'{self.label} retention delete {item.identity}', 'deletefile',
                 f'{self.root}/{item.key}')


class Remote(RemoteObjects):
    label = 'R2'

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

def platform_config_path(name):
    path = Path(config_value(name, PLATFORM_CONFIG))
    if not path.is_absolute():
        raise BackupError(f'{name} must name an absolute path')
    return private_file(path, name)


class PlatformRemote(RemoteObjects):
    label = 'off-NAS'

    def __init__(self):
        destination = config_value('destination', PLATFORM_CONFIG)
        alias, separator, path = destination.partition(':')
        if (not separator or not re.fullmatch(r'[a-zA-Z0-9_][a-zA-Z0-9_.-]*', alias)
                or ':' in path or not path.strip('/')
                or any(part in ('.', '..') for part in path.split('/'))):
            raise BackupError('destination must name a configured rclone remote and dedicated path')
        self.root = destination.rstrip('/') + '/' + PREFIX
        self.config = platform_config_path('rclone-config-file')
        self.env = {'PATH': os.environ.get('PATH', os.defpath), 'LANG': 'C'}

    def run(self, label, *args, stdout=subprocess.DEVNULL):
        return command(['rclone', '--config', str(self.config), *args],
                       label, stdout=stdout, env=self.env)


def remote_inventory(paths, cluster, label='R2'):
    """Parse one cluster's objects so another cluster's keys cannot fail it."""
    objects = {}
    for path in paths:
        match = re.fullmatch(
            rf'{cluster}/(base|dump|wal)/([^/]+)/({STAMP})/({SHA})-({SHA})\.tar\.age', path)
        if not match:
            continue
        kind, name, stamp, plain, cipher = match.groups()
        if not re.fullmatch(WAL if kind == 'wal' else STAMP, name):
            continue
        identity = '/'.join((cluster, kind, name))
        try:
            parse_stamp(stamp)
            if kind != 'wal':
                parse_stamp(name)
        except ValueError:
            raise BackupError(f'invalid {label} backup timestamp for {identity}') from None
        if kind == 'dump' and stamp != name:
            continue
        if identity in objects:
            raise BackupError(f'duplicate {label} backup identity {identity}')
        objects[identity] = RemoteObject(identity, stamp, plain, cipher)
    return objects


def spool(volume):
    raw = command(['docker', 'volume', 'inspect', '--format', '{{.Mountpoint}}', volume],
                  'Docker backup spool lookup', stdout=subprocess.PIPE)
    path = Path(os.fsdecode(raw).strip())
    if not path.is_absolute() or not path.is_dir():
        raise BackupError(f'Docker backup spool {volume} is unavailable on the host')
    return path


def platform_spool(directory):
    volume = 'oteryn-oracle_postgres_backup'
    if (directory / 'platform-volume').exists():
        volume = config_value('platform-volume', directory)
        if not re.fullmatch(r'[a-zA-Z0-9][a-zA-Z0-9_.-]*', volume):
            raise BackupError('invalid Platform spool volume name')
    return spool(volume)


def cluster_spool(cluster):
    if cluster == 'game':
        return spool('oteryn-oracle-game_game_backup')
    return platform_spool(CONFIG)


def spools():
    return {cluster: cluster_spool(cluster) for cluster in CLUSTERS}


def wal_groups(cluster, root, *, on_missing_checksum=None, errors=None):
    for path in sorted((root / 'wal').iterdir()):
        if not re.fullmatch(WAL, path.name):
            continue
        identity = f'{cluster}/wal/{path.name}'
        group = None
        with collect_failure(errors, f'{identity} inventory'):
            info = path.lstat()
            if not stat.S_ISREG(info.st_mode):
                raise BackupError(f'missing or invalid file in {identity}')
            checksum = path.with_name(path.name + '.sha256')
            missing_checksum = not checksum.is_file()
            if missing_checksum and (on_missing_checksum is None or os.path.lexists(checksum)):
                raise BackupError(f'missing checksum for {identity}')
            if missing_checksum:
                on_missing_checksum(identity)
            stamp = dt.datetime.fromtimestamp(info.st_mtime, UTC).strftime(FORMAT)
            group = Group(cluster, 'wal', path.name, stamp, path.parent, (path.name, checksum.name))
        if group is not None:
            yield group


def backup_groups(cluster, root, kind, *, errors=None):
    parent = root / ('daily' if cluster == 'game' else kind)
    for directory in sorted(parent.iterdir()):
        name = directory.name
        if not re.fullmatch(STAMP, name):
            continue
        group = None
        with collect_failure(errors, f'{cluster}/{kind}/{name} inventory'):
            if not directory.is_dir() or directory.is_symlink():
                continue
            started = parse_stamp(name)
            if cluster == 'platform':
                marker = 'backup.info' if kind == 'base' else 'dump.info'
                if not (directory / marker).is_file():
                    continue
                files = PLATFORM_FILES[kind]
            elif kind == 'base':
                directory /= 'physical'
                if not directory.is_dir() or directory.is_symlink():
                    continue
                files = PHYSICAL
            else:
                if not (directory / 'game.dump').is_file():
                    continue
                files = ('game.dump',)
            candidate = Group(cluster, kind, name, name, directory, files)
            if kind == 'base':
                finished = backup_end(candidate)
                if finished < started:
                    raise BackupError(f'backup end precedes start for {candidate.identity}')
                candidate = candidate._replace(stamp=finished.strftime(FORMAT))
            group = candidate
        if group is not None:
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


def parse_lsn(value):
    if not re.fullmatch(r'[0-9A-Fa-f]{1,8}/[0-9A-Fa-f]{1,8}', value):
        raise ValueError('invalid WAL location')
    high, low = value.split('/')
    return (int(high, 16) << 32) | int(low, 16)


def timeline_lineage(tip, raw):
    lineage = {}
    previous, start = 0, 0
    try:
        for line in raw.decode('ascii', errors='replace').splitlines():
            fields = line.split()
            if not fields or fields[0].startswith('#'):
                continue
            if not re.fullmatch(r'[0-9]{1,10}', fields[0]):
                raise ValueError('invalid ancestor timeline')
            parent, fork = int(fields[0]), parse_lsn(fields[1])
            if not previous < parent < tip or fork < start or fork == 0:
                raise ValueError('invalid timeline or fork order')
            lineage[parent] = (start, fork)
            previous, start = parent, fork
        if not lineage or next(iter(lineage)) != 1:
            raise ValueError('missing root timeline')
    except (ValueError, IndexError) as error:
        raise BackupError(f'invalid timeline {tip} history') from error
    lineage[tip] = (start, None)
    return lineage


def manifest_ranges(path):
    # The full consistency range must fit, including WAL after the checkpoint.
    try:
        entries = json.loads(path.read_bytes())['WAL-Ranges']
        if not isinstance(entries, list) or not entries:
            raise ValueError('missing WAL ranges')
        ranges = []
        for entry in entries:
            timeline = entry['Timeline']
            start, end = parse_lsn(entry['Start-LSN']), parse_lsn(entry['End-LSN'])
            if type(timeline) is not int or not 0 < timeline <= 0xFFFFFFFF or not start < end:
                raise ValueError('invalid manifest WAL range')
            ranges.append((timeline, start, end))
        return ranges
    except (OSError, ValueError, TypeError, KeyError) as error:
        raise BackupError(f'invalid backup manifest WAL ranges in {path.parent.name}') from error


def ranges_on_lineage(ranges, lineage):
    for timeline, start, end in ranges:
        lower, upper = lineage.get(timeline, (None, None))
        if lower is None or start < lower or (upper is not None and end > upper):
            return False
    return True


def archive_tip(names):
    return max((int(name[:8], 16) for name in names), default=1)


def preserve_platform_base(archive, started, finished, durable_replace):
    """Publish the exact verified deploy restore point in the normal base spool."""
    parent = cluster_spool('platform') / 'base'
    parent.mkdir(mode=0o700, exist_ok=True)
    stamp = started.strftime(FORMAT)
    destination = parent / stamp
    if destination.exists() or destination.is_symlink():
        raise BackupError(f'Platform base already exists at {stamp}')
    with tempfile.TemporaryDirectory(prefix=f'.deploy-{stamp}-', dir=parent) as work:
        source = Path(work) / 'base'
        source.mkdir(mode=0o700)
        with (tarfile.open(archive, 'r|') as snapshot,
              tarfile.open(source / PHYSICAL[0], 'w:gz', compresslevel=3) as data,
              tarfile.open(source / PHYSICAL[1], 'w:gz', compresslevel=3) as wal):
            seen = set()
            for member in snapshot:
                path = PurePosixPath(member.name)
                if (path.is_absolute() or '..' in path.parts or path in seen
                        or not (member.isfile() or member.isdir())):
                    raise BackupError('invalid member in the Platform deploy backup')
                seen.add(path)
                if not path.parts or path == PurePosixPath('pg_wal'):
                    if not member.isdir():
                        raise BackupError('invalid directory in the Platform deploy backup')
                    continue
                if path == PurePosixPath('backup_manifest'):
                    if not member.isfile():
                        raise BackupError('invalid Platform deploy backup manifest')
                    with snapshot.extractfile(member) as manifest, (source / path.name).open('xb') as out:
                        shutil.copyfileobj(manifest, out)
                    continue
                is_wal = path.parts[0] == 'pg_wal'
                member.name = str(PurePosixPath(*path.parts[1:]) if is_wal else path)
                (wal if is_wal else data).addfile(member, snapshot.extractfile(member) if member.isfile() else None)
        manifest_ranges(source / 'backup_manifest')
        (source / 'SHA256SUMS').write_text(''.join(f'{sha256(source / name)}  {name}\n' for name in PHYSICAL),
                                          encoding='ascii')
        (source / 'backup.info').write_text(f'end_epoch={int(finished.timestamp())}\n', encoding='ascii')
        for file in source.iterdir():
            with file.open('rb') as stream:
                os.fsync(stream.fileno())
        directory = os.open(source, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
        durable_replace(source, destination)


def archived_lineage(group):
    try:
        raw = gzip.decompress((group.directory / group.name).read_bytes())
    except (OSError, EOFError) as error:
        raise BackupError(f'invalid archived history for {group.identity}') from error
    return timeline_lineage(int(group.name[:8], 16), raw)


def needs_recovery_metadata(group):
    return group.kind == 'base' or group.name.endswith('.history.gz')


def recovery_metadata(group):
    if group.kind == 'base':
        return manifest_ranges(group.directory / 'backup_manifest')
    if group.name.endswith('.history.gz'):
        return archived_lineage(group)
    return None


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
    manifest = checksum_bytes(group)
    expected = checksums(group, manifest)
    hashes = payload_hashes(group)
    if any(hashes[name] != digest for name, digest in expected.items()):
        raise ChecksumError(f'plaintext checksum mismatch for {group.identity}')
    hashes[group.checksum] = hashlib.sha256(manifest).hexdigest()
    return hashes


def manifest_hash(group):
    return hashlib.sha256(checksum_bytes(group)).hexdigest() if group.checksum else None


def checksum_bytes(group):
    path = group.directory / group.checksum
    try:
        if not stat.S_ISREG(path.lstat().st_mode):
            raise BackupError(f'missing or invalid file in {group.identity}')
        return path.read_bytes()
    except FileNotFoundError:
        raise ChecksumError(f'missing checksum for {group.identity}') from None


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


def publish(group, plain, receipt, remote, scratch, recipient_path):
    with staged(group, scratch, plain) as copy:
        if group.cluster == 'game' and group.kind != 'wal':
            game_validate(copy)
        archive = copy.directory / 'payload.tar'
        encrypted = copy.directory / 'payload.tar.age'
        with tarfile.open(archive, 'w') as tar:
            for name in copy.names:
                tar.add(copy.directory / name, arcname=name, recursive=False)
        with encrypted.open('wb') as out:
            command(['age', '-R', str(recipient_path), str(archive)],
                    f'age encryption for {group.identity}', stdout=out)
        item = RemoteObject(group.identity, group.stamp, plain, sha256(encrypted))
        # Record the binding before PUT so a crash after PUT still has a trusted receipt.
        receipt.record(item, recovery_metadata(copy), checksum_hash=manifest_hash(copy))
        remote.upload(item, encrypted)
    return item


class Receipts:
    def __init__(self, db):
        self.db = db
        db.execute('CREATE TABLE IF NOT EXISTS receipts (identity TEXT PRIMARY KEY,'
                   ' stamp TEXT NOT NULL, plain TEXT NOT NULL, cipher TEXT NOT NULL)')
        db.execute('CREATE TABLE IF NOT EXISTS recovery_metadata ('
                   ' identity TEXT PRIMARY KEY, plain TEXT NOT NULL, data TEXT NOT NULL)')

        db.execute('CREATE TABLE IF NOT EXISTS checksum_receipts (identity TEXT PRIMARY KEY,'
                   ' plain TEXT NOT NULL, checksum TEXT NOT NULL)')

        db.execute('CREATE TABLE IF NOT EXISTS verified_copies (identity TEXT PRIMARY KEY,'
                   ' stamp TEXT NOT NULL, plain TEXT NOT NULL, cipher TEXT NOT NULL, local_state TEXT)')

    def verified_copy(self, item):
        return self.db.execute(
            'SELECT local_state FROM verified_copies WHERE identity = ? AND stamp = ? AND plain = ? AND cipher = ?',
            item).fetchone()

    def remember_verified_copy(self, item, local_state=None):
        with self.db:
            self.db.execute('INSERT OR REPLACE INTO verified_copies VALUES (?, ?, ?, ?, ?)',
                            (*item, local_state))

    def get(self, identity):
        row = self.db.execute('SELECT * FROM receipts WHERE identity = ?', (identity,)).fetchone()
        return RemoteObject(*row) if row else None

    def snapshot(self):
        return [RemoteObject(*row) for row in
                self.db.execute('SELECT identity, stamp, plain, cipher FROM receipts')]

    def checksum_hash(self, item):
        row = self.db.execute('SELECT checksum FROM checksum_receipts WHERE identity = ? AND plain = ?',
                              (item.identity, item.plain)).fetchone()
        return row[0] if row else None

    def record(self, item, metadata=None, *, checksum_hash=None):
        with self.db:
            self.db.execute('INSERT OR REPLACE INTO receipts VALUES (?, ?, ?, ?)', item)
            if checksum_hash is not None:
                self.db.execute('INSERT OR REPLACE INTO checksum_receipts VALUES (?, ?, ?)',
                                (item.identity, item.plain, checksum_hash))
            if metadata is not None:
                self.db.execute('INSERT OR REPLACE INTO recovery_metadata VALUES (?, ?, ?)',
                                (item.identity, item.plain, json.dumps(metadata)))

    def metadata(self, item):
        if self.get(item.identity) != item:
            return None
        row = self.db.execute('SELECT data FROM recovery_metadata WHERE identity = ? AND plain = ?',
                              (item.identity, item.plain)).fetchone()
        return json.loads(row[0]) if row else None

    def verify(self, identity, plain, inventory, *, destination=None):
        item = inventory.get(identity)
        if item is None:
            raise BackupError(f'backup is missing at destination: {identity}')
        if item.plain != plain or item != self.get(identity):
            prefix = f'{destination} ' if destination else ''
            raise BackupError(f'{prefix}receipt or plaintext checksum mismatch for {identity}')
        return item


def retention(inventory, now, metadata, *, days=35, keep_monthly=True):
    cutoff = now - dt.timedelta(days=days)
    # Compare calendar months, including year boundaries. Recent days are always kept.
    month_floor = now.year * 12 + now.month - 11
    for cluster in CLUSTERS:
        objects = [item for item in inventory.values() if item.identity.startswith(cluster + '/')]
        bases = sorted((item for item in objects if '/base/' in item.identity),
                       key=lambda item: item.stamp, reverse=True)
        # A base on a discarded branch cannot bridge the window, regardless
        # of its completion time. Legacy receipts can lack recovery metadata.
        wal = {item.identity.rsplit('/', 1)[-1]: item for item in objects if '/wal/' in item.identity}
        old = [base for base in bases if parse_stamp(base.stamp) < cutoff]
        ranges = {base: metadata(base) for base in bases}
        tip = max(archive_tip(wal), max((entry[0] for entries in ranges.values()
                                       for entry in entries or ()), default=1))
        history = wal.get(f'{tip:08X}.history.gz')
        lineage = {1: (0, None)} if tip == 1 else {}
        if history is not None:
            lineage = {int(timeline): bounds for timeline, bounds in (metadata(history) or {}).items()}
        anchor = next((base for base in old if ranges[base]
                       and ranges_on_lineage(ranges[base], lineage)), None)
        # Without a proven bridge, keep the physical recovery options. A
        # subsequent run can backfill metadata or establish a newer bridge.
        wal_cutoff = parse_stamp(anchor.identity.rsplit('/', 1)[-1]) if anchor else None
        months = set()
        for base in bases:
            when = parse_stamp(base.stamp)
            month = when.year * 12 + when.month
            monthly = keep_monthly and month >= month_floor and month not in months
            months.add(month)
            if anchor is not None and when < cutoff and base != anchor and not monthly:
                yield base
        for item in objects:
            when = parse_stamp(item.stamp)
            if (('/dump/' in item.identity and when < cutoff)
                    or (wal_cutoff is not None and '/wal/' in item.identity
                        and not item.identity.endswith('.history.gz')
                        and when < wal_cutoff)):
                yield item


def verify_coverage(cluster, kind, inventory, expired, receipts, remote, scratch, *, now, cache):
    prefix = f'{cluster}/{kind}/'
    candidates = sorted((item for item in inventory.values() if item.identity.startswith(prefix)
                         and item.identity not in expired
                         and (kind != 'wal' or re.fullmatch(WAL_SEGMENT, item.identity.removeprefix(prefix)))),
                        key=lambda item: (item.stamp, item.identity), reverse=True)
    cutoff = now - COVERAGE_MAX_AGE[kind]
    for item in candidates:
        if parse_stamp(item.stamp) < cutoff:
            break
        if receipts.get(item.identity) == item:
            if not cache or receipts.verified_copy(item) is None:
                remote.verify(item, scratch)
                if cache:
                    receipts.remember_verified_copy(item)
            return
    message = f'no completed {cluster} {kind} backups found'
    if candidates:
        message += f' and no verified retained {remote.label} coverage within the freshness limit'
    raise BackupError(message)


def local_groups(cluster, root, errors, *, on_missing_checksum):
    groups = {}
    for candidates in (
        wal_groups(cluster, root, on_missing_checksum=on_missing_checksum, errors=errors),
        backup_groups(cluster, root, 'base', errors=errors),
        backup_groups(cluster, root, 'dump', errors=errors),
    ):
        try:
            groups.update((group.identity, group) for group in candidates)
        except FileNotFoundError:
            # A freshly initialized spool may not have this directory yet.
            pass
    return groups


def sync(scratch, receipts, result):
    remote = Remote()
    validate_recipient(config_value('age-recipient'))
    sync_spools(dict.fromkeys(CLUSTERS), remote, CONFIG / 'age-recipient', scratch, receipts, result)


def sync_platform(scratch, receipts, result):
    remote = PlatformRemote()
    recipient = platform_config_path('recipient-file')
    validate_recipient(recipient.read_text().strip())
    roots = {'platform': platform_spool(PLATFORM_CONFIG)}
    inventory = sync_spools(roots, remote, recipient, scratch, receipts, result,
                            verify_local_existing=False,
                            days=PLATFORM_RETENTION_DAYS, keep_monthly=False)
    wal = [parse_stamp(item.stamp) for item in inventory.values()
           if re.fullmatch(rf'platform/wal/{WAL_SEGMENT}', item.identity)]
    if not wal:
        raise BackupError('no completed Platform WAL segments at destination')
    result['latest_archived_wal_at'] = max(wal).isoformat()
    result['rpo_seconds'] = PLATFORM_RPO_SECONDS


def validate_recipient(recipient):
    if not re.fullmatch(r'age1[023456789acdefghjklmnpqrstuvwxyz]{58}', recipient):
        raise BackupError('recipient file must contain one native age public key')
    if not shutil.which('age'):
        raise BackupError('age is required to encrypt off-site backups')


def sync_spools(roots, remote, recipient, scratch, receipts, result,
                *, verify_local_existing=True, **retention_options):
    paths = remote.list_paths()
    now = dt.datetime.now(UTC)
    groups = {}
    inventories = {}
    failures = {cluster: [] for cluster in roots}
    missing_checksums = set()

    def require_wal_receipt(identity):
        missing_checksums.add(identity)
        if receipts.get(identity) is None:
            raise BackupError(f'missing checksum for {identity} and no R2 receipt')

    for cluster, root in roots.items():
        errors = failures[cluster]
        with collect_failure(errors, f'{cluster} {remote.label} inventory'):
            inventories[cluster] = remote_inventory(paths, cluster, remote.label)
        with collect_failure(errors, f'{cluster} spool inventory'):
            if root is None:
                root = cluster_spool(cluster)
            groups[cluster] = local_groups(cluster, root, errors, on_missing_checksum=require_wal_receipt)
    inventory_errors = cluster_errors(failures)
    if inventory_errors:
        result['inventory_errors'] = inventory_errors
    if missing_checksums:
        result['missing_wal_checksums'] = sorted(missing_checksums)
        for identity in result['missing_wal_checksums']:
            print(f'offsite-backup: missing checksum for {identity}', file=sys.stderr)
    result['uploaded'] = dict.fromkeys(roots, 0)
    result['deleted'] = 0
    inventory = {}
    for cluster in roots:
        if cluster not in inventories:
            continue
        if cluster in groups:
            # One cluster's failure must not stop the other cluster's copy.
            with collect_failure(failures[cluster], f'{cluster} off-site backup'):
                sync_cluster(cluster, groups[cluster], inventories[cluster], remote, recipient,
                             scratch, receipts, result, failures[cluster], now=now,
                             verify_local_existing=verify_local_existing,
                             retention_options=retention_options)
        inventory.update(inventories[cluster])
    require_cluster_success(result, failures)
    return inventory


def sync_cluster(cluster, groups, inventory, remote, recipient, scratch, receipts, result, errors,
                 *, now, verify_local_existing, retention_options):
    projected = {
        identity: receipts.get(identity) or RemoteObject(identity, group.stamp, '', '')
        for identity, group in groups.items()
    }
    projected.update(inventory)
    expired = {item.identity for item in retention(projected, now, receipts.metadata, **retention_options)}
    dump_coverage_errors = []
    for kind in ('wal', 'base', 'dump'):
        if any(group.kind == kind and group.identity not in expired
               and (kind != 'wal' or re.fullmatch(WAL_SEGMENT, group.name)) for group in groups.values()):
            continue
        result.setdefault('missing_local_types', []).append(f'{cluster}/{kind}')
        coverage_errors = dump_coverage_errors if kind == 'dump' else errors
        with collect_failure(coverage_errors, f'{cluster} {kind} coverage'):
            verify_coverage(cluster, kind, inventory, expired, receipts, remote, scratch,
                            now=now, cache=not verify_local_existing)
    errors.extend(dump_coverage_errors)
    if errors:
        result.setdefault('inventory_errors', {}).update(cluster_errors({cluster: errors}))
    if dump_coverage_errors and not any(receipts.get(item.identity) == item for item in inventory.values()):
        return
    for group in groups.values():
        if group.identity in expired:
            continue
        with collect_failure(errors, f'publication of {group.identity}'):
            publish_group(group, inventory, remote, recipient, scratch, receipts, result,
                          verify_local_existing)
    # Every deletion in this cluster requires complete inputs and a trusted receipt.
    if errors:
        return
    deletions = list(retention(inventory, now, receipts.metadata, **retention_options))
    for item in deletions:
        receipts.verify(item.identity, item.plain, inventory)
    for item in deletions:
        remote.delete(item)
        result['deleted'] += 1
        del inventory[item.identity]


def local_artifact_state(group):
    """Identify unchanged files in the immutable spool without hashing their contents."""
    files = []
    for name in group.names:
        try:
            info = (group.directory / name).lstat()
        except FileNotFoundError:
            if name != group.checksum:
                return None
            files.append(None)
        else:
            if not stat.S_ISREG(info.st_mode):
                return None
            files.append((info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns))
    return json.dumps(files)


def publish_group(group, inventory, remote, recipient, scratch, receipts, result,
                  verify_local_existing):
    previous = receipts.get(group.identity)
    try:
        # The frequent Platform job can skip re-reading immutable payloads when
        # their checksum manifest is unchanged and recovery metadata is present.
        if not verify_local_existing and previous and group.identity in inventory:
            item = receipts.verify(group.identity, previous.plain, inventory)
            cached = receipts.verified_copy(item)
            if cached and cached[0] is not None and cached[0] == local_artifact_state(group):
                result.setdefault('damaged_local_artifacts', {})[group.identity] = 'previously verified checksum damage'
                return
            if manifest_hash(group) == receipts.checksum_hash(item) and (
                    not needs_recovery_metadata(group) or receipts.metadata(item) is not None):
                return
        hashes = verified_hashes(group)
    except ChecksumError as error:
        result.setdefault('damaged_local_artifacts', {})[group.identity] = str(error)
        if previous is None:
            raise BackupError(f'{error} and no {remote.label} receipt') from None
        local_state = local_artifact_state(group) if not verify_local_existing else None
        plain = fingerprint_without_checksum(group, receipts.checksum_hash(previous))
        if plain != previous.plain:
            raise BackupError(f'published plaintext changed for {group.identity}') from None
        # A receipt is recorded before upload, so also check the remote bytes.
        item = receipts.verify(group.identity, plain, inventory)
        if verify_local_existing or receipts.verified_copy(item) is None:
            remote.verify(item, scratch)
        if not verify_local_existing:
            if local_state is not None and local_state != local_artifact_state(group):
                local_state = None
            receipts.remember_verified_copy(item, local_state)
        return
    plain = fingerprint_hashes(hashes)
    if previous and previous.plain != plain:
        raise BackupError(f'published plaintext changed for {group.identity}')
    if group.identity in inventory:
        item = receipts.verify(group.identity, plain, inventory)
        if needs_recovery_metadata(group) and receipts.metadata(item) is None:
            with staged(group, scratch, plain) as copy:
                receipts.record(item, recovery_metadata(copy), checksum_hash=hashes.get(group.checksum))
        elif group.checksum and receipts.checksum_hash(item) is None:
            receipts.record(item, checksum_hash=hashes[group.checksum])
    else:
        inventory[group.identity] = publish(group, plain, receipts, remote, scratch, recipient)
        result['uploaded'][group.cluster] += 1


def interrupted(_signal, _frame):
    raise BackupInterrupted('backup job interrupted')


def run_job(name, operation, *, state=None, lock_name='lock'):
    state = STATE if state is None else state
    os.umask(0o077)
    signal.signal(signal.SIGTERM, interrupted)
    result = {'ok': False, 'started_at': dt.datetime.now(UTC).isoformat()}
    try:
        state.mkdir(mode=0o700, parents=True, exist_ok=True)
        with (state / lock_name).open('a') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with tempfile.TemporaryDirectory(prefix=name + '-', dir=state) as directory:
                with contextlib.closing(sqlite3.connect(state / 'receipts.sqlite3')) as db:
                    operation(Path(directory), Receipts(db), result)
        result['ok'] = True
    except (BackupError, BackupInterrupted) as error:
        result['error'] = str(error)
    except (Exception, KeyboardInterrupt) as error:
        result['error'] = f'job failed ({type(error).__name__})'
    result['finished_at'] = dt.datetime.now(UTC).isoformat()
    try:
        with tempfile.NamedTemporaryFile(mode='w', dir=state, delete=False) as status:
            pending = Path(status.name)
            json.dump(result, status, indent=2)
            status.write('\n')
        try:
            pending.replace(state / f'{name}.json')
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


def check_base(args):
    parser = argparse.ArgumentParser(description='Check a verified base against an explicit PostgreSQL timeline')
    parser.add_argument('command', choices=['check-base'])
    parser.add_argument('--timeline', type=int, required=True)
    parser.add_argument('--history', type=Path, help='verified, uncompressed target timeline history')
    parser.add_argument('base', type=Path, help='directory containing the verified backup_manifest')
    options = parser.parse_args(args)
    if not 0 < options.timeline <= 0xFFFFFFFF or (options.timeline > 1) != (options.history is not None):
        parser.error('timeline 1 needs no history, and later timelines require --history')
    try:
        lineage = {1: (0, None)}
        if options.history is not None:
            if options.history.name != f'{options.timeline:08X}.history':
                raise BackupError('history filename does not match the target timeline')
            lineage = timeline_lineage(options.timeline, options.history.read_bytes())
        if not ranges_on_lineage(manifest_ranges(options.base / 'backup_manifest'), lineage):
            print('base is incompatible with the target timeline', file=sys.stderr)
            return 1
    except (BackupError, OSError) as error:
        print(error, file=sys.stderr)
        return 2
    print('base is compatible with the target timeline')
    return 0


if __name__ == '__main__':
    if sys.argv[1:2] == ['check-base']:
        sys.exit(check_base(sys.argv[1:]))
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--platform', action='store_true', help='copy the configured Platform spool')
    args = parser.parse_args()
    if args.platform:
        sys.exit(run_job('offsite-backup', sync_platform, state=PLATFORM_STATE))
    sys.exit(run_job('offsite-backup', sync))
