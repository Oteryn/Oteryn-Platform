PLAT3 account closure
====================

Governing Game source is Oteryn/Oteryn-Game at
553802fa149ff774b5313f3fcaa45a160e3f17ef:
OTERYN_GAME_ACCOUNT_DELETION_FINALIZATION_V1.md, its account-deletion fixtures,
plat3_authority.proto AccountClosureDecisionV1, GAME_EVENT_FOUNDATION_REGISTRY.json
(event 7 only; 6/10/11 belong to other modules), CROSS_REPOSITORY_CONTRACT_LOCK.json.
All Game inspection uses this immutable SHA. No Game files are changed.
fixtures/SOURCE.md records the exact byte/hash provenance and explains that the
source fixtures contain no signatures; synthetic signing material is test-only.

Production composition
----------------------

Serve and worker use `bin/oteryn-portal/src/account_closure.rs`.
`PORTAL_ACCOUNT_CLOSURE_ENABLED=true` installs the Game boundary around the
password and sudo checks, financial and email blockers, and credential
revocation. New requests also require `PORTAL_ACCOUNT_TERMINATION_ENABLED=true`,
account login, and an enabled LCFA publisher whose source authority matches the
closure authority. Pausing intake retains the Game
worker and private routes for existing requests. Turning off the Game boundary
keeps browser status available and allows cancellation before a Close command
has been issued. Both flags default to off.

Game pulls the existing CC direction: POST character-commands/pending and /read,
with v1 request wrappers, then publishes to /receipt. Closure v2 uses the same exact route names and command
identity. The private `account-closure` and `account-closure/watermark` routes
accept the contract's canonical snapshots and watermarks, and
`account-closure/lifecycle/read` serves lifecycle state. The same Platform
listener mounts the LCFA snapshot and watermark routes under a separate
certificate identity. These Game-facing routes require the private mTLS listener.

The required BASE_URL is the advertised HTTPS Platform origin the Game consumer
calls. There is no Game-host push endpoint in the pinned contract, so no outbound
Game API has been invented. The actual TLS 1.3 / HTTP 1.1 listener validates the
client CA and exact configured DER leaf SHA-256. It alone inserts VerifiedClient.
The Character client and LCFA publisher pins must differ; a forged header cannot
establish either identity. The Character mTLS identity authenticates receipts, snapshots
and watermarks. The 64-byte signature columns store SHA-512 checksums of the
authenticated bytes, which the finalization transaction recomputes.
Only file paths to server secrets are configured; no secrets are stored here.

Every command and lifecycle generation commits under the Platform account lock.
The due worker rechecks blockers before committing CloseAccount. Once issued,
the command fences primary and backup email-change requests until cancellation.
CloseAccount commits in a separate transaction, so missing proof
cannot roll back issuance. The pending rescan retains expired unreceipted commands.
An authenticated terminal expired/stale refusal may produce a fresh immutable Close attempt
using the reconciled recovery floor. Source revisions are serialized across accounts.
The final transaction rechecks blockers, current recovery fence, receipt/hash/proof,
current closure snapshot/watermark, and the independently authenticated complete
empty LCFA pair. It revokes credentials, enqueues the exclusive FINALIZE resolution,
and sets finalized_at atomically. Cancellation uses the same lock, invalidates the
proof generation and enqueues CANCEL if a Close exists. Its UI says restoration
pending until the matching authenticated cancellation receipt and snapshot are retained;
old sessions are never restored. Cancellation before issuance needs no remote undo.

Recovery is a real transaction-bound adapter: it locks the native restore barrier,
denies unacknowledged restore notices, and checks immutable command/receipt history
against the explicitly configured reconciled nonrollback recovery floor. Unknown,
missing or downgraded generations stay pending. An operator must reconcile a Game
restore and supply its current floor; enabling a flag never performs reconciliation.
Projection gaps/conflicts remain quarantined, higher epochs withdraw old proof, and
freshness cannot repair conflicting evidence. No timeout guesses a Game outcome.

Owner defaults (decision 2026-11-06)
-----------------------------------

- Accept the candidate v2 command/private projection variants, reversible quarantine,
  Game domain restoration/final disposition and exclusive CANCEL/FINALIZE decisions.
- The configured flow accepts requests from accounts with characters. The
  `postgres_delete_with_character_creates_pending_game_closure` regression
  checks that intake creates pending Game work and leaves the character
  projection intact. Game detaches the characters, and Platform finalization
  requires a committed receipt and proof of an empty character projection.
- Grace: 14 days, overridable by existing PORTAL_ACCOUNT_TERMINATION_GRACE_DAYS (1..90).
- Command attempt TTL: 300 seconds; MAX_PENDING: 40; freshness: 30 seconds;
  uncertainty: 1 second. Config overrides may tighten TTL/backlog/freshness bounds.
