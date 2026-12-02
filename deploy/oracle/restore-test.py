#!/usr/bin/env python3
"""Run PostgreSQL PITR checks on an isolated scratch database."""
import argparse
import datetime as dt
import gzip
import importlib.util
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import uuid

spec = importlib.util.spec_from_file_location('offsite_backup', Path(__file__).with_name('offsite-backup.py'))
backup = importlib.util.module_from_spec(spec)
spec.loader.exec_module(backup)

DATA = '/var/lib/postgresql/drill'
RESTORE_WAL = r'''#!/bin/bash
set -eu
name="$1.gz"
file="/var/lib/postgresql/wal/$name"
test -d /var/lib/postgresql/wal || exit 199
test -f "$file" || exit 1
(
    cd /var/lib/postgresql/wal
    expected="$(sha256sum -- "$name")"
    test "$(cat -- "$name.sha256")" = "$expected"
) || exit 199
gzip -dc -- "$file" > "$2" || exit 199
printf '%s\n' "$name" >> /var/lib/postgresql/replayed || exit 199
'''

CONFIG = '''
listen_addresses = ''
unix_socket_directories = '/tmp'
hba_file = '/var/lib/postgresql/drill-hba.conf'
ident_file = '/var/lib/postgresql/drill-ident.conf'
ssl = off
archive_mode = off
hot_standby = off
logging_collector = off
restore_command = '/bin/bash /var/lib/postgresql/restore-wal.sh "%f" "%p"'
recovery_target_time = '{target}'
recovery_target_timeline = '{timeline}'
recovery_target_action = 'promote'
'''
SETUP = backup.UNPACK_BASE + '''
# Discard server-local settings only after validating the unchanged base.
rm -f standby.signal postmaster.pid
: > postgresql.auto.conf
touch recovery.signal
cp /input/drill*.conf /input/restore-wal.sh /var/lib/postgresql/
cp -r /input/wal /var/lib/postgresql/
chown -R postgres:postgres /var/lib/postgresql/wal .
chown postgres:postgres /var/lib/postgresql/drill*.conf /var/lib/postgresql/restore-wal.sh
'''
WAIT_PROMOTION = '''
while ! pg_isready -q -h /tmp -d "$1" -U "$2"; do
    pg_ctl -D /var/lib/postgresql/drill status >/dev/null
    test "$SECONDS" -lt 1750
    sleep 1
done
'''


def parse_lsn(value):
    if not re.fullmatch(r'[0-9A-Fa-f]{1,8}/[0-9A-Fa-f]{1,8}', value):
        raise ValueError('invalid WAL location')
    high, low = value.split('/')
    return (int(high, 16) << 32) | int(low, 16)


def timeline_lineage(tip, path):
    lineage = {}
    previous, start = 0, 0
    try:
        with gzip.open(path, 'rt', encoding='ascii', errors='replace') as history:
            for line in history:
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
    except (OSError, EOFError, ValueError, IndexError) as error:
        raise backup.BackupError(f'invalid timeline history {path.name}') from error
    lineage[tip] = (start, None)
    return lineage


def base_on_lineage(group, lineage):
    # The manifest covers all the WAL required to make the base consistent.
    # A checkpoint before a fork is insufficient if the backup runs past it.
    try:
        ranges = json.loads((group.directory / 'backup_manifest').read_bytes())['WAL-Ranges']
        if not isinstance(ranges, list) or not ranges:
            raise ValueError('missing WAL ranges')
        compatible = True
        for entry in ranges:
            timeline = entry['Timeline']
            start, end = parse_lsn(entry['Start-LSN']), parse_lsn(entry['End-LSN'])
            if type(timeline) is not int or not 0 < timeline <= 0xFFFFFFFF or not start < end:
                raise ValueError('invalid manifest WAL range')
            lower, upper = lineage.get(timeline, (None, None))
            compatible &= lower is not None and lower <= start and (upper is None or end <= upper)
        return compatible
    except (OSError, ValueError, TypeError, KeyError) as error:
        raise backup.BackupError(f'invalid backup manifest WAL ranges for {group.identity}') from error


def newest_base(cluster, root, target, lineage):
    candidates = [group for group in backup.backup_groups(cluster, root, 'base')
                  if backup.backup_end(group) < target]
    for group in sorted(candidates, key=lambda group: (group.stamp, group.name), reverse=True):
        if base_on_lineage(group, lineage):
            return group
    raise backup.BackupError(f'no compatible completed {cluster} base backup before the restore target')


