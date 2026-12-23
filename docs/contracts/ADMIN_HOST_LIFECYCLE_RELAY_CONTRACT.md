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
| On, but not testing/pre-production, settings incomplete or invalid, or the relay SAN shared with another purpose | 503 |
| Another client identity | 401 |
| Another `host_id` | 403 |
| Body over the limit | 413 |
| Malformed or unknown members | 400 |

## `POST /internal/v1/host-commands/pending`

Request, at most 1024 bytes: `{"host_id":"<HostId>"}`.

- 200 with the signed `HostEnvelope` as the whole body, to be passed to the
  supervisor unchanged.
- 204 with an empty body when there is nothing to do.

The sequence and the 120-second admission lifetime are assigned at the first
call that collects the command. `not_before` is set 5 seconds back, so that a
host clock slightly behind still admits it, but never before the `step_up_at` of
the envelope; `expires_at` is `not_before` plus 120 seconds. A request not
collected within 120 seconds is dropped and consumes no sequence.

The same bytes are returned on every call, **also after `expires_at`**, until a
receipt arrives or the command is withdrawn (by staff, or because a late receipt
consumed its number), so the relay may repeat a
delivery and can reconcile a lost receipt. The supervisor is idempotent by
command id: for an identical retry it returns its stored receipt, even after
expiry, and it never executes a command anew after expiry. While a signed
command is unanswered, no new command is signed.

One exception to "the same bytes": a withdrawal reuses the sequence number, but
the host may have executed the withdrawn command and lost its receipt, so it
refuses the next one. Once the open command is past its `expires_at` and there
are withdrawn commands without a receipt signed with the same number, the calls
take turns: each returns one envelope, byte-identical, the one offered least
recently. Every envelope in the turn is
expired, so it can never execute; it only lets the supervisor return its stored
receipt. The response shape and limits do not change.

Only `status` and `start` are issued, without delegation, approvals, preview or
dry run. `start` carries the requester's step-up time and the node confirmation.

## Authority at signing

The requester is checked again when the command is signed: the account must
still be active and verified and hold the panel and host permissions, and the
configured node must be unchanged. Otherwise the command is withdrawn, audited,
and nothing is signed. The step-up is not checked again: it is at most 300
seconds old when `start` is requested, and may therefore be up to 420 seconds
old at signing.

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

A receipt that arrives after `expires_at`, or after the command was withdrawn,
is still recorded. If it shows that the host executed the command, another one
still open with the same number can only be refused: the Platform withdraws it in
the same transaction and audits it. Its own receipt is still accepted later. A
`replay` rejection does not say which command took the number, so it leaves the
other command open.

The page reports the host state only from a receipt whose `recorded_at` is recent
and at most 30 seconds ahead of both the current time and the time it arrived.

## Sequence and unknown outcomes

The Platform signs the last consumed sequence plus one. `succeeded`, `failed`,
`cancelled` and a `rejected` receipt with `replay` mark the sequence consumed;
other rejections do not.

After `expires_at` without a receipt the command stays open and is shown as
waiting for the host's answer. A host command may run for up to 330 seconds, so
staff may withdraw an unanswered command only from `expires_at` plus 330
seconds. A withdrawal does not consume the sequence: a command the host never
admitted is refused after expiry, and the next command reuses the number. A
withdrawn command the host did execute is reconciled as described under
`pending`. After a signed `start` is withdrawn without a receipt, the Platform refuses another
`start` until a later command returns a receipt that is not `rejected`.

## Open points

- A refusal before admission (for example `expired`, `replay` or
  `out-of-order`) carries no receipt today, because only the supervisor holds
  the receipt key and it signs none for it. Game should sign these refusals as
  `rejected` receipts. Until then staff must withdraw such a command, and if the
  host did consume a sequence whose receipt is permanently lost (the supervisor
  no longer holds it either), the Platform cannot learn it and later commands
  stay unanswered.
- ADM-03 defines no way to read the supervisor's last consumed sequence. After a
  Platform restore each `replay` rejection advances the Platform by one only.
- No receipt test vector or receipt test key is published.
