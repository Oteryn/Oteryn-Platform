# Proposed native login challenge edge paragraph

The owner selected Cloudflare Tunnel on 2026-11-28. The following replaces the
source-address paragraph in `docs/contracts/OTERYN_NATIVE_LOGIN_CHALLENGE_V1.md`
when the contract is next revised.

## Old text

- Source address: the existing `TRUSTED_PROXIES` resolver
  (`oteryn_internal_api::proxy`), which walks `X-Forwarded-For` from trusted
  peers. `CF-Connecting-IP` is not read. The portal's only trusted peer is
  Caddy, which forwards one resolved `X-Forwarded-For` and passes client
  headers through, and `/oauth/token` is served DNS-only without Cloudflare;
  honouring `CF-Connecting-IP` from that peer would let any client choose its
  source. Reading it safely needs an edge change outside this repository
  (blocked, open owner question).

## Proposed text

- Source address: the web rate limits and OAuth token and native login
  challenge paths use the shared `oteryn_internal_api::proxy` resolver.
  With `OTERYN_TRUSTED_PROXY_MODE=cloudflare-tunnel`, it uses exactly one
  `CF-Connecting-IP` header containing a single IPv4 or IPv6 address, and
  only when the TCP peer matches `OTERYN_TRUSTED_TUNNEL_PEER`. A missing,
  malformed or duplicate header, or a different peer, uses the TCP peer's
  IP address. This mode ignores `X-Forwarded-For`. Staging enables tunnel
  mode when its cloudflared service is configured. Other deployments use
  the existing `TRUSTED_PROXIES` and `X-Forwarded-For` policy by default.
