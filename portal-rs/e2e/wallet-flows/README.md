# Player wallet flows

Use the disposable PostgreSQL 18.6 and preinstalled Chromium setup in the
[browser harness README](../README.md). From `portal-rs/e2e`, start the stock
launcher with one native sandbox package and a disposable refund signing key.

```sh
export PORTAL_COIN_PACKAGES='[{"id":"019a0000-0000-7000-8000-000000003001","title":"Wallet flow coins","coins":1234,"price":{"minor_units":250,"currency":"PLN","exponent":2},"valid_for_seconds":120}]'
export PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET="$(openssl rand -hex 32)"
export OTERYN_COIN_MATURITY_ENABLED=true
export OTERYN_COIN_OP_AUTH_ENABLED=true
export OTERYN_WALLET_SENSITIVE_HOLD_HOURS=24
export PORTAL_GAME_RESTORE_NOTICE_ENABLED=false
export PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY=oteryn-platform-e2e
export PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY=store.wallet.e2e.oteryn.test
export PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS='["PREMIUM_TIME"]'
export PORTAL_LCFA_INTERNAL_IDENTITY=roster.wallet.e2e.oteryn.test
export PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_ENABLED=true
export PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_MTLS_CLIENT_IDENTITY=premium.wallet.e2e.oteryn.test
export PLATFORM_BUILD_REVISION=0000000000000000000000000000000000000000
node local.mjs
```

The restore switch lets the isolated outbox harness enable Store delivery on
its private listener. The Store settings qualify the primary browser purchase
adapter with synthetic authority and the Premium Time fixture.

If the stock launcher's feature scan enables Turnstile and startup requires
keys, pass a local executable wrapper as `PORTAL_E2E_BINARY`. Build the portal
first, then point the wrapper at that exact binary. This wallet profile uses
the built-in identity flows and the local mail sink.

```sh
wallet_binary=/absolute/path/to/target/debug/oteryn-portal
wallet_wrapper="$(mktemp /tmp/wallet-portal.XXXXXX)"
cat > "$wallet_wrapper" <<EOF
#!/bin/sh
export OTERYN_TURNSTILE_ENABLED=false
exec "$wallet_binary" "\$@"
EOF
chmod 700 "$wallet_wrapper"
PORTAL_E2E_BINARY="$wallet_wrapper" node local.mjs
```
In a second shell, use the scratch path printed by the
launcher. This command runs the four locale and viewport projects.

```sh
CHROMIUM_PATH=/usr/bin/chromium node run.mjs /absolute/scratch/env.json test --config wallet-flows/playwright.config.mjs
```

The suite uses real browser checkout, PostgreSQL wallet entries, the local mail
sink, and the existing Bazaar and Store Game fixture producers. The Store
delivery case uses the outbox harness database. Keep the launcher environment,
mail, traces, and screenshots local.

The refund tests pair an actual sandbox checkout with a retained debit fixture
on its purchase lot. Another eligible credit puts the aggregate balance above
the requested refund and proves that eligibility comes from the paid order's
unspent coins. The expiry case submits a due copy of the usual recurring job
to the real worker after aging two unpaid orders on opposite sides of 24 hours.

The Stripe cases start a loopback copy of the same server and worker in Stripe
test mode using the launcher's database and HTTPS proxy helper. They start at
the persisted checkout boundary and use synthetic, signed sandbox events to
exercise recovery, partial reversal, and capture-time maturity. Session
creation over Stripe's remote API is covered separately by the existing Rust
transport fixture. The browser tests need no Stripe account or external key.
