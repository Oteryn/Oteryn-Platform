# Oracle Cloudflare Tunnel

## Oracle production tunnel

The apex `oteryn.com` uses a proxied CNAME to the `oteryn-portal` tunnel.
The connector in `tunnel.compose.yml` opens outbound connections to Cloudflare
and uses the fixed Docker peer `172.18.0.20`. Caddy serves the apex on the
unpublished port 8443 and accepts and trusts `CF-Connecting-IP` there from
that connector alone. The public listeners use the separate generated
Cloudflare ranges. [Install and refresh the ranges](README.md#install-and-refresh-the-cloudflare-ranges).

In the host-side `/opt/oteryn-oracle/tunnel/config.yml`, put the apex HTTP-01
path rule before its HTTPS origin rule. Update the former HTTPS origin port
from 443 to 8443 when installing this edge configuration. Keep the certificate
name check on `oteryn.com`.

```yaml
ingress:
  - hostname: oteryn.com
    path: '^/\.well-known/acme-challenge/'
    service: http://172.18.0.10:80
  - hostname: oteryn.com
    service: https://172.18.0.10:8443
    originRequest:
      originServerName: oteryn.com
  - service: http_status:404
```

The connector can reach port 80 so Caddy can answer the apex HTTP-01
challenge even when its origin certificate is expired or absent. Ordinary
public HTTP on port 80 goes through the Cloudflare peer check. Keep the
configuration and tunnel credentials JSON in the owner-only tunnel directory
(mode 0700, owner 65532), with the Cloudflare account `cert.pem` in a separate
root-only directory. Set or retain the proxied apex CNAME to
`<tunnel id>.cfargotunnel.com`.

On an existing installation, restart the connector with
`docker compose -f tunnel.compose.yml restart cloudflared` after updating its
host configuration and starting the new edge. On a first install, use
`docker compose -f tunnel.compose.yml up -d`. Check for four registered
connections in the log, then verify the apex through its public hostname.
A rollback to the earlier edge configuration also restores the former 443
target in the connector.

## Proposed native login challenge edge paragraph

The owner selected Cloudflare Tunnel on 2026-11-28. The following replaces the
source-address paragraph in `docs/contracts/OTERYN_NATIVE_LOGIN_CHALLENGE_V1.md`
when the contract is next revised.

### Old text

- Source address: the existing `TRUSTED_PROXIES` resolver
  (`oteryn_internal_api::proxy`), which walks `X-Forwarded-For` from trusted
  peers. `CF-Connecting-IP` is not read. The portal's only trusted peer is
  Caddy, which forwards one resolved `X-Forwarded-For` and passes client
  headers through, and `/oauth/token` is served DNS-only without Cloudflare;
  honouring `CF-Connecting-IP` from that peer would let any client choose its
  source. Reading it safely needs an edge change outside this repository
  (blocked, open owner question).

### Proposed text

- Source address: the web rate limits and OAuth token and native login
  challenge paths use the shared `oteryn_internal_api::proxy` resolver.
  With `OTERYN_TRUSTED_PROXY_MODE=cloudflare-tunnel`, it uses exactly one
  `CF-Connecting-IP` header containing a single IPv4 or IPv6 address, and
  only when the TCP peer matches `OTERYN_TRUSTED_TUNNEL_PEER`. A missing,
  malformed or duplicate header, or a different peer, uses the TCP peer's
  IP address. This mode ignores `X-Forwarded-For`. Staging enables tunnel
  mode when its cloudflared service is configured. Other deployments use
  the existing `TRUSTED_PROXIES` and `X-Forwarded-For` policy by default.
