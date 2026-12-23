# Transaction locks and live mutation authority

Start `mutation_budget` **before the first lock** on every transaction that will
join RBAC, including shared operator issuers. Repeated calls retain the same
three-second database-clock deadline. Acquire on the caller's connection and
retain locks through domain changes, audit and commit. A fresh transaction must
never inherit another transaction's deadline.

The hierarchy is a precedence table, not numeric advisory-key order. Independent
domains omit the levels they do not use. Reacquisition of an already-held lock
is harmless; upgrading a shared lock while holding a later resource is forbidden.
New, private rows are written after acquisition; they are not existing resource
rows to wait for. Resolve immutable ownership without a lock, acquire the full
account set in UUID order, then verify the binding again under resource locks.

| Order | Lock / namespace | Rule and takers |
|---|---|---|
| 1 | Bazaar moderation gate `64002` | Shared for all Bazaar transaction entry points, **before account adapters**, listing locks and issuer rows. Exclusive for **every** staff command before `lock_staff_target`; never upgrade shared to exclusive. This separates listing-first trades (account `FOR SHARE`) from staff account `FOR UPDATE`. |
| 2 | Bazaar existing listing / command target rows; gift-code resources | Listing, then invalidation request/report. Staff prepares these before actor/RBAC. Traders retain the listing before locking its discovered participants; creation inserts a new private listing. Gift redemption takes request key 55 → code row → batch/account key 56 before account rows on both browser and internal paths. |
| 3 | `accounts` rows, `FOR SHARE`, `FOR NO KEY UPDATE` and `FOR UPDATE` | UUID order for the entire participant set; strongest required mode first. Bazaar Accounts::prepare includes previous leaders, selected offers and the bounded refund batch before any single-account check. RBAC and role writers use `FOR UPDATE`; account eligibility ports use `FOR SHARE`, and web character creation uses `FOR NO KEY UPDATE`. Collection PvP prepares every participant (including tournament entrants) before any actor check or domain row; it verifies the discovered binding again under the domain lock. Browser rotation prepares both previous and new accounts before its session UPDATE. No late upgrade. |
| 4 | Domain resource acquisition | Character issuance fence `22005160000` (exclusive creation/commands, shared player-data admission), then restore protection/command rows; account locks precede issuance on both creation and admission. Payment intents (account before intent, then order/top-up binding; provider and worker paths use the same edge as staff reconciliation). Download publication channel pointers precede RBAC. Events, announcements, news/media/pages, wiki guides/slug reservation, world publication pointers, support tickets/sanctions/workflows, MFA reset evidence and target-session rows. Prepare existing targets through `authorize_mutation_with_resources*`, or revalidate on the same transaction after a retained target wait. |
| 5 | RBAC fence `71010` | Exclusive canonical mutation/role writer; shared bootstrap operator reader. Account and prepared domain locks precede this fence. Download publication uses the canonical account/resource helper and rechecks `downloads.manage` under this fence before installing a release. Shared issuance retains this fence while acquiring the bootstrap authority, under the same acquisition deadline. |
| 6 | Durable session and MFA rows | Session → enrollment → grant; lock first, then evaluate database-clock expiry, security generation, password binding, account eligibility and permissions. Revalidate after subsequent resource waits before accepting effects. |
| 7 | Bootstrap authority, catalog activation pointer, MFA reset request rows, domain effects, ledgers, outboxes and audit | Bootstrap issuance joins RBAC before its authority row and checks permission after that wait. Catalog activation joins RBAC before waiting on its pointer; purchases take accounts then the pointer and never join RBAC. Retain the earlier authority/resource locks. Any additional blocking adapter call must be followed by same-transaction revalidation before commit. |

## Advisory-lock inventory

This table includes keys in SQL migrations (including historical/replaced trigger
bodies). `hash(seed)` means `hashtextextended(binding, seed)`; bindings are scoped
by the owning domain. Different domains do not acquire each other's namespaced
request keys. Within an operation, request serialization precedes its existing
row locks; account sets and wallet sets are ordered by UUID.

