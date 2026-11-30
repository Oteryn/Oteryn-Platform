#!/bin/sh
set -eu

binary=$(realpath "${1:?Pass the path to the built oteryn-portal}")
test -x "$binary"
launcher=$(realpath "${0%/*}/../local.mjs")
export PORTAL_E2E_ACCOUNT_TURNSTILE=${PORTAL_E2E_ACCOUNT_TURNSTILE:-off}
export PORTAL_E2E_SCRATCH=${PORTAL_E2E_SCRATCH:-$(mktemp -d)}
PORTAL_E2E_SCRATCH=$(realpath "$PORTAL_E2E_SCRATCH")
export PORTAL_E2E_BINARY="$PORTAL_E2E_SCRATCH/account-portal"
ln -s "$binary" "$PORTAL_E2E_SCRATCH/account-portal-real"

cat > "$PORTAL_E2E_BINARY" <<'WRAPPER'
#!/bin/sh
set -eu

# local.mjs enables discovered flags before invoking the binary.
case "${PORTAL_E2E_ACCOUNT_TURNSTILE:-off}" in
  off)
    export OTERYN_TURNSTILE_ENABLED=false
    unset OTERYN_TURNSTILE_SITE_KEY OTERYN_TURNSTILE_SECRET_KEY
    ;;
  pass|fail)
    export OTERYN_TURNSTILE_ENABLED=true
    export OTERYN_TURNSTILE_SITE_KEY=1x00000000000000000000AA
    if [ "$PORTAL_E2E_ACCOUNT_TURNSTILE" = pass ]; then
      export OTERYN_TURNSTILE_SECRET_KEY=1x0000000000000000000000000000000AA
    else
      export OTERYN_TURNSTILE_SECRET_KEY=2x0000000000000000000000000000000AA
    fi
    ;;
  *)
    echo 'PORTAL_E2E_ACCOUNT_TURNSTILE must be off, pass or fail' >&2
    exit 2
    ;;
esac
exec "${0%/*}/account-portal-real" "$@"
WRAPPER
chmod 700 "$PORTAL_E2E_BINARY"
exec node "$launcher"
