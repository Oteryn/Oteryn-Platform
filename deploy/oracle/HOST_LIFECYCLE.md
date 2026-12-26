# Host lifecycle relay on the test host

Lets staff ask for the status of the game host and for a start, through a relay on
that host (`docs/contracts/ADMIN_HOST_LIFECYCLE_RELAY_CONTRACT.md`, still proposed).
Stop and restart have their own switch; see [Stop and restart](#stop-and-restart).
For a test host only: a host with production state refuses it. It is off by default.

You need the internal mTLS listener from `CHARACTER_SERVICES.md`, its CA, and the staff
panel (the file `/opt/oteryn-staging/admin-origin`). The relay calls the listener port
of `OTERYN_INTERNAL_TLS_BIND` and only calls out; the portal never connects to it.

## Keys and certificate

- Ops key (the Platform signs commands): a raw 32-byte Ed25519 seed in
  `/opt/oteryn-staging/character-services-tls/`, owned by UID 10001 with mode 0400.
  Create it as in [ADMIN_CONTROL.md](ADMIN_CONTROL.md#1-signer-key-platform-signs-requests),
  with the file name `host-ops.seed`. It must be a different key from the admin control
  signer. Pin its public key on the game host.
- Receipt key (the game host signs receipts): create it on the game host and keep the
  private part there, as in
  [ADMIN_CONTROL.md](ADMIN_CONTROL.md#2-result-key-the-agent-signs-results). It must not
  be the ops key.
- Relay client certificate: one DNS SAN that no other peer identity uses. On a test host,
  add the name to the `prepare-test-host.py` command of the
  [order of steps](README.md#order-of-steps).

The deploy checks the settings and the key file's owner, mode and size without opening
it. It cannot see that two key files hold the same key; the portal then answers `503`.

## Settings

Add these lines to `/opt/oteryn-staging/character-services.env`, then deploy. With
`OTERYN_ADMIN_HOST_LIFECYCLE_ENABLED=true` every key below is required except the last; a
partial or wrong set is refused before anything is stopped.

| Key | Value |
| --- | --- |
| `OTERYN_ADMIN_HOST_LIFECYCLE_ENABLED` | `true` or `false` |
| `OTERYN_ADMIN_HOST_LIFECYCLE_HOST_ID` | letters, digits, `_` or `-` |
| `OTERYN_ADMIN_HOST_LIFECYCLE_NODE_ID` | letters, digits, `_` or `-` |
| `OTERYN_ADMIN_HOST_LIFECYCLE_RELAY_SAN` | DNS SAN of the relay certificate |
| `OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_FILE` | `/run/character-services-tls/host-ops.seed` |
| `OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_ID` | for example `host-ops-1`, not `platform-admin-signer...` |
| `OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_NOT_BEFORE` | Unix seconds |
| `OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_NOT_AFTER` | Unix seconds, in the future |
| `OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_PUBLIC_KEY` | 43 characters, unpadded base64url |
| `OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_KEY_ID` | for example `host-receipt-1` |
| `OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_KEY_NOT_BEFORE` | Unix seconds |
| `OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_KEY_NOT_AFTER` | Unix seconds, in the future |
| `OTERYN_ADMIN_HOST_LIFECYCLE_TRANSITIONS_ENABLED` | optional, `true` or `false` (default) |

A deploy refuses an expired key window, so renew them in time. To switch the relay off,
set `OTERYN_ADMIN_HOST_LIFECYCLE_ENABLED=false` (or remove these lines) and deploy again.

## Stop and restart

`OTERYN_ADMIN_HOST_LIFECYCLE_TRANSITIONS_ENABLED=true` adds them to the host page. One
stop or restart takes these steps:

1. The game drains and saves the node and issues a drain receipt.
2. An administrator confirms their identity and asks for a preview. The host answers with
   the affected world, the number of active sessions and an end time of at most two minutes.
3. Another administrator confirms their own identity and approves that preview.
4. The first administrator types the node identifier and confirms.

If the preview ends first, start again from step 2. Nobody can approve their own command.

Today the page shows both actions as unavailable, also with the switch on: no contract
between the game and the portal carries the drain receipt of step 1 yet, and the portal does
not accept one typed by hand. Leave the switch off until that changes.
