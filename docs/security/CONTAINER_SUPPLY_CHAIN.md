# Container supply chain policy

## Base images pinned today

Every external `FROM` in the Oracle Dockerfiles below and in `portal-rs/Dockerfile`
uses a readable tag with a SHA-256 digest. Review changes to the tag and digest
together. Each row links to the exact image reference.

| Dockerfile | Pinned external images | Source |
| --- | --- | --- |
| Oracle edge | `caddy:2.11.7-builder-alpine`, `caddy:2-alpine` | [deploy/oracle/edge.Dockerfile:6](../../deploy/oracle/edge.Dockerfile#L6), [deploy/oracle/edge.Dockerfile:9](../../deploy/oracle/edge.Dockerfile#L9) |
| Oracle Game | `rust:1.94.0-bookworm`, `debian:bookworm-slim` | [deploy/oracle/game.Dockerfile:2](../../deploy/oracle/game.Dockerfile#L2), [deploy/oracle/game.Dockerfile:25](../../deploy/oracle/game.Dockerfile#L25) |
| Oracle Portal | `docker.io/library/rust:1.100.1-slim-trixie`, `ubuntu:26.04` | [deploy/oracle/portal.Dockerfile:14](../../deploy/oracle/portal.Dockerfile#L14), [deploy/oracle/portal.Dockerfile:35](../../deploy/oracle/portal.Dockerfile#L35) |
| Oracle runner | `ghcr.io/actions/actions-runner:2.338.0` | [deploy/oracle/runner.Dockerfile:1](../../deploy/oracle/runner.Dockerfile#L1) |
| Oracle staging | `docker.io/library/rust:1.100.1-slim-trixie`, `docker.io/library/ubuntu:26.04`, `mcr.microsoft.com/playwright:v1.58.2-noble` | [deploy/oracle/staging.Dockerfile:1](../../deploy/oracle/staging.Dockerfile#L1), [deploy/oracle/staging.Dockerfile:46](../../deploy/oracle/staging.Dockerfile#L46), [deploy/oracle/staging.Dockerfile:59](../../deploy/oracle/staging.Dockerfile#L59) |
| Rust Portal | `docker.io/library/rust:1.100.1-slim-trixie`, `gcr.io/distroless/cc-debian13:nonroot` | [portal-rs/Dockerfile:14](../../portal-rs/Dockerfile#L14), [portal-rs/Dockerfile:35](../../portal-rs/Dockerfile#L35) |

The local pin check covers Dockerfiles under `deploy/` and permits `scratch`
and earlier stage aliases. The machine policy's `dockerfiles` list is empty.
[deploy/oracle/test_dockerfile_base_images.py:6–16](../../deploy/oracle/test_dockerfile_base_images.py#L6-L16),
[deploy/oracle/test_dockerfile_base_images.py:36–45](../../deploy/oracle/test_dockerfile_base_images.py#L36-L45),
[docs/security/CONTAINER_SUPPLY_CHAIN_POLICY.json:3](CONTAINER_SUPPLY_CHAIN_POLICY.json#L3)

## Scan decisions and exceptions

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

## SBOM, provenance, and attestation

Generate an SPDX JSON SBOM from each shipped image, associate it with the exact
image digest, and retain the CI evidence artifacts for 14 days. For a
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

## Not yet enforced in CI (needs owner consent for .github/workflows)

The repository owner owns workflow changes. The remaining workflow work is
listed below.
[.github/CODEOWNERS:1–5](../../.github/CODEOWNERS#L1-L5),
[deploy/oracle/README.md:30–41](../../deploy/oracle/README.md#L30-L41)

- Run the existing deterministic deploy Dockerfile base-pin check in CI so a
  mutable external `FROM` fails validation.
  [deploy/oracle/README.md:23–32](../../deploy/oracle/README.md#L23-L32),
  [.github/workflows/ci.yml:54–61](../../.github/workflows/ci.yml#L54-L61)
- Automate proposals for reviewed base digest updates.
  [deploy/oracle/README.md:38](../../deploy/oracle/README.md#L38)
- Gate rollout on the scan decision for the exact image and apply the expiry
  and matching rules from the exception register.
  [deploy/oracle/README.md:40](../../deploy/oracle/README.md#L40),
  [docs/security/CONTAINER_SUPPLY_CHAIN_POLICY.json:4–12](CONTAINER_SUPPLY_CHAIN_POLICY.json#L4-L12)
- Generate and retain digest-linked SPDX JSON SBOMs for shipped images.
  [deploy/oracle/README.md:39](../../deploy/oracle/README.md#L39),
  [docs/security/CONTAINER_SUPPLY_CHAIN_POLICY.json:14–16](CONTAINER_SUPPLY_CHAIN_POLICY.json#L14-L16)
- Generate digest-bound build provenance, enforce verification before staging
  activation, and wire the Portal release signature and SBOM attestation
  checks into the release and deploy workflow.
  [deploy/oracle/README.md:41](../../deploy/oracle/README.md#L41),
  [docs/product/GAP68_SECRET_AND_IMAGE_POLICY.md:15–22](../product/GAP68_SECRET_AND_IMAGE_POLICY.md#L15-L22)
