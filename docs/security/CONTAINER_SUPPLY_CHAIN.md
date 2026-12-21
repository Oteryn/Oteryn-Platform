# Container supply chain policy

Workflow WF-1011 in [Container supply chain](../../.github/workflows/container-supply-chain.yml)
checks every tracked Dockerfile and builds the standalone portal image with
`portal-rs` as its context. It runs for container-related pull requests, pushes
to `main`, weekly on Mondays at 06:23 UTC, and on manual dispatch. The base
check requires SHA-256 digests for external images. It accepts `scratch` and
previously declared stages, and checks the default of a global `ARG` used in
`FROM`. This build supplies no base-image argument overrides.

## Scan and exceptions

Syft generates an SPDX JSON SBOM from the local image archive. GitHub Actions
retains `portal-sbom` for 90 days. Grype scans the same archive and fails the
job on any critical finding without an active exception, including findings
with no available fix. A second Grype pass fails the job on any high finding
that has an available fix. Other findings appear in the scan output.
Scanner errors and invalid or expired exceptions also fail the job.

Use [container-scan-exceptions.yaml](container-scan-exceptions.yaml) for a
temporary, reviewed exception. The file uses JSON-compatible YAML. Each object
in the list requires six string fields:

| Field | Value |
| --- | --- |
| `vulnerability` | Exact CVE or GHSA ID from the finding |
| `package` | Exact package name from Grype |
| `version` | Exact installed package version |
| `type` | Grype package type |
| `expires` | First day the exception is invalid, in UTC (`YYYY-MM-DD`) |
| `reason` | Why the risk is acceptable until expiry |
| `issue` | Oteryn-Platform tracking issue in `#number` form |

Record the affected image, scan evidence, risk assessment, mitigations, and
remediation owner in the tracking issue. Obtain repository owner approval in the PR
that adds or extends the exception. Each approval lasts at most 30 days.
Remove the entry when the finding is remediated or by its expiry. The workflow starts with zero exceptions.

## Provenance and deploy follow-up

After a successful scan, GitHub attests the SHA-256 of `portal-image.tar` on
pushes to `main` and manual dispatches. The Docker image carries the source
commit in its OCI revision label. The archive is retained for seven days
for job handoff and verification. Download `portal-image` from the run and
verify it with
`gh attestation verify portal-image.tar --repo Oteryn/Oteryn-Platform --signer-workflow Oteryn/Oteryn-Platform/.github/workflows/container-supply-chain.yml`.
For release decisions, also verify the expected source ref and commit.
PR and scheduled runs produce scan and SBOM evidence without attestations.
GitHub artifact attestations require repository support for the feature.

The archive attestation identifies this CI artifact. The deploy-side work
includes publishing the release image to a registry, signing or attesting the
published manifest digest, verifying its signature and identity before
deployment, pinning the mutable monitoring Compose images, and OPS-42 artifact
promotion. Those operations need a deploy-owned change.

## Shipped-image scan policy

