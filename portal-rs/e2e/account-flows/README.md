# Account browser flows

From `portal-rs/e2e`, use the repository's local launcher with a disposable
PostgreSQL administrator URL and a built `oteryn-portal` binary.

```sh
export PORTAL_E2E_ACCOUNT_TURNSTILE=off
account-flows/start.sh /absolute/path/to/oteryn-portal
```

In another shell from the same directory, use the scratch path printed by
the launcher. This runs all four locale and viewport projects.

```sh
node run.mjs /absolute/scratch/env.json test --config account-flows/playwright.config.mjs
```

Stop the launcher and repeat with `PORTAL_E2E_ACCOUNT_TURNSTILE=pass`, then
`fail`. For each enabled mode, append `turnstile.spec.mjs` to the test command.
The wrapper selects the switch and Cloudflare's public test keys after the
launcher enables the discovered flags. The browser loads Cloudflare's actual
widget and the portal sends the generated token to Siteverify. The enabled
runs require network access to `challenges.cloudflare.com` from both processes.

The closure case ages only its own test termination timestamps using the
existing PostgreSQL fixtures' approach. It enqueues the real retention job on
both sides of the 720-hour cutoff and checks the stored effects after the
worker completes each job.
