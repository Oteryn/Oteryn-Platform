#!/usr/bin/env bash
# Prepare/migrate the isolated Game store. Never starts an authoritative node.
#
# OTERYN_GAME_IMAGE names the Game CI image already loaded on this host
# (oteryn-game:<40-hex sha>-arm64, from the oteryn-game-image-<sha> artifact).
# An amd64 test host takes the -amd64 image instead.
# Later releases change it only through `actions-deploy.py game deploy-image`;
# on a test host by hand, see README.md, "Test host".
set -euo pipefail
umask 077
IMAGE=${OTERYN_GAME_IMAGE:-}
[[ $IMAGE =~ ^oteryn-game:([0-9a-f]{40})-(arm64|amd64)$ ]] \
    || { echo 'Set OTERYN_GAME_IMAGE=oteryn-game:<40-hex sha>-<arm64 or amd64>.' >&2; exit 2; }
SHA=${BASH_REMATCH[1]}
ARCH=${BASH_REMATCH[2]}
host_arch=$(docker version --format '{{.Server.Arch}}' 2>/dev/null) || host_arch=unknown
[[ $ARCH == "$host_arch" ]] \
    || { echo "OTERYN_GAME_IMAGE is for $ARCH, but the Docker host is $host_arch." >&2; exit 2; }
[[ $EUID == 0 ]] || { echo 'Run as root.' >&2; exit 1; }
SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
ROOT=/opt/oteryn-oracle/game-db
RUNTIME=/opt/oteryn-oracle/game-runtime.compose.yml
read -r arch revision < <(docker image inspect --format \
    '{{.Architecture}} {{index .Config.Labels "org.opencontainers.image.revision"}}' "$IMAGE")
[[ $arch == "$ARCH" && $revision == "$SHA" ]] \
    || { echo 'Game image provenance differs (architecture or revision label).' >&2; exit 1; }
if [[ ! -e $ROOT ]]; then
    python3 "$SCRIPT_DIR/prepare-game-db.py"
fi
[[ -d $ROOT && ! -L $ROOT && $(stat -c '%u %a' "$ROOT") == '0 700' ]] \
    || { echo 'Unsafe Game database directory.' >&2; exit 1; }
for file in config/postgresql.conf config/pg_hba.conf init/10-game-roles.sql migrate.env server/server.key client/ca.crt; do
    [[ -f $ROOT/$file && ! -L $ROOT/$file ]] || { echo "Incomplete Game database configuration: $file" >&2; exit 1; }
done
override=$(mktemp)
trap 'rm -f "$override"' EXIT
printf '{"services": {"migrate": {"image": "%s"}}}\n' "$IMAGE" > "$override"
compose=(docker compose -f "$SCRIPT_DIR/game-db.compose.yml" -f "$override")
"${compose[@]}" config --quiet
docker volume create oteryn-oracle-game_game_backup >/dev/null
docker run --rm --network none \
    --mount type=volume,source=oteryn-oracle-game_game_backup,target=/var/lib/oteryn-postgres-backup \
    --entrypoint bash postgres:18.6@sha256:e3d24f6906d0760bf4da0dae872415391ededefad23fd471c47dc53b0ddf3c42 \
    -ec 'install -d -o postgres -g postgres -m 0700 /var/lib/oteryn-postgres-backup/wal /var/lib/oteryn-postgres-backup/daily'
"${compose[@]}" up -d --wait postgres
# The init script runs only on a new database; an existing one gets the same roles here.
python3 "$SCRIPT_DIR/prepare-game-db.py" ensure-roles
game_sql() {
    "${compose[@]}" exec -T postgres gosu postgres psql -XqAt -v ON_ERROR_STOP=1 -d oteryn_game -c "$1"
}
# Game migrations hand Control-issued objects to oteryn_game_control
# (ALTER ... OWNER TO), which needs Control's CREATE on the schema. Control
# holds it only while migrate runs, whether migrate succeeds or fails.
game_sql 'GRANT CREATE ON SCHEMA public TO oteryn_game_control'
trap 'game_sql "REVOKE CREATE ON SCHEMA public FROM oteryn_game_control"; rm -f "$override"' EXIT
"${compose[@]}" --profile operations run --rm --no-deps migrate
game_sql 'REVOKE CREATE ON SCHEMA public FROM oteryn_game_control'
trap 'rm -f "$override"' EXIT
# First install only: the runtime compose takes the same image on both
# declarations; an installed one is never replaced here.
check_runtime() {
    [[ -f $1 && ! -L $1 && $(stat -c '%u %a' "$1") == "$EUID 600" ]] || return 1
    local image
    image=$(docker compose -f "$1" --profile operations config --no-env-resolution --images | sort -u) || return 1
    [[ $image =~ ^oteryn-game:[0-9a-f]{40}-$ARCH$ ]] &&
        [[ $(grep -cxF "    image: $image" "$1") == 2 ]]
}
if [[ -e $RUNTIME || -L $RUNTIME ]]; then
    check_runtime "$RUNTIME" || { echo 'Invalid installed Game runtime.' >&2; exit 1; }
else
    runtime=$(sed -E "s#^(    image:) oteryn-game:[^ ]+\$#\\1 $IMAGE#" "$SCRIPT_DIR/game-runtime.compose.yml")
    [[ $(grep -cxF "    image: $IMAGE" <<<"$runtime") == 2 ]] \
        || { echo 'Expected exactly Game and ops image declarations.' >&2; exit 1; }
    staged=$(mktemp "$RUNTIME.XXXXXX")
    trap 'rm -f "$override" "$staged"' EXIT
    printf '%s\n' "$runtime" > "$staged"
    check_runtime "$staged"
    ln -T "$staged" "$RUNTIME"
    echo "Installed $RUNTIME for $IMAGE."
fi
echo 'Game database migrated over verify-full TLS; native node startup remains a separate gated operation.'
