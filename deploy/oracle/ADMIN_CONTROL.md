# Admin agent on the test host

Connects the staff panel to the Game admin agent, so that console queries and
commands reach Game. For a test host only: a host with production state refuses
it. The transport is off by default; turning it on also turns on integrity
account flags (`OTERYN_ADMIN_INTEGRITY_FLAGS`).
The wire itself is described in
`portal-rs/crates/admin/src/control/README.md`.
The host lifecycle relay is a separate switch; see [HOST_LIFECYCLE.md](HOST_LIFECYCLE.md).

You need the internal mTLS listener from `CHARACTER_SERVICES.md`, its CA, and
the staff panel (the file `/opt/oteryn-staging/admin-origin`). The agent
connects to the listener port of `OTERYN_INTERNAL_TLS_BIND`, never to the
public portal. That port is published on the host loopback; with `edge` in
`host.json`, the relay also carries it on the edge network. Every name below is
a placeholder.

## 1. Signer key (Platform signs requests)

Run as root. The portal reads a raw 32-byte Ed25519 seed. An existing key is
never overwritten.

```sh
(
  set -eu -o noclobber
  umask 077
  cd /opt/oteryn-staging/character-services-tls
  if [ -e admin-signer.seed ]; then echo 'signer key exists' >&2; exit 1; fi
  openssl genpkey -algorithm ed25519 -outform DER | tail -c 32 > admin-signer.seed.new
  [ "$(wc -c < admin-signer.seed.new)" -eq 32 ]
  mv admin-signer.seed.new admin-signer.seed
  chown 10001 admin-signer.seed
  chmod 0400 admin-signer.seed
)
```

Give the agent the public key only. `302e...0420` is the fixed PKCS#8 header of
an Ed25519 seed.

```sh
(printf '\060\056\002\001\000\060\005\006\003\053\145\160\004\042\004\040'
 cat /opt/oteryn-staging/character-services-tls/admin-signer.seed) |
  openssl pkey -inform DER -pubout
```

For the same key as unpadded base64url, pipe that PEM into
`openssl pkey -pubin -outform DER | tail -c 32 | basenc --base64url | tr -d '='`.

## 2. Result key (the agent signs results)

The private key belongs to the agent; create it where the agent keeps its
secrets and do not copy it to the portal. Use the key format the agent expects
(PEM below).

```sh
(
  set -eu -o noclobber
  umask 077
  if [ -e admin-result.key ]; then echo 'result key exists' >&2; exit 1; fi
  openssl genpkey -algorithm ed25519 > admin-result.key
)
openssl pkey -in admin-result.key -pubout -outform DER |
  tail -c 32 | basenc --base64url | tr -d '='
```

The printed 43 characters are `public_key` in the settings.

## 3. Agent client certificate

Issued by the CA in `OTERYN_INTERNAL_TLS_CLIENT_CA_FILE` (set `CA_CERT` and
`CA_KEY` to its files), with:

- exactly one subject CN, `oteryn-admin-agent/<agent_id>`;
- exactly one DNS SAN in lowercase, matching `identity.san` character for
  character and different from every other peer identity in the settings file;
- `extendedKeyUsage=clientAuth`.

```sh
(
  set -eu -o noclobber
  umask 077
  if [ -e agent.key ]; then echo 'agent key exists' >&2; exit 1; fi
  openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 > agent.key
  openssl req -new -key agent.key -subj '/CN=oteryn-admin-agent\/<agent_id>' -out agent.csr
  printf '%s\n' 'subjectAltName=DNS:<agent_san>' 'basicConstraints=critical,CA:FALSE' \
    'keyUsage=critical,digitalSignature' 'extendedKeyUsage=clientAuth' > agent.ext
  openssl x509 -req -in agent.csr -CA "$CA_CERT" -CAkey "$CA_KEY" -CAcreateserial \
    -days 90 -extfile agent.ext -out agent.pem
)
```

## 4. Settings

Add these lines to `/opt/oteryn-staging/character-services.env`, then deploy.
With `PORTAL_ADMIN_CONTROL_ENABLED=true` every key below is required.

| Key | Value |
| --- | --- |
| `PORTAL_ADMIN_CONTROL_ENABLED` | `true` or `false` |
| `PORTAL_ADMIN_CONTROL_AGENTS_JSON` | agents array on one line, see below |
| `PORTAL_ADMIN_CONTROL_SIGNER_KEY_FILE` | `/run/character-services-tls/admin-signer.seed` |
| `PORTAL_ADMIN_CONTROL_SIGNER_KEY_ID` | `platform-admin-signer-<number>` |
| `PORTAL_ADMIN_CONTROL_SIGNER_NOT_BEFORE` | Unix seconds |
| `PORTAL_ADMIN_CONTROL_SIGNER_NOT_AFTER` | Unix seconds, in the future |
| `PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS` | JSON array, for example `["world.broadcast"]`; with `[]` no command is sent |
| `PORTAL_ADMIN_CONTROL_CATALOG_READS` | `true` or `false` |
| `PORTAL_ADMIN_CONTROL_AGENT_LOST_AFTER_SECONDS` | positive seconds, for example `30` |

```text
[{"cn":"oteryn-admin-agent/<agent_id>","identity":{"san":"<agent_san>"},"allowed_worlds":["<world uuid>"],"allowed_nodes":["<node id>"],"result_key":{"public_key":"<43 characters>","not_before":<seconds>,"not_after":<seconds>}}]
```

An agent may only claim the worlds and nodes listed for it. Deployment refuses
an expired signer or result key window, so renew them in time.

## 5. Check

1. The deployment succeeds. A refusal names the setting that is wrong.
2. Start the agent. In the staff panel, the Access console
   (`/admin/console/access`) shows it as connected.
3. A console query, for example the world list, returns a result.

If the agent gets 403, check its certificate CN and SAN against the settings.

## Switching off

Set `PORTAL_ADMIN_CONTROL_ENABLED=false` (or remove these lines) and deploy
again. The settings and the key mount are no longer passed to any service.
