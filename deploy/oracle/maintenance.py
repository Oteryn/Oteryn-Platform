"""Host controls for the scheduled Portal deployment window."""

from datetime import datetime
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys
import tempfile
import time
from zoneinfo import ZoneInfo

WINDOW = Path('/run/oteryn-portal-maintenance')
# Until final production the owner wants deploys at any time (2026-12-01). While
# this root-owned file exists the scheduled window is not waited for; the
# backup, maintenance page and rollback still run.
ANYTIME = Path('/opt/oteryn-oracle/maintenance-anytime')
WARSAW = ZoneInfo('Europe/Warsaw')
EDGE = 'oteryn-oracle-edge-edge-1'
MARKER = '/config/portal-maintenance'
BACKUP_TIMEOUT = 300
RESTORE_TIMEOUT = 600
START_TIMEOUT = 60
ARCHIVE_TIMEOUT = 120


def check_worker_rollback_environment(compose, service):
    # Image rollback reuses the retained worker settings with the predecessor binary.
    try:
        config = subprocess.check_output(compose + ['config', '--format', 'json', service],
                                         stderr=subprocess.PIPE, text=True, timeout=15)
        environment = json.loads(config)['services'][service].get('environment', {})
        enabled = environment.get('OTERYN_ACCOUNT_EMAIL_CHANGE')
        sender = environment.get('OTERYN_SMTP_FROM')
    except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError, AttributeError):
        raise ValueError('Could not resolve the retained worker environment') from None
    if enabled == 'true' and not (isinstance(sender, str) and sender.strip()):
        raise ValueError('Set OTERYN_SMTP_FROM in the retained worker environment '
                         'before deploying with OTERYN_ACCOUNT_EMAIL_CHANGE=true')


# Work on the same filesystem as PGDATA. The verified plain backup includes
# the WAL needed to recover to the cut without depending on an archive server.
BACKUP = r'''
umask 077
scratch=$(mktemp -d "${PGDATA%/*}/.portal-backup.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
pg_basebackup -w -h /var/run/postgresql -U "$POSTGRES_USER" \
    -D "$scratch" -Fp -X stream -c fast -P >&2
pg_verifybackup "$scratch" >&2
tar -C "$scratch" -cf - .
'''

# Extract and verify before touching PGDATA. Leave the displaced directory
# available for inspection and keep a verified staging directory if a swap
# fails. The calling process keeps PostgreSQL stopped on any error.
RESTORE = r'''
umask 077
parent=${PGDATA%/*}
scratch=$(mktemp -d "$parent/.portal-restore.XXXXXXXX")
trap 'test -z "$scratch" || rm -rf -- "$scratch"' EXIT
test ! -e "$PGDATA/postmaster.pid"
tar -xf - -C "$scratch"
pg_verifybackup "$scratch" >&2

# Recover only to the end of this online backup. The recovery signal makes
# PostgreSQL fork a timeline, and the streamed WAL suffices for this cut.
backup_timeline=$(sed -n 's/^START TIMELINE: //p' "$scratch/backup_label")
test "$backup_timeline" -ge 1
if test -f "$scratch/postgresql.auto.conf"; then
    cp -p "$scratch/postgresql.auto.conf" "$scratch/.portal-auto.conf"
fi
cat >> "$scratch/postgresql.auto.conf" <<'CONF'

restore_command = '/bin/false'
recovery_target = 'immediate'
recovery_target_timeline = 'current'
recovery_target_action = 'promote'
CONF
touch "$scratch/recovery.signal"

# Carry forward timeline history, including from interrupted/retried restores,
# without allowing recovery to consume any WAL from the discarded cluster.
for history in "$PGDATA"/pg_wal/*.history "$parent"/.portal-displaced.*/pg_wal/*.history; do
    test -f "$history" || continue
    name=${history##*/}
    if test -e "$scratch/pg_wal/$name"; then
        cmp -s "$history" "$scratch/pg_wal/$name"
    else
        cp -p "$history" "$scratch/pg_wal/$name"
    fi
done
printf '%08X\n' "$backup_timeline"
for history in "$scratch"/pg_wal/*.history; do
    test -f "$history" || continue
    name=${history##*/}
    printf '%s\n' "${name%.history}"
done
sync -f "$scratch"
trap - EXIT
if test -e "$PGDATA"; then
    retained=$(mktemp -d "$parent/.portal-displaced.XXXXXXXX")
    rmdir "$retained"
    mv -T -- "$PGDATA" "$retained"
fi
mv -T -- "$scratch" "$PGDATA"
sync -f "$parent"
'''

