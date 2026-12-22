# GPO-6 — Character deletion status

## Character deletion status v1

**ACCEPTED** for test, pre-prod and staging under the 2026-11-28 decision.
Production activation requires a separate owner decision. This is the Game
contract for Platform's *Panel Proposed Game Operations* §2 and the deletion
rows of its *Panels Capability Matrix* at commit
`ebc8a14d5e4ddee046f5994f13d4e7068c4bddd7`.
[Panel operation §2](https://github.com/Oteryn/Oteryn-Platform/blob/ebc8a14d5e4ddee046f5994f13d4e7068c4bddd7/docs/contracts/PANEL_PROPOSED_GAME_OPERATIONS.md#2-character-deletion-finalization-and-status)
· [Capability matrix](https://github.com/Oteryn/Oteryn-Platform/blob/ebc8a14d5e4ddee046f5994f13d4e7068c4bddd7/docs/architecture/PANELS_CAPABILITY_MATRIX.md)

`character.deletion.status.get` version **1** is a synchronous R1 query over
`oteryn.admin-control.v1`. A case-scoped GM needs
`game.player.deletion.status.read`. Platform signs the case and the exact
world, account, character and deletion schedule. Game validates the signed
permission, intersects the world with its local allowlist and verifies the
exact account/character/world relationship from Character Authority.

Game-side activation requires a policy rule for a served world, the migration
and the existing `oteryn_game_admin_read` connection.

Omit `character.deletion.status.get` from the agent policy for the pinned Platform receiver.
The operation is absent from the pinned hello catalogue. A policy opt-in
would cause the receiver to reject the entire `/hello` with
`400 ADM_UNKNOWN_OPERATION`. Enable the policy only with a receiver that
supports the operation and its version.
[Pinned phase-2 catalogue](https://github.com/Oteryn/Oteryn-Platform/blob/a2be8f5606203bfa9d276dee7c53e547e9c500c3/portal-rs/crates/admin/src/control/catalog.rs#L220-L240)
· [Other advertised operations](https://github.com/Oteryn/Oteryn-Platform/blob/a2be8f5606203bfa9d276dee7c53e547e9c500c3/portal-rs/crates/admin/src/control/catalog.rs#L384-L394)
· [Pinned hello validation](https://github.com/Oteryn/Oteryn-Platform/blob/a2be8f5606203bfa9d276dee7c53e547e9c500c3/portal-rs/crates/admin/src/control/http.rs#L340-L368)

### Request

The closed `target` carries `world_id`, `account_ref` (the Game AccountId)
and `character_id` as canonical, non-nil UUIDs. Set `node_id` to null in the signed envelope.
WorldId is a placement scope. A ChannelId is outside this contract.
The closed `params` has exactly two required members:

| Member | Type |
| --- | --- |
| `schedule_operation_id` | Canonical RFC 4122 UUIDv7 from the Character Authority schedule |
| `case_ref` | 1–128 ASCII alphanumeric or `._:-` characters |

Use a fresh UUIDv7 `request_id` equal to `admin_operation_id` and the normal
signed query window of at most 60 seconds. `dry_run` is false and `approvals`
is empty. R1 has no dry-run, preview digest or approving actor.

### Result schema version 1

`succeeded` has exactly one of the closed bodies in
`character.deletion.status.get.result.schema.json`. Both carry `lifecycle`,
`deletion_effective_at`, `character_revision`, `projection_epoch`,
`projection_revision` and `source_observed_at`. Revisions and epoch are
positive decimal strings. Times are Unix seconds as decimal strings.
`DELETION_PENDING` reports the committed schedule even when its grace
deadline has elapsed. `DELETED` additionally carries `finalized_at` and
`tombstone_ref`, the original schedule UUID verified against the committed
finalization change. No names, login state or character details are returned.
The Game-side source observation and epoch/revision describe the scoped
record, while a feed watermark describes delivery completeness across
records. The read publishes only current-epoch, non-quarantined evidence
whose revision, lifecycle and schedule agree with the durable owner.

The query returns a terminal `succeeded`, `rejected` or `expired` envelope.
It has no progress variant. A refusal has a null result body.

| Refusal | Retryable | Meaning |
| --- | --- | --- |
| `DELETION_STATUS_UNAVAILABLE` | Yes | Character Authority cannot verify the requested schedule or its current evidence. A failed source read and absence of evidence cannot establish finalization. |
| `DELETION_SCHEDULE_SUPERSEDED` | No | Game verified that this subject's requested schedule committed and was cancelled. |
| `SCOPE_DENIED` | No | The supplied subject tuple has no matching current Character Authority scope. |
| `ADM_UNKNOWN_OPERATION` | No | The operation, version or environment is unsupported. |
| `ADM_SIGNER_UNTRUSTED`, `ADM_BAD_SIGNATURE` | No | Authentication failed. |
| `ADM_EXPIRED` | No | The request window failed or elapsed. The envelope status is `expired`. |
| `ADM_REPLAY` | No | The signed nonce has already been consumed. |
| `ADM_INVALID_PARAMS` | No | The query, case, scope or controls are malformed. |
| `ADM_FORBIDDEN`, `ADM_RISK_CLASS_MISMATCH` | No | Game policy denied the permission or required a higher risk class. |
| `ADM_CONTROL_MISSING`, `ADM_PREVIEW_STALE` | No | A locally raised R3/R4 minimum fails its shared verifier. Enable this read at R1. |
| `ADM_IDEMPOTENCY_CONFLICT` | No | The same logical ID was bound to a different intent. |
| `ADM_TARGET_NOT_FOUND` | No | The target world is outside the agent's configured world set. |
| `ADM_TARGET_UNAVAILABLE`, `ADM_INTERNAL` | Yes | Common agent persistence or verification error. |

Retryability describes whether a newly authorized read may succeed. Platform
never resends an operation ID. For transport-level conformance, a valid
logical replay with a fresh signed nonce returns the original immutable
receipt while subject scope still holds. A changed case, subject, schedule or
actor conflicts. Signer rotation preserves the single Platform issuer
namespace in the existing ADM v1 store.

Successful reads atomically retain the signed result and a ledger audit under
the logical read ID. The ledger retains the signed actor, case, subject and
schedule. Its ID links to the result and evidence revisions. Before that
transaction commits, Game checks the signed read permission and locks and
rechecks the subject against current Character Authority. Refusals use the
shared ADM refusal audit. An uncertain read-receipt commit remains unresolved
pending durable evidence. Character Authority's native command evidence keeps
NotIssued, ReadFailed, IssuedUnknown and Committed distinct. This lookup
provides evidence of a committed schedule or tombstone only where Game can
verify it. An unavailable status establishes no native command outcome.

### Staff lifecycle scope

This revision accepts the status read. Automatic finalization remains Game
owned under the existing Character Authority deletion path. Staff creation,
staff schedule and staff cancellation before finalization require an accepted
delegated Character Authority authorization and wire profile. A finalized
deletion is terminal under the current Game contract. The panel has no
finalization or post-finalization restoration command. The existing native
write path continues to own session-generation fencing and its offline checks.

### Fixture pin

Use `fixtures/gpo-6/` and the schema pair adjoining this document from the
same Game commit. The hand-off supplies that commit SHA. The fixture envelope
signatures use the repository's deterministic ADM test key. The top-level
file lock pins the exact fixture bytes.
