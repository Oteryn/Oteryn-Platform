# Staff Wallet console

Use the disposable PostgreSQL 18.6 and native Node/Chromium setup in the
[browser harness README](../README.md). From `portal-rs/e2e`, start the stock
launcher with a sandbox coin package so the Wallet has a real pending lot.
Keep the webhook secret local to the disposable run.

```sh
export PORTAL_COIN_PACKAGES='[{"id":"019a0000-0000-7000-8000-000000003001","title":"Wallet console test coins","coins":1234,"price":{"minor_units":250,"currency":"PLN","exponent":2},"valid_for_seconds":120}]'
export PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET="$(openssl rand -hex 32)"
export OTERYN_COIN_MATURITY_ENABLED=true
export OTERYN_WALLET_SENSITIVE_HOLD_HOURS=24
node local.mjs
```

Use the printed scratch path in a second shell. The dedicated config runs both
locales at both viewport widths. Start a fresh launcher for each full run so
the recovery submissions have a fresh hourly source quota.

```sh
node run.mjs /absolute/scratch/env.json test --config=admin-wallet/playwright.config.mjs
```
