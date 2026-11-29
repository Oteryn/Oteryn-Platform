# Oracle Cloudflare Tunnel

The live Oracle edge uses the `oteryn-portal` Cloudflare Tunnel as of
2026-11-29. The host's `/opt/oteryn-oracle/tunnel/config.yml` specifies the
tunnel ID, credentials file, and the following ingress rules in order.
Replace `<host>` with the VPS address reachable by cloudflared on the private
network.

```yaml
ingress:
  - path: '^/\.well-known/acme-challenge/'
    service: http://172.18.0.10:80
  - hostname: oteryn.com
    service: https://172.18.0.10:443
    originRequest:
      originServerName: oteryn.com
  - hostname: www.oteryn.com
    service: https://172.18.0.10:443
    originRequest:
      originServerName: www.oteryn.com
  - hostname: api.oteryn.com
    service: https://172.18.0.10:443
    originRequest:
      originServerName: api.oteryn.com
  - hostname: ssh.oteryn.com
    service: ssh://<host>:22
  - service: http_status:404
```

`oteryn.com`, `www.oteryn.com`, `api.oteryn.com` and `ssh.oteryn.com` are
proxied CNAMEs to `<tunnel id>.cfargotunnel.com`. Cloudflare Access restricts
`ssh.oteryn.com` to the owner. Host TCP port 22 is reachable only from
`172.16.0.0/12`, `10.0.0.0/24`, and through the tunnel.

`game.oteryn.com` is a DNS-only A record for 158.180.58.90. Native gameplay
connects directly to TCP port 443 with ALPN `oteryn-game/1`, and the Caddy
layer4 listener relays the TLS connection to the Game node.

## Proposed native login challenge edge paragraph

The owner selected Cloudflare Tunnel on 2026-11-28. The following replaces the
source-address paragraph in `docs/contracts/OTERYN_NATIVE_LOGIN_CHALLENGE_V1.md`
when the contract is next revised.

- Source address: the web rate limits and OAuth token and native login
  challenge paths use the shared `oteryn_internal_api::proxy` resolver.
  With `OTERYN_TRUSTED_PROXY_MODE=cloudflare-tunnel`, it uses exactly one
  `CF-Connecting-IP` header containing a single IPv4 or IPv6 address, and
  only when the TCP peer matches `OTERYN_TRUSTED_TUNNEL_PEER`. A missing,
  malformed or duplicate header, or a different peer, uses the TCP peer's
  IP address. This mode ignores `X-Forwarded-For`. Staging enables tunnel
  mode when its cloudflared service is configured. Other deployments use
  the existing `TRUSTED_PROXIES` and `X-Forwarded-For` policy by default.
