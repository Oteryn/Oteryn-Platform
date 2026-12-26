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

`status` and `start` are issued without delegation, approvals, preview or dry
run. `start` carries the requester's step-up time and the node confirmation.
`stop` and `restart` are issued as described under [Stop and restart](#stop-and-restart),
also without delegation. No other verb is issued.

## Authority at signing

The requester is checked again when the command is signed: the account must
still be active and verified and hold the panel and host permissions, and the
configured node must be unchanged. Otherwise the command is withdrawn, audited,
and nothing is signed. The step-up is not checked again: it is at most 300
seconds old when `start` is requested, and may therefore be up to 420 seconds
old at signing. `stop` and `restart` are stricter, see below.

## `POST /internal/v1/host-commands/receipts`

Request: the signed `HostReceipt` unchanged, at most 65536 bytes. Every member
of the ADM-03 schema is present. `impact` is `null` except on a `succeeded` receipt
of a dry run, where it is required. `last_consumed_seq` is present on every `rejected` receipt and on no other.

A `rejected` receipt answers a command that the supervisor authenticated but
refused before admission. Its state is `unknown`, its safe point is
`before-effect` and its error is not a retryable one. It is final: the host never
admits the same bytes later, and the next attempt is a new command.

Only final statuses are accepted: `succeeded`, `failed`, `rejected`,
`cancelled`. Identity is `(host_id, command_id)`.

| Condition | Answer |
| --- | --- |
| Recorded, or the same bytes as the recorded receipt | 204 |
| A different body for a command that has a receipt | 409 |
| Unknown or unverifiable signer, expired receipt key, bad signature, malformed document | 400 |
| Not final, or no signed command with this id, node, sequence and request digest | 422 |
| An `impact` that is missing, not expected, or not that of the dry run it answers | 422 |

A receipt that arrives after `expires_at`, or after the command was withdrawn,
is still recorded. If it shows that the host executed the command, another one
still open with the same number can only be refused: the Platform withdraws it in
the same transaction and audits it. Its own receipt is still accepted later. A
refusal does not say which command took a number, so it leaves the other command
open.

The page reports the host state only from a receipt whose `recorded_at` is recent
and at most 30 seconds ahead of both the current time and the time it arrived. A
`rejected` receipt observes nothing and does not replace an earlier report.

## Sequence and unknown outcomes

The Platform signs the last consumed sequence plus one. `succeeded`, `failed` and
`cancelled` mark the command's sequence consumed. A `rejected` receipt consumes
nothing; its `last_consumed_seq` is what the host has consumed, so one refusal is
enough to catch up after a Platform restore. The Platform keeps the highest value
it has seen and never goes back: a late receipt can only name an older one.

After `expires_at` without a receipt the command stays open and is shown as
waiting for the host's answer. A host command may run for up to 330 seconds, so
staff may withdraw an unanswered command only from `expires_at` plus 330
seconds. A withdrawal does not consume the sequence: a command the host never
admitted is refused after expiry, and the next command reuses the number. A
withdrawn command the host did execute is reconciled as described under
`pending`. After a signed `start`, `stop` or
`restart` that is not a dry run is withdrawn without a receipt, the Platform refuses
another one until a later command returns a receipt that is not `rejected`.

## Stop and restart

Both are R4 in ADM-03 and have a separate switch,
`OTERYN_ADMIN_HOST_LIFECYCLE_TRANSITIONS_ENABLED`, off by default. The relay sees two
ordinary envelopes, each with its own command id and sequence:

1. **Preview.** `dry_run` is `true`; the action carries `drain_receipt`. The envelope has
   the requester's step-up and no approval, preview digest or node confirmation. The
   `succeeded` receipt carries the signed `impact`. The Platform recalculates its `digest`
   and requires the same command, host, node, action and environment, no delegation and an
   end at most 120 seconds after `recorded_at`. It stops using the preview at that end, or
   120 seconds after the receipt arrived if that is earlier.
2. **Real run.** `dry_run` is `false`, with the same action and reason. The envelope names
   the requester with a step-up, exactly one approval, the preview's digest and the node
   confirmation. `expires_at` is never after the end of the preview, so the lifetime can be
   shorter than 120 seconds.

The approval is given on the newest preview by another account with the same permissions
and its own fresh step-up, and it is valid for that preview only. An account cannot
approve its own request; the database refuses it as well. One preview allows one real
run, by its requester.

When a command is signed, the Platform checks again both accounts, the node, the switch, the end
of the preview, a step-up of at most 300 seconds and an approval of at most 1800 seconds
before `not_before`. If one fails, the command is withdrawn, audited, and nothing is
signed.

## Open points

- Nothing brings a drain receipt to the Platform. ADM-03 requires its digest in every
  `stop` and `restart`, but the pinned `world.save_now` result has only `save_receipt_id`
  and `saved_at`. Until a Game contract carries the digest, the page shows both actions as
  unavailable, and the Platform refuses to request them. A digest is never taken from a
  form.
- A preview lives for at most 120 seconds, and the approval, the confirmation and the
  collection by the relay have to fit in that time.
- The supervisor sends no receipt for a refusal that is not final or not
  provable: a retryable error, a command that is not valid yet, an idempotency
  conflict, a refusal before or at the signature check or by policy, local trust
  or target, and any refusal while it holds 256 unexpired ones. Such a command
  stays open until staff withdraw it.
- The consumed number never goes back. A host that lost its own state, for example
  after a reinstall, refuses every later command as `out-of-order` until an
  operator restores its state or resets the Platform's number for that host.
- Game has not built the relay process that calls these routes.