| Namespace / keys | Protected resource and acquisition order |
|---|---|
| `64002` | Hierarchy level 1. Migration `20261115110004_fix_04_scheduling.sql` installs statement gates **before implicit listing/bid row locks**, and an INSERT row gate. `20261105230107_t64_moderation.sql` contains the earlier row trigger. Application entry acquisition establishes `mutation_budget` first and makes every trigger reacquisition shared and reentrant. Applied migrations are unchanged. |
| `64001`; hash `64` | Bazaar fee revision / report request serialization before corresponding target writes. |
| hash `57`, `59`, `60`, `61`, `64004`, `64005` | Bazaar offer, character/item request, search, destination and subscription serialization, under the moderation gate. |
| `22005160000` (also `22_005_160_000`) | Character command publication/receipt and player-data ownership fence; after the complete account set (account → issuance fence on character creation, player-data admission and service receipts) and before existing command/order rows and wallet effects. Restore protection and request serialization precede acquisition as listed by the owning domain. Also taken by the character-command publication trigger in `20261115110004_fix_04_scheduling.sql`. |
| hash `46`, `47` | Character request/actor serialization before character command/ledger writes, under restore protection. |
| hash `71102`, `12`; `20261105220206` | Page slug, media name, wiki slug reservation; canonical account → resource callback → RBAC. |
| `281510004` | Catalog CLI audit serialization in its separate audit transaction; establish `mutation_budget` before acquisition. |
| `5600`, `5601` | Referral graph/campaign serialization before referral rows. The campaign `5600` trigger in `20261111140004_n012_campaign.sql` is included. |
| hash `27` | Premium: account → premium authority row → request serialization, both standalone and caller-owned staff effects. Staff retains the actor/subject account set and RBAC and revalidates after the adapter returns. |
| hash `55`, `56` | Gift redemption: request 55 → code row → batch/account 56 → account (browser UPDATE, internal reward adapter). Start `mutation_budget` before request 55. Browser admission is unlocked; active/verified status is rechecked after both resource waits. |
| hash `29`; `(29,1)` | Purchase and delivery serialization before owning domain rows; staff effects retain their prepared account set and RBAC. |
| `65001`; hash `70` | Statistics promotion/retention singleton and watch request, before corresponding statistics rows. |
| hash `72`, `73`, `74`, `729`; `81005230117` | Player-data source/session/cut/share/places serialization, then projection rows. Ownership reads retain the shared character issuance and restore fences. |
| hash `83` | Party post owner/request serialization before post writes. Staff moderation prepares the post through the RBAC resource callback. |
| hash `20261222` of the character ID | Dispatch of a staff correction or placement of one character (`control/placement_commands.rs`): ordered accounts → RBAC → command intent row → shared projection rows → this key, then the request insert. Projection writers never take it. |
| Session lease `94000004`; hash `91`, `92`; `94000003` | Collection PvP request/character and league lifecycle serialization before game/league rows. Shared league readers never upgrade. |
| hash `90105`; hash `0` of `payment_provider_webhook:` binding | Coin purchase claim / provider webhook request before payment/claim effects. |
| hash `0` email/identity/abuse bindings; hash `0` of `native-recovery-locator:` | Identity registration/abuse and native locator serialization before corresponding identity/locator rows. |
| Arbitrary signed 64-bit admission key | First eight digest bytes in `gameauth/admission/store.rs`; request serialization before admission authority rows. |
| `715110005` | Native signing trust publication before trust/rotation rows. |
| hash `0` of `admin-control-ownership`, `admin-control-http`; hash `17` | Control ownership → HTTP ownership → scope/request serialization; no RBAC acquired by workers. Staff console revalidates after ownership waits. A sign-in on an anonymous session holds both keys shared and rechecks the locked session row; if that row has an account or a referral code it rolls back and starts again with the exclusive HTTP key. |
| `71140001`, `71140002` | Analytics ingest/retention and migration schema serialization before analytics fence/watermark rows; SQL up/down migrations included. |
| hash `15120016` reminder JSON array | Reminder idempotency trigger in `20261115120016_fix_a2-15-migrations_reminders_and_expiry.sql`, before reminder uniqueness checks. |
| `(20261124, day)` | Audit evidence day: sealing (`admin/audit_evidence/store.rs`) takes it exclusively; the evidence triggers in `20261124130006_gap66_audit_evidence.sql` try it shared. |
| hash `20261207` | Operator command request by operation ID, after RBAC and before the command rows (`control/commands.rs`). |
| hash `0` of `admin-control-delivery-identities` | Delivery identity writers, before the logical and transport tables are checked, including identities with no row yet. |
| hash `93` | Collection PvP fixed-set purchase by account and set, before the purchase row. |
| hash `431` | Wallet operation key shared by the coin and Store routes, before the first effect; `20261201150000_market_recovery_admission.sql` tries it and reports the key busy. |
| hash `0` of `season-pass-buy:` / `season-pass-claim:` | Season pass purchase and claim by operation ID, before the progress and claim rows. |
| hash `0` of `coin-refund:` | Refund request ID across both booking tables, after the purchase is prepared. |
| hash `64601`, `64602` | Stripe evidence for one payment intent; reconciliation scan per environment and merchant (try lock). |
| hash `64007` | Bazaar ending-soon notification boundary per listing, also taken by the notice trigger in `20261128124400_gap_store_9_bazaar_portal_notices.sql`. |
| hash `0` of `native-world-routes:` | World route publication (exclusive) and admission readers (shared), before channel rows. |
| hash `0` of `outbox-schedule:` | Outbox scheduler per schema and job kind. |
| hash `22005162001` | Account export preparation, one at a time per owner (try lock). |
| `('puzzles_daily' oid, day)` | Daily puzzle day: publication exclusive, readers shared. |
| Session `(29, 'store_active_catalog' oid)` | A native Store listener holds it shared; writers of the active revision try the exclusive form (`20261218160040_store_native_catalog_pin.sql`). |
| Session `(121250, 'pd_report_preferences' oid)` | Weekly report worker presence, shared. |
| Session hash `0` of the schema and email-change role | Web and worker presence for email change, shared. |
| Session migration keys (`db/lib.rs`) | One migrator at a time: the portal key and the SQLx key. |
| Signed 64-bit source key; `(1467, hashtext(operation))` | Entitlement issuance: operation, then source (`20261209120000_ent_6_entitlement_issuance_functions.sql`, `store/entitlement_ledger.rs`). |
| Test-only `600`, `64006`, `326787645`, hash `90101`, hash `7321`, `hashtext` webhook keys | Fixture barriers/ledger serialization; not production lock participants. Tests that deliberately hold `71010` are blockers, not mutation implementations. |