LOCAL_SQL = r'''
psql -XwAt -v ON_ERROR_STOP=1 -h /var/run/postgresql -U "$POSTGRES_USER" \
    -d "${POSTGRES_DB:-$POSTGRES_USER}" -c "$1"
'''


def window_open():
    if ANYTIME.exists():
        return True
    now = datetime.now(WARSAW)
    try:
        stamp = datetime.fromtimestamp(WINDOW.stat().st_mtime, WARSAW)
    except FileNotFoundError:
        return False
    return now.hour == 4 and now.minute < 5 and now.replace(
        minute=0, second=0, microsecond=0) <= stamp <= now


def await_window():
    # Waiting is bounded so a late or canceled workflow cannot survive until
    # the next day's timer. The caller rechecks workflow identity after waiting.
    if ANYTIME.exists():
        return
    now = datetime.now(WARSAW)
    if not (now.hour == 3 and now.minute >= 15 or now.hour == 4 and now.minute < 5):
        raise ValueError('Platform candidate must be ready for the 04:00 Europe/Warsaw window')
    deadline = time.monotonic() + 50 * 60
    while not window_open():
        now = datetime.now(WARSAW)
        if (now.hour == 4 and now.minute >= 5) or time.monotonic() >= deadline:
            raise ValueError('Platform maintenance timer did not open the window')
        time.sleep(1)


def edge_preflight(run, *, in_maintenance=False):
    command = ['docker', 'exec', EDGE]
    installed = json.loads(run(command + ['sh', '-ec', 'caddy adapt --config /etc/caddy/Caddyfile 2>/dev/null'],
                               output=True, timeout=15))
    active = json.loads(run(command + ['wget', '-qO-', 'http://127.0.0.1:2019/config/'],
                            output=True, timeout=15))
    servers = installed['apps']['http']['servers']
    if active['apps']['http']['servers'] != servers:
        raise ValueError('Caddy does not serve the installed routes')
    hosts = {host for server in servers.values() for route in server.get('routes', [])
             if 'portal-maintenance' in json.dumps(route.get('handle', []))
             for match in route.get('match', []) for host in match.get('host', [])}
    if not {'oteryn.com', 'www.oteryn.com', 'gateway.oteryn.com', 'login.oteryn.com',
            'api.oteryn.com'} <= hosts:
        raise ValueError('Caddy maintenance routes are missing')
    marker_check = 'test -f "$1"' if in_maintenance else 'test ! -e "$1"'
    run(command + ['sh', '-ec', 'test -w /config && ' + marker_check, 'sh', MARKER], timeout=15)


def edge_maintenance(run, enabled):
    # /config is the persistent edge volume. Caddy checks the marker per
    # request, so switching the edge needs no reload or gameplay interruption.
    action = ['touch', MARKER] if enabled else ['rm', '-f', '--', MARKER]
    run(['docker', 'exec', EDGE, *action], timeout=15)


