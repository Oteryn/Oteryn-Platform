#!/usr/bin/env python3
"""Produce verified physical and logical Portal backups for the offsite spool."""
import datetime as dt
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile

STATE = Path('/opt/oteryn-oracle/state/platform-backup')
CONTAINER = 'oteryn-portal-portal-pg-1'
VOLUME = 'oteryn-oracle_postgres_backup'
MOUNT = Path('/var/lib/oteryn-postgres-backup')
CONNECTION = ('-w', '-h', '/var/run/postgresql', '-U', 'oteryn_portal')
UTC = dt.timezone.utc
FORMAT = '%Y%m%dT%H%M%SZ'
PHYSICAL = ('base.tar.gz', 'pg_wal.tar.gz', 'backup_manifest')
DUMP = ('oteryn_platform.dump', 'oteryn_platform.toc')


class BackupError(Exception):
    pass


def docker(*args, label):
    try:
        return subprocess.run(['docker', *args], check=True, capture_output=True,
                              text=True, errors='replace', timeout=3600).stdout
    except subprocess.CalledProcessError as error:
        message = f'{label} failed (exit {error.returncode})'
        if label == 'pg_basebackup' and any(
            reason in error.stderr.lower() for reason in
            ('pg_hba.conf', 'authentication failed', 'no password supplied')
        ):
            message += (
                ': local replication needs a matching HBA rule such as '
                '"local replication oteryn_portal peer map=portal_backup" '
                '(map OS user postgres to oteryn_portal)'
            )
        raise BackupError(message) from None
    except (OSError, subprocess.TimeoutExpired) as error:
        raise BackupError(f'{label} failed ({type(error).__name__})') from None


def postgres(*args):
    docker('exec', '--user', 'postgres', CONTAINER, *args, label=args[0])


def spool_root():
    mounts = json.loads(docker('inspect', '--format', '{{json .Mounts}}', CONTAINER,
                               label='Platform backup spool lookup'))
    for mount in mounts:
        if (mount.get('Type') == 'volume' and mount.get('Name') == VOLUME
                and mount.get('Destination') == str(MOUNT) and mount.get('RW')):
            root = Path(mount['Source'])
            if root.is_absolute() and root.is_dir():
                return root
    raise BackupError(f'{CONTAINER} needs writable volume {VOLUME} at {MOUNT}')


def physical_backup(directory):
    postgres('pg_basebackup', *CONNECTION, '-D', str(directory),
             '-Ft', '-z', '-X', 'stream', '-c', 'fast', '--no-clean')
    finished = dt.datetime.now(UTC)

    # Verify the manifest against the extracted cluster, including streamed WAL.
    verify = directory / 'verify'
    wal = verify / 'pg_wal'
    postgres('mkdir', '-m', '0700', str(verify))
    postgres('tar', '-xzf', str(directory / PHYSICAL[0]), '-C', str(verify))
    postgres('mkdir', '-p', str(wal))
    postgres('tar', '-xzf', str(directory / PHYSICAL[1]), '-C', str(wal))
    postgres('cp', str(directory / PHYSICAL[2]), str(verify / PHYSICAL[2]))
    postgres('pg_verifybackup', str(verify))
    return finished


def logical_backup(directory):
    dump, toc = (str(directory / name) for name in DUMP)
    postgres('pg_dump', *CONNECTION, '-d', 'portal', '-Fc', '-f', dump)
    finished = dt.datetime.now(UTC)
    postgres('pg_restore', '--list', '--file', toc, dump)
    return finished


def complete(directory, names, marker, finished):
    if {path.name for path in directory.iterdir()} != set(names):
        raise BackupError(f'unexpected payload in {directory.name}')
    with (directory / 'SHA256SUMS').open('w', encoding='ascii') as checksums:
        for name in names:
            digest = hashlib.sha256()
            with (directory / name).open('rb') as stream:
                for block in iter(lambda: stream.read(1024 * 1024), b''):
                    digest.update(block)
            checksums.write(f'{digest.hexdigest()}  {name}\n')
    (directory / marker).write_text(f'end_epoch={int(finished.timestamp())}\n',
                                    encoding='ascii')


def write_status(started, error=None):
    result = {'ok': error is None, 'started_at': started.isoformat(),
              'finished_at': dt.datetime.now(UTC).isoformat(), 'error': error}
    pending = STATE / '.platform-backup.json.partial'
    try:
        pending.write_text(json.dumps(result, indent=2) + '\n', encoding='utf-8')
        pending.replace(STATE / 'platform-backup.json')
    finally:
        pending.unlink(missing_ok=True)


def backup(started):
    root = spool_root()
    stamp = started.strftime(FORMAT)
    base, dump = (root / kind / stamp for kind in ('base', 'dump'))
    for destination in (base, dump):
        destination.parent.mkdir(mode=0o700, exist_ok=True)
        if destination.exists() or destination.is_symlink():
            raise BackupError(f'backup destination already exists: {destination}')

    base_work, dump_work = (
        Path(tempfile.mkdtemp(prefix=f'.{kind}-{stamp}.partial-', dir=root))
        for kind in ('base', 'dump')
    )
    base_mount, dump_mount = (MOUNT / path.name for path in (base_work, dump_work))
    docker('exec', '--user', 'root', CONTAINER, 'chown', 'postgres:postgres',
           str(base_mount), str(dump_mount), label='Platform backup staging ownership')

    base_end = physical_backup(base_mount)
    shutil.rmtree(base_work / 'verify')
    dump_end = logical_backup(dump_mount)
    complete(base_work, PHYSICAL, 'backup.info', base_end)
    complete(dump_work, DUMP, 'dump.info', dump_end)

    # Each group becomes visible in one rename. Roll back if publication fails.
    publication = ((base_work, base), (dump_work, dump))
    try:
        for work, destination in publication:
            work.rename(destination)
        write_status(started)
    except (Exception, KeyboardInterrupt):
        for work, destination in reversed(publication):
            if not work.exists():
                destination.rename(work)
        raise


def interrupted(_signal, _frame):
    raise BackupError('backup job interrupted')


def main():
    os.umask(0o077)
    try:
        STATE.mkdir(mode=0o700, parents=True, exist_ok=True)
        with (STATE / 'lock').open('a') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            started = dt.datetime.now(UTC)
            try:
                backup(started)
            except (Exception, KeyboardInterrupt) as error:
                message = (str(error) if isinstance(error, BackupError)
                           else f'job failed ({type(error).__name__})')
                print(f'platform-backup: {message}', file=sys.stderr)
                write_status(started, message)
                return 1
    except (OSError, BackupError, KeyboardInterrupt) as error:
        print(f'platform-backup: job state unavailable ({type(error).__name__})',
              file=sys.stderr)
        return 1
    print('platform-backup: completed')
    return 0


if __name__ == '__main__':
    signal.signal(signal.SIGTERM, interrupted)
    sys.exit(main())
