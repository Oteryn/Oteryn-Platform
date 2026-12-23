# Host lifecycle relay contract

Status: **PROPOSED**. Platform side implemented for testing and pre-production;
not agreed for production. The signed documents are those of ADM-03,
`oteryn.admin-host-lifecycle.v1`; this contract adds only the two routes a relay
on the game host uses to carry them. The relay only calls out.

## Admission

Both routes use the internal TLS listener with a verified client certificate.
One exact DNS SAN is bound to one `host_id`. Requests are `application/json`
without transfer or content encoding.

| Condition | Answer |
| --- | --- |
| Facility off | 404 |
| On, but not testing/pre-production or settings incomplete or invalid | 503 |
| Another client identity | 401 |
| Another `host_id` | 403 |
| Body over the limit | 413 |
| Malformed or unknown members | 400 |

## `POST /internal/v1/host-commands/pending`

Request, at most 1024 bytes: `{"host_id":"<HostId>"}`.

- 200 with the signed `HostEnvelope` as the whole body, to be passed to the
  supervisor unchanged.
- 204 with an empty body when there is nothing to do.

The same bytes are returned on every call until a receipt arrives or the command
expires, so the relay may repeat a delivery; the supervisor is idempotent by
command id. The sequence and the 120-second lifetime are assigned at the first
call that collects the command. A request not collected within 120 seconds is
dropped and consumes no sequence.

Only `status` and `start` are issued, without delegation, approvals, preview or
dry run. `start` carries the requester's step-up time and the node confirmation.

## `POST /internal/v1/host-commands/receipts`

Request: the signed `HostReceipt` unchanged, at most 65536 bytes. Every member
of the ADM-03 schema is present; `impact` is `null`.

Only final statuses are accepted: `succeeded`, `failed`, `rejected`,
`cancelled`. Identity is `(host_id, command_id)`.

| Condition | Answer |
| --- | --- |
| Recorded, or the same bytes as the recorded receipt | 204 |
| A different body for a command that has a receipt | 409 |
| Unknown or unverifiable signer, expired receipt key, bad signature, malformed document | 400 |
| Not final, or no signed command with this id, node, sequence and request digest | 422 |

A receipt that arrives after the command expired is still recorded.

## Sequence and unknown outcomes

The Platform signs the last consumed sequence plus one. `succeeded`, `failed`,
`cancelled` and a `rejected` receipt with `replay` mark the sequence consumed;
other rejections do not. After a signed `start` expires without a receipt the
Platform refuses another `start` until a later command returns a receipt that is
not `rejected`.

## Open points

- ADM-03 defines no way to read the supervisor's last consumed sequence. After a
  Platform restore each `replay` rejection advances the Platform by one only.
- The relay must also return a signed `rejected` receipt for a command the
  supervisor refuses before admission; otherwise the command can only expire and
  the Platform cannot learn that it was not consumed.
- No receipt test vector or receipt test key is published.
