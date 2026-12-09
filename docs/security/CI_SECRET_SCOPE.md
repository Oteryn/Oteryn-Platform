# CI credential scope

[Daybreak finding in #2074](https://github.com/Oteryn/Oteryn-Platform/issues/2074)
(`acf_adf03666da3956e6079e027e41327e1e`) identified a path from a mutable staging
workflow to runner credentials and production monitor secrets. The staging caller
now delegates to the reusable workflow on protected `main`. The deploy job
validates the caller and event, then uses the installed host helper. The workflow
itself never checks out candidate code on the runner.

## Inventory

The four owned workflows have zero `secrets.*` references and admit neither
`pull_request` nor `pull_request_target`. The staging caller passes no secrets.
The production monitor is listed for rotation planning because #2074 names it.

| Credential | Workflow | Job and consumer | Trigger | GitHub environment |
| --- | --- | --- | --- | --- |
| None | `oracle-staging.yml` | `staging` calls the reusable workflow on `main` | `staging/**` push or manual dispatch | None on caller |
| Runner-local staging SSH key | `oracle-staging-deploy.yml` | `deploy`, **Deploy to staging and wait for the result** | Reusable call from a `staging/**` push or manual dispatch on `main` | `oracle-dev` (existing reference, absent in GitHub) |
| Runner-local operations SSH key | `oracle-operations.yml` | `operate`, **Validate target and bounded operation** | Manual dispatch on `main` | `oracle-staging` (exists, protected branches only) |
| Per-job `GITHUB_TOKEN` | `portal-rs-deps-scan.yml` | `scan`, checkout and **Publish weekly issue** | Filtered push to `main`, weekly schedule or manual dispatch | None |
| `OTERYN_MONITOR_EMAIL`, `OTERYN_MONITOR_PASSWORD`, `OTERYN_MONITOR_TOTP_SEED` | `prod-synthetic-monitor.yml` | `monitor`, **Check monitor account** and **Run production monitor** | Schedule or manual dispatch | None declared by the workflow |

The Oracle workflows grant no GitHub token scopes. The scan grants
`contents: read` for checkout and `issues: write` for the existing weekly
issue publisher. Checkout disables credential persistence and the publisher
receives `GH_TOKEN` only in its step environment.

The staging deploy and operations jobs serialize their respective workflows with
`oracle-staging` and `oracle-operations` concurrency groups and leave running jobs
in place. Staging invokes the host helper for deploy, status and logs. Operations
invokes the host for status or the bounded deploy command. The dependency scan
serializes scans and issue writes with `portal-rs-deps-scan`. It updates the
oldest open issue titled **Weekly dependency scan** (currently
[#2119](https://github.com/Oteryn/Oteryn-Platform/issues/2119)), creating one if
none is open. The published body identifies the scanned commit and run.

## Rotation needed at deploy time

- Before running staging, have the owner provision protection for the existing
  `oracle-dev` reference. Confirm that it admits the intended `staging/**` push
  and protected-`main` dispatch paths. Verify that the `staging-runners` group
  accepts only the protected-main reusable workflow. The GitHub environment and
  runner-group policy are separate from the runner-local key.
- Rotate the staging SSH credential and revoke its predecessor on the host.
  Check historical runner access and rotate any other persistent credentials
  that were reachable from that runner, including runner registration credentials
  if exposure is confirmed. Check the operations SSH key for shared or historical
  exposure and rotate it if affected.
- Rotate the production synthetic monitor password and TOTP seed, revoke
  existing monitor sessions, and replace the monitor identity if exposure
  warrants it. Move production monitor credentials to an owner-approved
  production-only scope that preserves its scheduled execution. Verify the
  monitor can still authenticate and the credentials are inaccessible to staging.
- The scan uses the ephemeral job token GitHub issues for each run.
