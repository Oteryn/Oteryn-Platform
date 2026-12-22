# Image for the live portal on oteryn-vps (/opt/oteryn-portal). The Container
# supply chain workflow builds, scans and attests it with `portal-rs` as the
# context, and actions-deploy.py loads that archive on the host:
#
#   docker build --build-arg OTERYN_BUILD_COMMIT=<full-sha> -f deploy/oracle/portal.Dockerfile -t oteryn-portal:<short8>-arm64 portal-rs
#
# It matches the image the live composition already runs: uid 10001, binary
# at /app/oteryn-portal, /app/static and /app/migrations, ports 8080/8091.
# portal-rs/Dockerfile differs (distroless, uid 65532), and the live secrets
# and volumes are owned for uid 10001. No secret or `.env` enters the image.
#
# The build stage is the one in portal-rs/Dockerfile; bump both together.

FROM docker.io/library/rust:1.100.1-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578 AS build

RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake make \
    && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_TOOLCHAIN=1.100.1 \
    CARGO_TERM_COLOR=never
WORKDIR /src
ARG OTERYN_BUILD_COMMIT
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY bin ./bin
COPY crates ./crates
COPY migrations ./migrations
COPY templates ./templates
COPY static/css/forum.css static/css/events-calendar.css ./static/css/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    test "${#OTERYN_BUILD_COMMIT}" = 40 \
    && cargo build --locked --release -p oteryn-portal \
    && install -D -m 0755 target/release/oteryn-portal /out/oteryn-portal \
    && grep -aFq -- "$OTERYN_BUILD_COMMIT" /out/oteryn-portal

FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd
# The pinned base can lag behind published security fixes, so apply them here.
# No package owns or updates its service manager and the portal never starts it.
RUN apt-get update \
    && apt-get upgrade -y \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* /usr/bin/pebble /var/lib/pebble \
    && useradd -r -u 10001 portal
WORKDIR /app
COPY --from=build /out/oteryn-portal /app/oteryn-portal
COPY --chown=0:0 static /app/static
COPY --chown=0:0 migrations /app/migrations
USER portal
EXPOSE 8080 8091
# Keep the legal gate in `migrate` when an older installed helper runs this image.
ENV OTERYN_ORACLE_DEPLOY_IMAGE=1
ENTRYPOINT ["/app/oteryn-portal"]
