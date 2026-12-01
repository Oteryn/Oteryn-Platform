#!/bin/bash
# archive_command of the Game PostgreSQL server (game-db.compose.yml). postgresql.conf runs it as
#   archive_command = '/bin/bash /etc/oteryn/archive-wal.sh "%p" "%f" && test -s <spool>/wal/%f.gz'
# as the postgres user with the data directory as working directory. It copies one finished WAL file into
# the spool (the game_backup volume, outside game_data) as <name>.gz plus <name>.gz.sha256.
# Restored from the retired Synology deployment (legacy/deploy/synology/postgres at 2d45732c^).
#
# Exit 0 only when the file is durably in the spool: PostgreSQL then may recycle the segment. Any other
# exit keeps the segment in pg_wal and the archiver retries it. Never overwrites a different archived file.
set -euo pipefail
umask 077
export LC_ALL=C

# The whole script is one function, called on the last line: bash parses it completely before running
# any of it, so a copy truncated while a deploy replaces it fails instead of running a prefix.
main() {
    spool="${OTERYN_BACKUP_SPOOL:-/var/lib/oteryn-postgres-backup}"
    min_free_mb="${OTERYN_ARCHIVE_MIN_FREE_MB:-256}"

    fail() {
        printf 'oteryn-archive-wal: %s\n' "$*" >&2
        exit 1
    }

    [[ $# -eq 2 ]] || fail "usage: archive-wal.sh <%p> <%f>"
    source_path="$1"
    name="$2"
    [[ "$name" =~ ^[0-9A-F]{24}(\.partial|\.[0-9A-F]{8}\.backup)?$|^[0-9A-F]{8}\.history$ ]] \
        || fail "refusing an unexpected WAL file name: $name"
    [[ -f "$source_path" ]] || fail "source $source_path does not exist"
    [[ "$min_free_mb" =~ ^[0-9]{1,7}$ ]] || fail "OTERYN_ARCHIVE_MIN_FREE_MB must be a decimal integer of at most seven digits"
    min_free_mb=$((10#$min_free_mb))

    dir="$spool/wal"
    # prepare-game.sh prepares the spool; until then archiving fails and retries.
    [[ -d "$dir" && -w "$dir" ]] || fail "spool $dir is not prepared (run prepare-game.sh)"

    target="$dir/$name.gz"
    checksum="$target.sha256"
    if [[ -e "$target" || -L "$target" ]]; then
        # PostgreSQL still has the source when it retries after publication.
        if [[ ! -f "$target" || -L "$target" ]] || ! gzip -dc -- "$target" | cmp -s -- - "$source_path"; then
            fail "$name is already archived with different content; refusing to overwrite it"
        fi
        if [[ -L "$checksum" || ( -e "$checksum" && ! -f "$checksum" ) ]]; then
            fail "unsafe checksum path for $name"
        fi
        digest="$(sha256sum < "$target")"
        expected="${digest%% *}  $name.gz"
        if ! cmp -s -- "$checksum" <(printf '%s\n' "$expected"); then
            pending="$(mktemp -- "$dir/.$name.sha256.tmp.XXXXXXXX")"
            trap 'rm -f -- "$pending"' EXIT
            printf '%s\n' "$expected" > "$pending"
            sync -- "$pending"
            mv -fT -- "$pending" "$checksum"
            trap - EXIT
        fi
        sync -- "$checksum" "$target" "$dir" || fail "cannot sync the archived $name"
        exit 0
    fi

    # The free-space floor guards new WAL writes. A retry needs at most one checksum file.
    free_kb="$(df -Pk -- "$dir" | awk 'NR == 2 { print $4 }')"
    [[ "$free_kb" =~ ^[0-9]+$ ]] || fail "cannot read the free space of $dir"
    (( free_kb >= min_free_mb * 1024 )) || fail "spool free space $((free_kb / 1024)) MiB is below ${min_free_mb} MiB"

    tmp="$dir/.$name.gz.tmp.$$"
    trap 'rm -f -- "$tmp" "$tmp.sha256"' EXIT
    gzip -c -6 -- "$source_path" > "$tmp"
    digest="$(sha256sum < "$tmp")"
    printf '%s  %s\n' "${digest%% *}" "$name.gz" > "$tmp.sha256"
    sync -- "$tmp" "$tmp.sha256"
    # Checksum first: a data file never exists without its checksum (restore-wal.sh refuses one that does).
    mv -fT -- "$tmp.sha256" "$checksum"
    mv -T -- "$tmp" "$target"
    sync -- "$dir"
    trap - EXIT
}

main "$@"