class PostgresRestorePoint:
    def __init__(self, info):
        self.container = info['Id']
        self.image = info['Image']
        self.require_archive = False
        self.data = next((entry[7:] for entry in info['Config']['Env'] if entry.startswith('PGDATA=')), '')
        data = PurePosixPath(self.data)
        mounts = {PurePosixPath(mount['Destination']): mount for mount in info['Mounts']}
        parents = [mount for mount in mounts if mount in data.parents]
        if (not data.is_absolute() or '..' in data.parts or str(data) != self.data
                or len(parents) != 1 or not mounts[parents[0]]['RW']
                or mounts[parents[0]]['Type'] not in ('bind', 'volume')
                or any(mount.is_relative_to(data.parent) for mount in mounts if mount not in parents)):
            raise ValueError('Portal PGDATA must be a directory inside a single retained mount')

    def command(self, *args):
        return ['docker', 'exec', '--user', 'postgres', self.container, *args]

    def sql(self, run, statement):
        return run(self.command('sh', '-ec', LOCAL_SQL, 'sh', statement),
                   output=True, timeout=15).strip()

    def preflight(self, run, *, require_archive=False):
        data = self.sql(run, "SELECT current_setting('data_directory') WHERE "
                        "NOT pg_is_in_recovery() AND NOT EXISTS (SELECT 1 FROM pg_tablespace "
                        "WHERE spcname NOT IN ('pg_default', 'pg_global'))")
        if data != self.data:
            raise ValueError('Portal PostgreSQL must be a primary at PGDATA without custom tablespaces')
        if require_archive and self.sql(run, "SELECT current_setting('archive_mode') <> 'off' AND "
                                        "(current_setting('archive_command') <> '' OR "
                                        "current_setting('archive_library') <> '')") != 't':
            raise ValueError('Portal PostgreSQL must have a configured WAL archive')
        self.require_archive = require_archive
        run(self.command('sh', '-ec', 'test "$(realpath "$PGDATA")" = "$PGDATA" && '
                         'test -w "${PGDATA%/*}" && test -z "$(find "$PGDATA" -type l -print -quit)"'),
            timeout=15)

    def backup(self, path, publish):
        with tempfile.TemporaryDirectory(prefix=path.name + '-', dir=path.parent) as attempt:
            staged = Path(attempt) / 'archive'
            fd = os.open(staged, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(fd, 'wb') as archive:
                subprocess.run(self.command('sh', '-ec', BACKUP), check=True, stdout=archive,
                               stderr=subprocess.PIPE, text=True, timeout=BACKUP_TIMEOUT)
                archive.flush()
                os.fsync(archive.fileno())
            publish(staged, path)

    def restore(self, path, run, inspect):
        run(['docker', 'stop', '--time', '60', self.container], timeout=75)
        if inspect(self.container)['State']['Running']:
            raise ValueError('Portal PostgreSQL is still running')
        with path.open('rb') as archive:
            result = subprocess.run(
                ['docker', 'run', '--rm', '-i', '--network', 'none', '--user', 'postgres',
                 '--volumes-from', self.container, '-e', 'PGDATA=' + self.data,
                 '--entrypoint', 'sh', self.image, '-ec', RESTORE],
                stdin=archive, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                text=True, timeout=RESTORE_TIMEOUT)
        last_timeline = max(int(timeline, 16) for timeline in result.stdout.splitlines())
        run(['docker', 'start', self.container], timeout=30)
        deadline = time.monotonic() + START_TIMEOUT
        while time.monotonic() < deadline:
            try:
                if self.sql(run, 'SELECT NOT pg_is_in_recovery()') == 't':
                    break
            except subprocess.SubprocessError:
                pass
            time.sleep(1)
        else:
            raise ValueError('restored Portal PostgreSQL did not become ready')

        wal = self.sql(run, 'SELECT pg_walfile_name(pg_switch_wal())')
        if not re.fullmatch(r'[0-9A-F]{24}', wal):
            raise ValueError('restored Portal PostgreSQL returned an invalid WAL filename')
        timeline = wal[:8]
        if int(timeline, 16) <= last_timeline:
            raise ValueError('restored Portal PostgreSQL reused a timeline')
        archiving = self.sql(run, 'SHOW archive_mode') != 'off'
        if self.require_archive and not archiving:
            raise ValueError('restored Portal PostgreSQL does not have WAL archiving enabled')
        if archiving:
            self.wait_archived(run, timeline + '.history', wal)

        # Restore the cluster's persistent settings after promotion.
        run(self.command('sh', '-ec', """
            if test -f "$PGDATA/.portal-auto.conf"; then
                mv -f "$PGDATA/.portal-auto.conf" "$PGDATA/postgresql.auto.conf"
            else
                rm -f "$PGDATA/postgresql.auto.conf"
            fi
            sync -f "$PGDATA"
        """), timeout=15)
        if self.sql(run, 'SELECT pg_reload_conf()') != 't':
            raise ValueError('restored Portal PostgreSQL settings did not reload')

    def wait_archived(self, run, history, wal):
        deadline = time.monotonic() + ARCHIVE_TIMEOUT
        while time.monotonic() < deadline:
            archived = self.sql(run, f"""
                SELECT (pg_stat_file('pg_wal/archive_status/{history}.done', true)).size IS NOT NULL
                   AND (pg_stat_file('pg_wal/archive_status/{wal}.done', true)).size IS NOT NULL
            """)
            if archived == 't':
                return
            time.sleep(1)
        raise ValueError('restored Portal PostgreSQL history and WAL did not archive')


if __name__ == '__main__':
    try:
        check_worker_rollback_environment(sys.argv[2:], sys.argv[1])
    except ValueError as error:
        sys.exit(str(error))