- Worker interval: 5 seconds, configurable 1..60. Domain side effects are never
  executed on a page-render request or under an account-lock network exchange.
- FINAL_DISPOSITION_POLICY defaults to `game_verified`, overridable to `hold` to
  retain quarantine and deny FINALIZE while still allowing cancellation. This is
  the conservative override for unsettled physical/financial disposition.
- Physical erasure is Game-owned after authenticated FINALIZE, not a Platform timer.
  The conservative default is no Platform deletion of gameplay or financial facts.
  Outstanding bank funds/entitlements and unresolved guild/house/market obligations
  require Game's owner-domain disposition; absence of its committed proof blocks.
  There is no unsupported Platform policy field added to the immutable CC wire.
- Authoritative command, receipt, generation and non-reuse evidence is retained
  separately from the registry's P90D audit payload. The enabled worker expires
  only local audit copies, measured from the original Game decision, and preserves
  all authoritative receipts and generations. No retry resets retention.
  Domain financial retention and legal holds remain with their owning retention
  policy. AccountClosureDecisionV1 is staged atomically with the retained receipt;
  this consumer does not invent a Game EventEnvelope or become a Game audit producer.
- Conflicts require explicit operator reconciliation while closed/pending. No
  automatic repair, donation, forfeiture, name release or speculative refund is chosen.
- No recovery generation or certificate identity has a fabricated
  default. Those are required deployment facts, not owner-policy decisions.

Configuration inventory and the exact local transport are in e2e/ENVIRONMENT.md.
The fixture-backed producer under e2e runs outside production, uses generated
throwaway certificates/keys, and asserts every pinned fixture hash. Playwright drives
registration, verification mail, login, sudo, CSRF, deletion request, elapsed grace,
real worker, mTLS Game publications, final account closure and login refusal in pl/en.
The identity crate tests exercise header-free publications through the guarded router.
The test clock advances only its own original deadline before issuance, never proof.
Game kick/lease/domain race conformance still belongs to the real Game producer.

Rollback: disable the closure feature and retain authoritative replay state. Never
rewrite immutable commands or erase the only evidence of an already executed close.

### Legacy staff invite retention

For invites that predate issuance attribution, the upgrade recovers the
recipient when their primary address has been continuously verified since
issuance and no other open account holds it as a verified backup. At the
30-day disposal sweep, the worker redacts the recovered address and removes
its delivery job after any lease ends. The invitation ID and request key
remain in place. The 35-day post-expiry sweep also covers these invites.

If an account finalized before the upgrade, a database operator with
independent evidence of ownership at issuance can call
`platform_attribute_legacy_staff_invites(closure_id, verified_invite_ids)`
as the function owner before disposal. Pass one to 100 IDs. The function
returns the number of unaccepted invites that predate finalization and match a
disposal address digest. After disposal, use the existing
`platform_erase_legacy_staff_invites` function with independently verified IDs.

Retention archive
-----------------

The worker removes three kinds of old data and stores an encrypted copy of each
row first, in the same transaction:

| Data | Removed | When |
| --- | --- | --- |
| `account_email_change_mail` | the row | 90 days after the address change was cancelled, reverted or could no longer be rolled back |
| `account_email_changes` | old, new and previous backup address | the same, and no referral invitation refers to the addresses |
| `player_reports` linked to a sanction or sanction review | evidence text and staff notes | 12 months after the case closed or its appeal was decided, with no active sanction or open appeal |

A sanction without an end date counts as active until it is revoked, so its
evidence stays. Rows linked to an already disposed account also stay.

Settings, read by the worker:

- `OTERYN_RETENTION_ARCHIVE_ENABLED=true` registers the hourly job. The default is off.
- `OTERYN_RETENTION_ARCHIVE_KEY` is 32 random bytes as 64 hexadecimal digits.
  Without a valid key nothing is removed and the job reports an error. Keep the
  key as long as copies exist. A copy can only be read with the key that wrote it.

Copies are purged after 90 days (`ARCHIVE_DAYS`) while the job is enabled, even
if the key is missing. Turning the flag off also stops this purge. Account
disposal always removes every copy that concerns the account.

An operator can list the copies for an account and restore one. The commands
need the database address and, for a restore, the key. The actor needs
`admin.access` and `audit.view`, plus `admin.roles.manage` to restore.

    oteryn-portal retention-archive list --actor <uuid> <account-id>
    oteryn-portal retention-archive restore --actor <uuid> <archive-id>

Listing never shows content. A restore is refused if the source data exists,
and it is recorded in the audit log. The copy then stays for another 90 days,
and the cleanup leaves the restored row alone during that time.

Payment, wallet and ledger records are not covered. They are kept for five
years, pending confirmation by an accountant.