Apply the fail policy to the exact shipped image. A patchable `HIGH` or
`CRITICAL` finding fails the build unless an approved, unexpired exception
matches the exact component, vulnerability, and package. The gate excludes
other severities and findings without an available fix.
[docs/security/CONTAINER_SUPPLY_CHAIN_POLICY.json:4–12](CONTAINER_SUPPLY_CHAIN_POLICY.json#L4-L12),
[deploy/oracle/README.md:40](../../deploy/oracle/README.md#L40)

Use the severity and fix status reported by the scan to apply the threshold.
The component owner proposes an exception and the repository owner approves
the risk decision. Record the accountable owner, the exact component,
vulnerability ID and package, the reason for deferring remediation, the expiry
date, and a link to the approval and supporting evidence in the exception
record. Cap each approval at 30 days. At expiry the finding blocks again if it
still meets the fail policy. Any extension requires a fresh review of the
evidence and fix status. The exception register currently has zero entries.
[.github/CODEOWNERS:1–5](../../.github/CODEOWNERS#L1-L5),
[.github/CODEOWNERS:18–20](../../.github/CODEOWNERS#L18-L20),
[docs/security/CONTAINER_SUPPLY_CHAIN_POLICY.json:10–12](CONTAINER_SUPPLY_CHAIN_POLICY.json#L10-L12),
[docs/security/CONTAINER_VULNERABILITY_EXCEPTIONS.json:2–3](CONTAINER_VULNERABILITY_EXCEPTIONS.json#L2-L3)

## Shipped-image SBOM, provenance, and attestation

Generate an SPDX JSON SBOM from each shipped image, associate it with the exact
image digest, and retain the release CI evidence artifacts for 14 days. For a
multi-platform Portal release, inventory each published platform and bind the
evidence to the digest selected for deployment.
[docs/security/CONTAINER_SUPPLY_CHAIN_POLICY.json:14–17](CONTAINER_SUPPLY_CHAIN_POLICY.json#L14-L17),
[deploy/oracle/README.md:39](../../deploy/oracle/README.md#L39),
[docs/product/GAP68_SECRET_AND_IMAGE_POLICY.md:13–17](../product/GAP68_SECRET_AND_IMAGE_POLICY.md#L13-L17)

Use the planned `oteryn-container-provenance-v1` record to bind the source
commit SHA, Dockerfile and build-policy inputs, and SBOM and scan digests to
the final image digest. Verify that binding against the selected image before
staging activation.
[docs/security/CONTAINER_SUPPLY_CHAIN_POLICY.json:17](CONTAINER_SUPPLY_CHAIN_POLICY.json#L17),
[docs/agents/tasks/archive/OTERYN-20261005-container-supply-chain.md:22–24](../agents/tasks/archive/OTERYN-20261005-container-supply-chain.md#L22-L24),
[deploy/oracle/README.md:41](../../deploy/oracle/README.md#L41)

For Portal releases, including the gateway role, the approved release policy
calls for a keyless Sigstore image signature and a signed SPDX attestation.
Verify both against the exact image digest and the approved workflow identity
before starting or replacing the container, including on rollback. Refuse the
deployment if evidence is missing, invalid, or mismatched.
[docs/product/GAP68_SECRET_AND_IMAGE_POLICY.md:15–22](../product/GAP68_SECRET_AND_IMAGE_POLICY.md#L15-L22)

## Inventory at base ef66696125bd2e244af336bbf20a9f880892cd89

Paths and line numbers below refer to the base commit. The tables show
SHA-256 digest prefixes for readability. The referenced files contain the full pins.

| Dockerfile | FROM references |
| --- | --- |
| `deploy/oracle/edge.Dockerfile` | :6 `caddy:2.11.8-builder-alpine` `e42a64b3bc70`, :9 `caddy:2-alpine` `003a97808e78` |
| `deploy/oracle/game.Dockerfile` | :2 `rust:1.100.1-bookworm` `e8e9a2655740`, :11 and :14 internal `source`, :22 `scratch`, :25 `debian:bookworm-slim` `e67eeead736f` |
| `deploy/oracle/portal.Dockerfile` | :14 `rust:1.100.1-slim-trixie` `391b75c3f92c`, :35 `ubuntu:26.04` `a8417def3fc37` |
| `deploy/oracle/runner.Dockerfile` | :1 `ghcr.io/actions/actions-runner:2.338.2` `6d0b2d80d80f` |
| `deploy/oracle/staging.Dockerfile` | :1 `rust:1.100.1-slim-trixie` `391b75c3f92c`, :15 and :27 internal `sources`, :46 `ubuntu:26.04` `a8417def3fc3`, :59 `mcr.microsoft.com/playwright:v1.58.2-noble` `6446946a1d9f` |
| `portal-rs/Dockerfile` | :14 `rust:1.100.1-slim-trixie` `391b75c3f92c`, :35 `gcr.io/distroless/cc-debian13:nonroot` `cb87acc574ab` |

| Compose file in `deploy/oracle/` | Image references |
| --- | --- |
| `edge.compose.yml` | :5 local edge tag |
| `game-db.compose.yml` | :4 PostgreSQL `e3d24f6906d0`, :30 local Game tag |
| `game-runtime.compose.yml` | :8 and :45 local Game tags |
| `internal-mtls.compose.yml` | :3 network override |
| `migrated-storage.compose.yml` | :3 volume override |
| `monitoring.compose.yml` | :5 Prometheus, :31 Blackbox Exporter, :39 Alertmanager, :52 Python, :68 Grafana, all mutable tags |
| `public-platform.compose.yml` | :5 platform and :53 gateway supplied via variables |
| `runners.compose.yml` | :3 local Actions runner tag |
| `staging.compose.yml` | :16 runtime, :219 browser, :246 builder supplied via variables. :26, :117, :186 and :196 PostgreSQL `e3d24f6906d0`. :45 Mailpit `6abc8e633df1`, :81 Cloudflared `89ee50efb1e9`, :131 Node `e9f565d32859` |
| `tunnel.compose.yml` | :9 Cloudflared `89ee50efb1e9` |

Review version tags and digests together when adopting an update.

These Compose files declare no Compose build directives. The existing build
and handoff paths are:

- Live portal. `deploy/oracle/actions-deploy.py:471–480` builds from the
  qualified checkout into a local ARM64 image using the Oracle portal recipe.
  It verifies architecture and revision and runs `check-image`. The helper
  replaces local Compose references and rolls out with pulls disabled
  (`:481–556`). The host deployment lock serializes writes (`:690–691`).
- Staging. `.github/workflows/oracle-staging-deploy.yml:10–24` serializes
  the protected staging-runner job. Its host deploy calls at `:65–67` lead
  to `deploy/oracle/staging-deploy.py:343–355`, which builds ARM64
  targets using the installed recipe under `/opt/oteryn-staging` and candidate
  source contexts. The runtime, browser and builder callers are at
  `:1032`, `:1001` and `:1010`. Host deployment and qualification locks
  are at `:214–238` and `:1125–1126`.
- Edge, Game and runner. The Oracle edge build is a host command documented
  at `deploy/oracle/README.md:163–164`. The Game recipe is handed off to the
  Game repository (`:14`), and the platform deploy helper receives and
  loads a qualified Game artifact (`deploy/oracle/actions-deploy.py:617–626`).
  `deploy/oracle/runner.Dockerfile:1` provides the runner build input and
  `deploy/oracle/runners.compose.yml:3` consumes its local tag.
- Existing checks and updates. `deploy/oracle/test_dockerfile_base_images.py:10–45`
  checks external pins under deploy. At base, `.github/dependabot.yml:3`
  configured GitHub Actions at `/`, and `:19` configured Cargo at
  `/portal-rs`. Both ran weekly and grouped minor and patch updates. The
  workflow adds the repository-wide check, and Dependabot adds weekly Docker
  updates for `/deploy/oracle` and `/portal-rs`.

A newer PR run cancels its superseded run. Other events each have a separate
concurrency group. The CI jobs run on isolated GitHub-hosted runners. Checkout
uses read-only repository permissions and discards its credentials. The jobs write a local
image and per-run artifacts. Only the provenance job can request an OIDC token
and publish an attestation. The workflow uses no deployment environments or
host locks.