def start_wal(group):
    with tarfile.open(group.directory / 'base.tar.gz', 'r:gz') as tar:
        with tar.extractfile('backup_label') as label:
            match = re.search(rb'^START WAL LOCATION: .* \(file ([0-9A-F]{24})\)', label.read(), re.M)
    if not match:
        raise backup.BackupError(f'missing start WAL in {group.identity}')
    return match[1].decode('ascii')


def stage_wal(archive, scratch, first):
    wal = scratch / 'wal'
    wal.mkdir()
    staged = {}
    for group in archive.values():
        if not group.name.endswith('.history.gz') and group.name[8:24] < first[8:]:
            continue
        for name in group.names:
            shutil.copyfile(group.directory / name, wal / name)
        staged[group.name] = group._replace(directory=wal)
    return staged


def quoted_relation(name):
    if not isinstance(name, str) or not re.fullmatch(r'[a-z_][a-z_0-9]*\.[a-z_][a-z_0-9]*', name):
        raise backup.BackupError('invalid schema-qualified Game probe relation')
    return '.'.join(f'"{part}"' for part in name.split('.'))


def probes(cluster):
    if cluster == 'platform':
        tables = ['public.accounts', 'public.account_characters']
        migration = 'public._sqlx_migrations'
    else:
        tables = ['admin_read.characters']
        migration = 'public._sqlx_migrations'
        if (backup.CONFIG / 'game-probes.json').exists():
            config = json.loads(backup.config_value('game-probes.json'))
            tables, migration = config['tables'], config['migrations']
            if not isinstance(tables, list) or not tables or len(tables) != len(set(tables)):
                raise backup.BackupError('invalid Game probe table list')
    counts = [f'(SELECT count(*) FROM {quoted_relation(table)})' for table in tables]
    latest = f'SELECT max(version) FROM {quoted_relation(migration)}'
    if migration.endswith('._sqlx_migrations'):
        latest += ' WHERE success'
    sql = 'SELECT pg_is_in_recovery(), ' + ', '.join([*counts, f'({latest})'])
    return tables, sql


def docker(*args, label, stdout=subprocess.DEVNULL):
    return backup.command(['docker', *args], label, stdout=stdout)


def probe_connection(cluster):
    if cluster != 'platform':
        return 'oteryn_game', 'postgres'
    options = {'platform-database': 'portal', 'platform-role': 'oteryn_portal'}
    for name in options:
        config = backup.CONFIG / name
        if config.exists() or config.is_symlink():
            options[name] = backup.config_value(name)
            if not re.fullmatch(r'[A-Za-z_][A-Za-z0-9_]{0,62}', options[name]):
                raise backup.BackupError(f'invalid Platform drill {name}')
    return options['platform-database'], options['platform-role']


def sql_check(container, cluster, connection=None):
    database, role = connection or probe_connection(cluster)
    tables, sql = probes(cluster)
    raw = docker('exec', '--user', 'postgres', container, 'psql', '-XAt',
                 '-v', 'ON_ERROR_STOP=1', '-h', '/tmp', '-U', role, '-d', database, '-c', sql,
                 label=f'{cluster} SQL sanity queries', stdout=subprocess.PIPE)
    fields = raw.decode('ascii').strip().split('|')
    if (len(fields) != len(tables) + 2 or fields[0] != 'f'
            or not all(re.fullmatch(r'[0-9]+', field) for field in fields[1:])
            or int(fields[-1]) <= 0):
        raise backup.BackupError(f'{cluster} did not promote or has invalid sanity results')
    return {'row_counts': dict(zip(tables, map(int, fields[1:-1]))),
            'latest_migration': int(fields[-1])}


