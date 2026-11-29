# Player wallet flows

Use the disposable PostgreSQL 18.6 and preinstalled Chromium setup in the
[browser harness README](../README.md). From `portal-rs/e2e`, start the stock
launcher with one native sandbox package and a disposable refund signing key.

```sh
export PORTAL_COIN_PACKAGES='[{"id":"019a0000-0000-7000-8000-000000003001","title":"Wallet flow coins","coins":1234,"price":{"minor_units":250,"currency":"PLN","exponent":2},"valid_for_seconds":120}]'
export PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET="$(openssl rand -hex 32)"
export OTERYN_WALLET_SENSITIVE_HOLD_HOURS=24
export PORTAL_GAME_RESTORE_NOTICE_ENABLED=false
node local.mjs
```

The last switch lets the isolated outbox harness enable Store delivery on its
private listener. In a second shell, use the scratch path printed by the
launcher. This command runs the four locale and viewport projects.

```sh
CHROMIUM_PATH=/usr/bin/chromium node run.mjs /absolute/scratch/env.json test --config wallet-flows/playwright.config.mjs
```

The suite uses real browser checkout, PostgreSQL wallet entries, the local mail
sink, and the existing Bazaar and Store Game fixture producers. The Store
delivery case uses the outbox harness database. Keep the launcher environment,
mail, traces, and screenshots local.
