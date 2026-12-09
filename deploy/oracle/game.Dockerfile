# Build with an immutable Oteryn-Game source archive as the context.
FROM rust:1.100.1-bookworm@sha256:e8e9a26557403bec5a37ba8b0c3f57ec0992f984ade7dee820071ab418a86b85 AS source
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake pkg-config \
    && rm -rf /var/lib/apt/lists/*
ARG GAME_SOURCE_SHA=87f770c87ce17518ba69f5effdbd04725d8a7d06
ENV OTERYN_BUILD_SHA=${GAME_SOURCE_SHA}
WORKDIR /src
COPY . .

FROM source AS build
RUN cargo build --locked --release --jobs 2 -p oteryn-game-server --bins

FROM source AS world-bundle-build
# Reconstruct the archive's index before compiling, so new tracked inputs are
# available to pin-check and generated build files never enter the index.
RUN git init \
    && git add --force -- . \
    && cargo build --locked --release --jobs 2 -p oteryn-world-bundle-compiler \
    && target/release/oteryn-world-bundle-compiler pin-check . /world-bundle

FROM scratch AS world-bundle
COPY --from=world-bundle-build /world-bundle/ /

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS runtime
ARG GAME_SOURCE_SHA=87f770c87ce17518ba69f5effdbd04725d8a7d06
LABEL org.opencontainers.image.source="https://github.com/Oteryn/Oteryn-Game" \
    org.opencontainers.image.revision="${GAME_SOURCE_SHA}"
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/oteryn-game-server /usr/local/bin/oteryn-game-server
COPY --from=build /src/target/release/oteryn-game-ops /usr/local/bin/oteryn-game-ops
COPY --from=build /src/target/release/oteryn-game-migrate /usr/local/bin/oteryn-game-migrate
USER 1001:1001
ENTRYPOINT ["/usr/local/bin/oteryn-game-server"]
CMD ["serve", "--config", "/etc/oteryn/node.toml"]