def recover(cluster, source, target, timeline='latest', *, database=None, role=None):
    if database is None or role is None:
        database, role = probe_connection(cluster)
    name = f'oteryn-restore-test-{uuid.uuid4().hex}'
    (source / 'drill.conf').write_text(CONFIG.format(target=target.isoformat(), timeline=timeline))
    (source / 'drill-hba.conf').write_text(f'local "{database}" "{role}" peer map=drill\n')
    (source / 'drill-ident.conf').write_text(f'drill postgres "{role}"\n')
    (source / 'restore-wal.sh').write_text(RESTORE_WAL)
    try:
        docker('run', '-d', '--rm', '--network', 'none', '--log-driver', 'none', '--name', name,
               '--mount', 'type=volume,dst=/var/lib/postgresql',
               '--mount', f'type=bind,src={source},dst=/input,readonly',
               '--entrypoint', 'sleep', backup.IMAGE, 'infinity',
               label=f'{cluster} scratch container start')
        docker('exec', name, 'bash', '-ec', SETUP, label=f'{cluster} unpack and pg_verifybackup')
        docker('exec', '--user', 'postgres', name, 'pg_ctl', '-D', DATA, '-w', '-t', '1750',
               '-l', '/var/lib/postgresql/postgres.log',
               '-o', '-c config_file=/var/lib/postgresql/drill.conf', 'start',
               label=f'{cluster} PITR to target')
        # pg_ctl can report startup before the server finishes recovery.
        docker('exec', '--user', 'postgres', name, 'bash', '-ec', WAIT_PROMOTION, '--', database, role,
               label=f'{cluster} PITR to target')
        result = sql_check(name, cluster, (database, role))
        raw = docker('exec', name, 'cat', '/var/lib/postgresql/replayed',
                     label=f'{cluster} WAL replay record', stdout=subprocess.PIPE)
        return result, sorted(set(raw.decode('ascii').splitlines()))
    finally:
        remaining = docker('container', 'ls', '-aq', '--filter', f'name=^/{name}$',
                           label='scratch container cleanup lookup', stdout=subprocess.PIPE)
        if remaining.strip():
            docker('rm', '--force', '--volumes', name, label='scratch container and volume cleanup')


def drill(scratch, receipts, result):
    target = dt.datetime.fromisoformat(result['started_at']) - dt.timedelta(minutes=10)
    result['target_time'] = target.isoformat()
    remote = backup.Remote()
    inventory = remote.inventory()
    clusters = result['clusters'] = {}
    for cluster, root in backup.spools().items():
        archive = {group.name: group for group in backup.wal_groups(cluster, root)}
        # Select the target timeline independently of any candidate base.
        timeline = max((int(name[:8], 16) for name in archive), default=1)
        lineage = {1: (0, None)}
        if timeline > 1:
            history = archive.get(f'{timeline:08X}.history.gz')
            if history is None:
                raise backup.BackupError(f'missing {cluster} timeline {timeline} history')
            plain = backup.fingerprint(history)
            item = receipts.verify(history.identity, plain, inventory, destination='R2')
            remote.verify(item, scratch)
            with backup.staged(history, scratch, plain) as copy:
                lineage = timeline_lineage(timeline, copy.directory / copy.name)
        group = newest_base(cluster, root, target, lineage)
        plain = backup.fingerprint(group)
        base = receipts.verify(group.identity, plain, inventory, destination='R2')
        remote.verify(base, scratch)
        with backup.staged(group, scratch, plain) as source:
            if not base_on_lineage(source, lineage):
                raise backup.BackupError(f'incompatible staged base backup {group.identity}')
            wal = stage_wal(archive, source.directory, start_wal(source))
            checks, replayed = recover(cluster, source.directory, target, timeline)
            require_wal_replay(cluster, replayed)
            for name in replayed:
                group_wal = wal[name]
                item = receipts.verify(group_wal.identity, backup.fingerprint(group_wal), inventory,
                                       destination='R2')
                remote.verify(item, scratch)
        clusters[cluster] = {'base': group.name, 'remote_wal_objects': len(replayed), **checks}


def require_wal_replay(cluster, replayed):
    # History files alone cannot prove replay of archived WAL beyond the base.
    if not any(re.fullmatch(r'[0-9A-F]{24}\.gz', name) for name in replayed):
        raise backup.BackupError(f'{cluster} reached the target without archived WAL')


