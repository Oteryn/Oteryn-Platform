# Stock Caddy plus the caddy-l4 listener wrapper, so native gameplay can share
# :443 by SNI and ALPN (see Caddyfile). Build on the arm64 host:
#   docker build -f deploy/oracle/edge.Dockerfile -t oteryn-edge:2.11.7-l4-0.1.3 deploy/oracle
# Rollback: set edge.compose.yml back to the stock image named on the final
# stage below and restore the Caddyfile without `listener_wrappers`.
FROM caddy:2.11.8-builder-alpine@sha256:e42a64b3bc70aa3a1387bde85b930e507a378fecae5852d5bfde9dcd37d0b999 AS build
RUN xcaddy build v2.11.7 --with github.com/mholt/caddy-l4@v0.1.3

FROM caddy:2-alpine@sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0
COPY --from=build /usr/bin/caddy /usr/bin/caddy
RUN caddy list-modules | grep -qx layer4.handlers.proxy