## Authorization after waits

`authorize_mutation_with_resources*` acquires ordered accounts, runs the bounded
resource callback, joins RBAC, and checks current session/MFA/account/permission
state on that connection. Plain `Authorizer::check` is admission-only. It cannot
justify a write after a database wait. `MutationAuthorization` carries the trusted
adapter, not an authorization result cached before a wait.

Retaining RBAC prevents role changes, but **does not stop time**: session and grant
expiry must be checked after the last relevant wait even when resource contents
and optimistic versions did not change. Roll back domain effects if a later
adapter wait causes revalidation to fail. Never acquire another pool connection
while retaining mutation locks, and never start a new acquisition budget inside
an adapter.

## Implicit locks and test isolation

The hierarchy includes implicit UPDATE/DELETE tuple locks, foreign-key checks and
trigger calls. A session UPDATE can acquire its tuple before the authentication
trigger requests the account; the browser rotation entry point must prepare the
ordered account set first. Request-memory mutexes must not be retained while
waiting for those accounts, because caller-owned authentication transactions
already retain the account before accessing that same request memory.

Collection PvP's account eligibility function takes SHARE locks. Those still
conflict with an ordered RBAC writer's UPDATE locks, so challenge, accept, play
and tournament start prepare the full UUID-ordered participant set. Tournament
start discovers entrants without locks, prepares their accounts, then verifies
that the entrant set is unchanged under the tournament lock; a changed set
refuses rather than taking a new account out of order.

PostgreSQL tests taking database-global advisory keys must acquire
`oteryn_db::test_support::global_lock_guard().await?` (or `.unwrap()` in modules
that allow it) at test entry, before fixtures, and retain it through cleanup.
The guard does not serialize actors inside a test. Interleavings use bounded
polling of `pg_locks` or `pg_stat_activity`/`pg_blocking_pids`, with explicit
failure messages, never sleeps. Run Cargo tests under `timeout 1200`.

Payment delivery and both generic/native provider webhooks locate immutable
intent ownership without a lock, retain that account before the intent, then
verify the binding and evaluate current eligibility after the intent wait. Staff
reconciliation already follows account → intent; an intent-first delivery would
form the opposite edge. The browser top-up worker uses the shared three-second
budget, replacing its former independent 10 s/20 s acquisition limits.

Character service issuance and receipts retain the account before the exclusive
`22005160000` publication fence and existing command/order or recovery-credit
rows. Receipt writers join the fence before their command UPDATE; its INSERT-only
publication trigger cannot establish receipt ordering. Issuance must not retain
a recovery credit or wallet effect while waiting for a receipt's publication
fence. The same transaction-wide budget starts before restore protection.

Referral account eligibility is a locking function, including when called from
an aggregate or a WHERE clause. Prepare the full UUID-ordered SHARE set before
function evaluation; planner/heap/index order and the input array do not define
lock order. Campaign paths that already retain their complete stronger set
reacquire it without upgrades.
