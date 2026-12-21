# Container supply chain policy

Workflow WF-1011 in [Container supply chain](../../.github/workflows/container-supply-chain.yml)
checks every tracked Dockerfile and Compose file and builds three images with
`portal-rs` as the context. It runs for container-related pull requests, pushes
to `main`, weekly on Mondays at 06:23 UTC, and on manual dispatch.

| Artifact | Recipe | Architecture | Use |
| --- | --- | --- | --- |
| `portal` | `portal-rs/Dockerfile` | amd64 | Standalone image, not deployed |
| `oracle-portal` | `deploy/oracle/portal.Dockerfile` | arm64 | Recipe of the live Portal and gateway image |
| `oracle-staging` | `deploy/oracle/staging.Dockerfile`, target `runtime` | arm64 | Recipe of the staging image |

**Live runs the attested build, staging does not.** `Oracle Operations` deploys
the `oracle-portal` archive that this workflow built, scanned and attested for
the deployed `main` commit. The Oracle host still builds the staging image
itself with the recipe last installed there. That build is not reproducible and
installs current distribution packages, so for staging the SBOM, scan and
attestation here describe the CI build of the recipe, not the bytes the host
runs. See [Deployed images](#deployed-images).

## Pins and updates

The base check requires SHA-256 digests for external `FROM` images. It accepts
`scratch` and previously declared stages, and checks the default of a global
`ARG` used in `FROM`. For Compose files it requires a digest on every `image`
value. It allows a variable without a default, which the deploy tooling
supplies, and the locally built names in `LOCAL_IMAGES` of
[check_pinned_bases.py](../../tests/ci/check_pinned_bases.py). Extending that
list is the explicit allowlist for a new local image.

[Dependabot](../../.github/dependabot.yml) is configured to propose weekly
updates for the Dockerfiles in `/deploy/oracle` and `/portal-rs` and for the
Compose files in `/deploy/oracle`. PostgreSQL major versions are excluded because they need a
data migration, and Node major versions because the pin stays on a chosen LTS
line. The Playwright image is excluded too: upgrade it by hand together with
`@playwright/test` in `portal-rs/e2e`. A test requires an update entry for every directory with a
Dockerfile or Compose file. Review version tags and digests together. A merged
pin reaches a host only when the operator installs the updated file there.

The live and staging runtime stages also install pending distribution updates
and delete the base image's service manager, which no package owns and the
portal never starts. The live image gets the updates available when CI built it.
The staging host reuses a cached layer until the recipe or the base pin changes.

## Scan and exceptions

Syft generates an SPDX JSON SBOM from each local image archive. GitHub Actions
retains `portal-sbom`, `oracle-portal-sbom` and `oracle-staging-sbom` for 90
days. Grype scans the same archives and fails the job on any critical finding
without an active exception, including findings with no available fix. A second Grype pass fails the job on any high finding
that has an available fix. Other findings appear in the scan output.
Scanner errors and invalid or expired exceptions also fail the job.

Use [container-scan-exceptions.yaml](container-scan-exceptions.yaml) for a
temporary, reviewed exception. The file uses JSON-compatible YAML. Each object
in the list requires these string fields:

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

## Provenance

After a successful scan of all three images, GitHub attests the SHA-256 of
`portal-image.tar` and of the `image.tar` in each of `oracle-portal-image` and
`oracle-staging-image` on pushes to
`main` and manual dispatches of `main`. Each image carries the source commit in its OCI
revision label. The `oracle-portal` archive of `main` is retained for 30 days,
because a deployment needs it. Other archives are retained for seven days.
Download for example `oracle-portal-image` from the run and verify it with
`gh attestation verify image.tar --repo Oteryn/Oteryn-Platform --signer-workflow Oteryn/Oteryn-Platform/.github/workflows/container-supply-chain.yml`.
For release decisions, also verify the expected source ref and commit.
PR and scheduled runs produce scan and SBOM evidence without attestations.

A newer PR run cancels its superseded run. Other events each have a separate
concurrency group. The jobs run on isolated GitHub-hosted runners. Checkout
uses read-only repository permissions and discards its credentials. Only the
provenance job can request an OIDC token and publish an attestation. The
workflow uses no deployment environments or host locks.

## Deployed images

- Live Portal. The `verify_image` job of `Oracle Operations` verifies the
  attestation of the CI archive for the exact `main` commit: signing workflow,
  source ref and commit, and a GitHub-hosted runner. The runner then streams
  the archive to `deploy/oracle/actions-deploy.py`. The host checks the artifact
  digest, the producing run and its build, scan and provenance jobs, and the
  result of `verify_image` through the GitHub API before it loads the image.
  Any missing answer refuses the deployment. The host records the image ID in
  the journal and later requires the running roles to use that ID. The host has
  no signature verifier of its own.
- Staging. `deploy/oracle/staging-deploy.py` builds a candidate branch with the
  installed recipe. The build labels the image with the source commit and the
  recipe SHA-256, both covered by the image ID, and writes
  `run/<sha>/runtime-image.json` with those values and the ID. Immediately
  before the running stack is stopped, the helper compares the image and the
  installed recipe with that record. A mismatch, a missing or unreadable
  record, or an image that cannot be inspected refuses the deploy and leaves
  the running stack in place. This is a local consistency check, not a
  signature: it does not protect against a change by host root. Candidates have
  no CI attestation, because attestations are made only for `main`.
- Edge. `edge.Dockerfile` is built by an operator command in
  `deploy/oracle/README.md`. The Game image is built by the Game repository's
  CI and transferred with a digest check. The runner image is built by an
  operator. This workflow builds none of these three.

### Remaining gaps

- Staging builds on its host. Using CI images there needs a separate decision,
  since candidate branches would first have to produce them.
- The host relies on GitHub for the signature check. Verifying the attestation
  on the host, as the release policy below calls for, needs a pinned verifier
  there and access to its trust root.

## Release policy targets

The approved policy asks for more than the workflow enforces today. These are
targets, not current behaviour:

- [GAP-68](../product/GAP68_SECRET_AND_IMAGE_POLICY.md) calls for a registry
  digest with a keyless Sigstore signature and a signed SPDX attestation,
  verified before a container is started or replaced, including on rollback.
- [CONTAINER_SUPPLY_CHAIN_POLICY.json](CONTAINER_SUPPLY_CHAIN_POLICY.json) and
  [CONTAINER_VULNERABILITY_EXCEPTIONS.json](CONTAINER_VULNERABILITY_EXCEPTIONS.json)
  are not read by any tool. They differ from the workflow in two points: 14
  instead of 90 days of evidence retention, and unfixed critical findings are
  ignored instead of failing. The workflow is stricter, and
  `container-scan-exceptions.yaml` is the only active exception file.
