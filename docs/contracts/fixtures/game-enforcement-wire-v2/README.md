# IP ban command wire v2 fixtures

Synthetic vectors for sections 1 and 3 of the
[IP ban ownership amendment](../../OTERYN_V2_IP_BAN_OWNERSHIP_AMENDMENT_2026-11-29.md).
All addresses are from the documentation ranges `192.0.2.0/24` and `2001:db8::/32`,
and all identifiers are made up. Every file holds the exact bytes, without a newline
at the end. The v1 vectors in `../game-enforcement-wire-v1/` are not changed.

| Route | Request | Answer |
| --- | --- | --- |
| A1 `stream/read` | `stream-request-first.json`, `stream-request-next.json` | `stream-page.json`, `stream-empty.json` |
| A2 `commands/read` | `read-request.json` | `command-apply-ipv4.json` |
| A3 `results` | `result-*.json` | `result-ack.json` |
| A4 `reconcile/read` | `reconcile-request.json` | `reconcile-page.json` |

`stream-page.json` carries the five `command-*.json` files in publication order. Each
`command_digest` is the SHA-256 of the command file with the same operation, and
`result_digest` in `reconcile-page.json` is the SHA-256 of `result-applied.json`.
`result-pending-expiry.json` comes before `result-expired.json` for one operation.

The files below must be refused. The portal answers an invalid request or result with
`400` and an empty body. The game must refuse an invalid command or page and must not
move its cursor past it.

| File | Route | Why it is invalid |
| --- | --- | --- |
| `invalid/command-range.json` | A1, A2 | a range is not one host |
| `invalid/command-ipv4-mapped.json` | A1, A2 | an IPv4-mapped address must be written as IPv4 |
| `invalid/command-ipv6-not-canonical.json` | A1, A2 | IPv6 must be lowercase RFC 5952 with the longest zero run compressed |
| `invalid/command-ipv6-zone.json` | A1, A2 | a zone is not part of an address |
| `invalid/command-v1-target.json` | A1, A2 | the v1 account and character members replace the address |
| `invalid/command-version-1.json` | A1, A2 | an `IP_BAN` command has version 2 |
| `invalid/command-replace-without-prior.json` | A1, A2 | `REPLACE` names the revision it replaces |
| `invalid/command-expire-with-reason.json` | A1, A2 | `EXPIRE` has no reason and no interval |
| `invalid/stream-page-checkpoint-order.json` | A1 | checkpoint members are out of order |
| `invalid/stream-page-no-checkpoint.json` | A1 | a v2 page always has a checkpoint |
| `invalid/stream-request-v1-schema.json` | A1 | v1 schema on a v2 route |
| `invalid/stream-request-v1-cursor.json` | A1 | v1 cursor on a v2 route |
| `invalid/stream-request-stale-epoch.json` | A1 | the epoch is not the epoch of the journal |
| `invalid/stream-request-limit-zero.json` | A1 | the limit is 1 to 500 |
| `invalid/stream-request-extra-member.json` | A1 | unknown member |
| `invalid/read-request-not-uuid7.json` | A2 | the operation is a UUID version 7 |
| `invalid/result-online-applied.json` | A3 | a ban works on the next admission only |
| `invalid/result-v1-capability.json` | A3 | not the v2 capability |
| `invalid/result-target-code.json` | A3 | a character code is not allowed for an address |
| `invalid/result-applied-without-end.json` | A3 | an active ban has an end |
| `invalid/result-pending-for-apply.json` | A3 | pending expiry answers `EXPIRE` only |
| `invalid/result-with-space.json` | A3 | not canonical JSON |
| `invalid/result-member-order.json` | A3 | members are out of order |
| `invalid/reconcile-request-limit-501.json` | A4 | the limit is 1 to 500 |
