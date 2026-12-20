#!/usr/bin/env bash
# Prepare application roles against an independently provisioned Rust database.
set -euo pipefail
umask 077
[[ $EUID == 0 ]] || { echo 'Run as root.' >&2; exit 1; }
SOURCE=${1:?Pass the absolute reviewed Platform checkout path}
ROOT=/opt/oteryn-oracle
[[ -f "$SOURCE/portal-rs/Dockerfile" && -f "$SOURCE/deploy/oracle/public-platform.compose.yml" ]]
# Operator supplies separate application and schema-owner PostgreSQL credentials.
# Never generate Laravel settings, copy secrets into an image, or reset storage.
for file in platform.env platform-migrate.env; do
    [[ ! -L "$ROOT/$file" && $(stat -c '%u %a' "$ROOT/$file") == '0 600' ]] \
        || { echo "Missing or unsafe $file." >&2; exit 1; }
done
[[ -d "$ROOT/platform-secrets" && -f "$ROOT/platform-secrets/gateway-token" \
    && -f "$ROOT/platform-secrets/gateway-token.sha256" ]]
# Keep another prepare from deciding this is a first install while we start the roles.
exec 9>>"$ROOT/prepare-platform.lock"
flock -n 9 || { echo 'Another Platform prepare is running.' >&2; exit 1; }
bash "$SOURCE/deploy/oracle/prepare-platform-witness.sh"
docker network inspect oteryn-oracle_private >/dev/null
export OTERYN_ORACLE_FIRST_INSTALL=0
compose=(docker compose --env-file "$ROOT/platform.env" -f "$SOURCE/deploy/oracle/public-platform.compose.yml")
"${compose[@]}" config --quiet
# Use the web service's files and runtime user without claiming its fixed IP.
"${compose[@]}" -f - run --rm -T --no-deps platform check-image <<'COMPOSE'
services:
  platform:
    networks: !reset []
    network_mode: none
COMPOSE
# The worker uses the application environment and a dynamic IP.
python3 "$SOURCE/deploy/oracle/maintenance.py" worker "${compose[@]}"
installed=$("${compose[@]}" ps --all --quiet platform)
preflight=check-signup-legal-upgrade
if [[ -n "$installed" ]]; then
    preflight=check-signup-legal
else
    OTERYN_ORACLE_FIRST_INSTALL=1
fi
"${compose[@]}" run --rm -T --no-deps worker "$preflight"
"${compose[@]}" stop platform worker
"${compose[@]}" run --rm -T --no-deps migrate
OTERYN_ORACLE_FIRST_INSTALL=0
"${compose[@]}" up -d --no-deps platform worker gateway
"${compose[@]}" ps
