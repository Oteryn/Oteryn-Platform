# Private watches

`PORTAL_STATS_WATCHES_ENABLED=true` opts into routing. Default: disabled (404).
Verified players can issue a session-bound bearer at `/{lang}/account/stats-watches`.
It is scoped to the watch API, expires within one hour, and is replaced by issue
or invalidated by revoke or session rotation. List and subscribe recheck that
credential inside the operation transaction. The API accepts only
portal-issued credentials.

Bearer-only `/api/v1/stats/watches` supports GET, POST and DELETE. Cookies do
not authorize requests. POST and DELETE accept exactly `target_kind`
(`character` or `guild`), `target_id` (non-nil UUID) and `event_kind` (`online`,
`level_up`, `death`, `guild_change`). IDs stay inside the authenticated private
surface; this API does not expose public lookups or URLs by canonical identity.
An adapter must resolve accepted canonical identities, never mutable names.
No public watch counters, follower lists or target existence errors are exposed.

Successful mutations return 204 and are idempotent. Missing/invalid bearer:
401; malformed JSON or invalid ID: 422; denied/unknown target or unavailable
policy/storage: 503 with no details; body ceiling: 1024 bytes. GET returns only
subscriptions passing current disclosure policy. All responses use private,
no-store caching. Requests have a database-backed 60/minute/account budget
(429), and subscription creation has a serialized 100/account ceiling.
Removal remains possible after the subject becomes hidden. The credential page
uses the standard browser session and CSRF middleware. It displays whether the
account has saved watches and can remove them all without resolving targets.

## Qualified G-4 death watches

Set `PORTAL_STATS_WATCHES_G4_QUALIFIED=true` only after the exact G-4 death,
public profile and ownership source configuration has been qualified. Both
environment selectors must permit testing/preproduction. The watch job also
requires `PORTAL_PUBLIC_PROJECTIONS_ENABLED`, `PORTAL_DEATHS_V2_INGEST_ENABLED`,
`OTERYN_CHARACTER_PROFILES_ENABLED`, `OTERYN_LCFA_ENABLED`, their configured
source authorities, and the notifier's standard unsubscribe configuration.

The configured source supports character death watches. It reads the G-4
occurrence and current profile behind same-epoch completeness, requires
current unique ownership and saved death visibility, and advances a durable
cursor with the notification transaction. Initial and rebuilt cuts, stale or
ambiguous sources, and any change in the privacy cut establish a new baseline.
An occurrence is eligible only in the newly complete window and after the
watch and the prior visible cut. The cursor and per-recipient occurrence
receipt make retries safe. Privacy revisions are checked again under a lock
that spans commit. The ordinary notifier handles preferences and email jobs.

T36 currently exposes news, security and support categories. Watches use the
optional news preferences and never security's mandatory delivery. Messages
use Fluent Polish/English resources and contain only a generic watch-list
reminder, without target identifiers, names, event type, event details or deep
links. This durable content remains safe after a later privacy restriction;
current subject information is read only through the policy-filtered API.
A dedicated watch preference/category requires an extension of T36's public API.

No matching Laravel character/guild-watch route or authoritative watch HTTP
contract exists. Marketplace watches are a separate mechanic. Privacy is governed
by `OTERYN_V2_PUBLIC_GAME_DATA_PROJECTION_CONTRACT.md` (independent privacy
revision/cutoff, no stale allow resurrection) and plan §5.7. Presence uses its separate
family. Level and guild snapshots require independently qualified transition
and event-time disclosure evidence before alerting.

Tests: `PORTAL_TEST_DATABASE_URL` selects isolated PostgreSQL schemas. With it
unset, the database tests print a skip notice. No query macros were added.