def restore_object(remote, item, identity_file, destination, scratch):
    _, kind, name = item.identity.split('/')
    names = (name, name + '.sha256') if kind == 'wal' else backup.PLATFORM_FILES[kind]
    with tempfile.TemporaryDirectory(dir=scratch) as work:
        work = Path(work)
        encrypted = work / 'payload.tar.age'
        archive = work / 'payload.tar'
        remote.download(item, encrypted)
        with archive.open('wb') as out:
            backup.command(['age', '--decrypt', '-i', str(identity_file), str(encrypted)],
                           f'age decryption for {item.identity}', stdout=out)
        with tarfile.open(archive, 'r:') as tar:
            members = tar.getmembers()
            if ({member.name for member in members} != set(names)
                    or len(members) != len(names) or not all(member.isfile() for member in members)):
                raise backup.BackupError(f'unexpected archive members for {item.identity}')
            for member in members:
                with tar.extractfile(member) as source, (destination / member.name).open('xb') as out:
                    shutil.copyfileobj(source, out)
    group = backup.Group('platform', kind, name, item.stamp, destination, names)
    if backup.fingerprint(group) != item.plain:
        raise backup.BackupError(f'restored plaintext checksum mismatch for {item.identity}')
    return group


def drill_platform(scratch, receipts, result):
    started = time.monotonic()
    target = dt.datetime.fromisoformat(result['started_at']) - dt.timedelta(seconds=backup.PLATFORM_RPO_SECONDS)
    result.update(target_time=target.isoformat(), rpo_seconds=backup.PLATFORM_RPO_SECONDS,
                  rto_seconds=backup.PLATFORM_RTO_SECONDS)
    identity = backup.platform_config_path('identity-file')
    options = {'database': 'portal', 'role': 'oteryn_portal'}
    for name in options:
        if (backup.PLATFORM_CONFIG / name).exists():
            options[name] = backup.config_value(name, backup.PLATFORM_CONFIG)
            if not re.fullmatch(r'[a-zA-Z_][a-zA-Z0-9_]*', options[name]):
                raise backup.BackupError(f'invalid Platform drill {name}')
    remote = backup.PlatformRemote()
    # Bind the drill to one receipt snapshot. The copy job may publish more
    # objects before or during restore, or stop after recording a receipt.
    snapshot = receipts.snapshot()
    inventory = remote.inventory()
    platform = [item for item in snapshot if item.identity.startswith('platform/')
                and inventory.get(item.identity) == item]
    bases = [item for item in platform if item.identity.startswith('platform/base/')
             and backup.parse_stamp(item.stamp) < target]
    dumps = [item for item in platform if item.identity.startswith('platform/dump/')]
    if not bases or not dumps:
        raise backup.BackupError('a completed Platform base before the target and a dump are required')
    base = max(bases, key=lambda item: (item.stamp, item.identity))
    dump = max(dumps, key=lambda item: (item.stamp, item.identity))
    source = scratch / 'input'
    source.mkdir()
    group = restore_object(remote, base, identity, source, scratch)
    first = start_wal(group)
    wal = source / 'wal'
    wal.mkdir()
    for item in platform:
        _, kind, name = item.identity.split('/')
        if kind == 'wal' and (name.endswith('.history.gz') or name[8:24] >= first[8:]):
            restore_object(remote, item, identity, wal, scratch)

    # PostgreSQL fails recovery if the staged WAL cannot reach the configured target.
    checks, replayed = recover('platform', source, target, **options)
    require_wal_replay('platform', replayed)
    dump_dir = scratch / 'dump'
    dump_dir.mkdir()
    restore_object(remote, dump, identity, dump_dir, scratch)
    docker('run', '--rm', '--network', 'none', '--log-driver', 'none',
           '--mount', f'type=bind,src={dump_dir},dst=/input,readonly',
           '--entrypoint', 'pg_restore', backup.IMAGE, '--file=/dev/null',
           '/input/oteryn_platform.dump', label='Platform logical dump validation')

    elapsed = time.monotonic() - started
    result['restore_seconds'] = round(elapsed, 3)
    if elapsed > backup.PLATFORM_RTO_SECONDS:
        raise backup.BackupError('Platform restore exceeded the RTO')
    result['clusters'] = {'platform': {
        'base': group.name, 'dump': dump.identity.rsplit('/', 1)[-1],
        'remote_wal_objects': len(replayed), **checks,
    }}


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--platform', action='store_true', help='recover the Platform copy from off-NAS')
    args = parser.parse_args()
    if args.platform:
        sys.exit(backup.run_job('restore-test', drill_platform, state=backup.PLATFORM_STATE,
                                lock_name='restore.lock'))
    sys.exit(backup.run_job('restore-test', drill))
