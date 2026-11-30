# Bazaar browser flows

Follow the [local launcher setup](../README.md) for disposable PostgreSQL 18.6,
native Node, Playwright dependencies and installed Chromium. The focused config
inherits the Polish and English projects at both viewport widths. The binary
wrappers below disable Turnstile in this local harness because the launcher
enables its flag without configuring site keys. Bazaar accounts come from the
seed CLI and sign in normally.

## Character auctions

The local launcher turns on every discovered `*_ENABLED` flag. Its fixture
Game implements the legacy Character Bazaar wire. For this profile, set coin
maturity to false at the binary boundary and enable the 72-hour character
auction funding behavior. Operation authorization stays enabled and tests use
the code delivered to the local mail sink.

In Bash, from `portal-rs/e2e`, set `bazaar_binary` to the absolute path of a
portal binary built from the checkout with `cargo build --locked -p oteryn-portal`,
then run:

```sh
bazaar_shim=$(mktemp)
printf '#!/bin/bash\nexport OTERYN_TURNSTILE_ENABLED=false\nexport OTERYN_COIN_MATURITY_ENABLED=false\nexec %q "$@"\n' "$bazaar_binary" > "$bazaar_shim"
chmod +x "$bazaar_shim"
PORTAL_E2E_BINARY="$bazaar_shim" OTERYN_BAZAAR_TIBIA_FUNDING=true node local.mjs
```

From another shell, use the launcher’s printed scratch path:

```sh
node run.mjs /absolute/scratch/env.json test --config=bazaar-flows/playwright.config.mjs character-auctions.spec.mjs scoped-bid.spec.mjs
```

## Immature coins

Stop the first launcher and start a fresh one with coin maturity enabled.
Configure one sandbox coin package for the browser checkout.

```sh
export PORTAL_COIN_PACKAGES='[{"id":"019a0000-0000-7000-8000-000000003001","title":"Bazaar test coins","coins":1234,"price":{"minor_units":250,"currency":"PLN","exponent":2},"valid_for_seconds":120}]'
export PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET="$(openssl rand -hex 32)"
bazaar_shim=$(mktemp)
printf '#!/bin/bash\nexport OTERYN_TURNSTILE_ENABLED=false\nexec %q "$@"\n' "$bazaar_binary" > "$bazaar_shim"
chmod +x "$bazaar_shim"
PORTAL_E2E_BINARY="$bazaar_shim" node local.mjs
```

```sh
node run.mjs /absolute/scratch/env.json test --config=bazaar-flows/playwright.config.mjs maturity.spec.mjs
```

The maturity case purchases coins on the sandbox checkout and attempts a real
item bid while its Wallet purchase lot is still pending. In the character
cases, fixture SQL changes only the auction end time to exercise worker-driven
close and payment expiry without waiting 72 hours.

## Base migration finding

On base `c55771ec0968cb8965cdd9b7716745838993a65f`, clean launcher startup
fails because the Wallet recovery migration drops
`coin_purchase_reversals_debit_outcome_check` before the Bazaar migration
tries to drop it again. For the local browser run, the disposable databases
temporarily received a copy of the existing recovery check under the missing
name. The unmodified Bazaar migration then replaced that temporary constraint.
[Historical Wallet recovery migration](https://github.com/Oteryn/Oteryn-Platform/blob/c55771ec0968cb8965cdd9b7716745838993a65f/portal-rs/migrations/20261130060000_wallet_reversal_recovery_constraint.sql#L8) · [Historical Bazaar reversal migration](https://github.com/Oteryn/Oteryn-Platform/blob/c55771ec0968cb8965cdd9b7716745838993a65f/portal-rs/migrations/20261130070000_bazaar_reversal_routing.sql#L25)

The current migration chain carries the recovery constraint in the [folded Wallet migration](../../migrations/20261129190000_integration_wallet_maturity_fixes.sql#L9).
