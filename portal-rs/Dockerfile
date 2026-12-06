# Container image for the `oteryn-portal` binary (roles: serve, worker,
# migrate, gateway). Build from this directory:
#
#   docker build -t oteryn-portal portal-rs
#
# Run one role per container, for example `docker run ... oteryn-portal worker`.
# Configuration comes only from `OTERYN_*` / `PORTAL_*` environment variables
# supplied at run time (see README.md); no secret, key or `.env` file is copied
# into the image. Certificates and keys are mounted read-only and named by
# their `*_FILE` variables.
#
# Base images are pinned by digest; bump the tag and digest together.

FROM docker.io/library/rust:1.100.1-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578 AS build

RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake make \
    && rm -rf /var/lib/apt/lists/*
# Matches rust-toolchain.toml without installing its lint components.
ENV RUSTUP_TOOLCHAIN=1.100.1 \
    CARGO_TERM_COLOR=never
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY bin ./bin
COPY crates ./crates
COPY migrations ./migrations
COPY templates ./templates
COPY static/css/forum.css static/css/events-calendar.css ./static/css/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release -p oteryn-portal \
    && install -D -m 0755 target/release/oteryn-portal /out/oteryn-portal

# Distroless C runtime: glibc and CA certificates, no shell, uid 65532.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:cb87acc574abe719b6e5c547384defa2f7b1f24af9605d3f618cf852495d8be2
WORKDIR /app
COPY --from=build /out/oteryn-portal /usr/local/bin/oteryn-portal
COPY --chown=0:0 static /app/static
# Non-secret defaults only; override at run time.
ENV OTERYN_BIND=0.0.0.0:8080 \
    OTERYN_STATIC_DIR=/app/static
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/oteryn-portal"]
CMD ["serve"]
