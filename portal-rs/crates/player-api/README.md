# Native bootstrap API

T17 owns `POST /api/v1/game-auth/tickets` and
`GET /api/v1/game-auth/native-characters`. Governing wire contracts are
`docs/contracts/OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md` sections 4 and 5.3
and design section 5.2. Golden shapes are checked against the Game client at
`857f15f376907c592bb28d854fccff18a15cdf87`.

`configured_router(pool, oauth, accounts)` takes the OAuth authority and the
account-state lookup from the caller. The binary (`bin/oteryn-portal/src/game_login.rs`)
passes the T16 `PlatformAuthority` (native client allowlist, generations and
atomic access-token consumption on the caller's connection) wrapped in the
sanctions `GuardedTickets`, so a suspended, closed or unknown account gets 401
and its token is not consumed. The character list reads the T18 projection
with `oteryn_characters::overview::configured_projection()`.

Flags, all off by default:

- `PORTAL_GAME_TICKETS_ENABLED=true` with `OTERYN_ENV` set to `testing` or
  `preprod` enables tickets, native character reads and the client directory.
- `OTERYN_LCFA_ENABLED` and `OTERYN_LCFA_SOURCE_AUTHORITY` configure the
  character projection for native character reads and authenticated directory
  reads.
- `PORTAL_LCFA_INTERNAL_IDENTITY` is the DNS SAN of the Game LCFA producer
  certificate. When set, LCFA snapshot and watermark ingestion is also served on
  the internal mTLS listener. The closure listener keeps its own ingestion; its
  `PORTAL_ACCOUNT_CLOSURE_SOURCE_AUTHORITY` must equal
  `OTERYN_LCFA_SOURCE_AUTHORITY`.

The gateway's `native-admissions` listener (`PORTAL_NATIVE_ADMISSIONS_ENABLED`)
uses `oteryn_gameauth::admission::NativeTickets` behind the sanctions
`GuardedAdmission`: it redeems tickets and checks the selected character
against the live projection. With permitted issuance
(`PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED=true` in testing or preprod), the
binary loads the grant signer from existing custody and trust configuration
(contract sections 7.3, 8 and 9). If issuance or signing is unavailable, the
issuer returns `NATIVE_LOGIN_UNAVAILABLE` and keeps the ticket unused.

`OAuthAuthority::verify` runs on the caller's transaction connection. It must
lock and verify the token, first-party client and authoritative account, check
scope, expiry, revocation and security generation, and return explicit active
account state. Consumption must revoke the access token and its refresh tokens
on that same connection. Ticket persistence and consumption commit together.
Character reads use `consume=false`, bind the projection to that account and
revalidate account and generation after the projection read. Unknown state denies.

Tickets contain 256 random bits, encoded without padding. Only SHA-256 digests
persist, with the native audience, account, both generations, expiry and future
redemption fields. A subsequent admission adapter must lock the ticket, verify
its audience, expiry, unused state and current account generations, then mark it
used on the admission transaction connection. T17 does not authorize admission.

Run the PostgreSQL tests with `PORTAL_TEST_DATABASE_URL` set. The tests create
isolated schemas.

## Client directory (T36b)

`GET /v1/client/directory` serves the accepted v1 contract in
`docs/contracts/OTERYN_V2_CLIENT_DIRECTORY_CONTRACT.md`. Requests without
Authorization receive public metadata and empty character arrays. A native
`game:ticket` bearer adds only the owner's LCFA characters on registered
worlds. Authenticated directory reads have their own budget of ten requests
per bearer per minute. The read rechecks the bearer without consuming it. Invalid bearers return 401. The disabled route returns
404. Stale owner data or a directory beyond the v1 limits returns 503. All
responses carry `Cache-Control: no-store, private`, `Pragma: no-cache` and
`Vary: Authorization`.

The directory uses world names from `world_status`. In testing, use
`oteryn-portal seed channel-directory` to publish a channel's display metadata
with `worldId`, `channelId`, `name`, `pvpType` and `region`. Pass explicit JSON
`null` for all three metadata fields to withdraw the channel. The region is a
display and latency grouping label.
The epoch tracks committed public metadata revisions and, for an authenticated
owner, that account's LCFA snapshot revisions. Gameplay route data is outside
the directory projection.

## Account summary and feed (T36b)

These routes are new (§5.2 of the Rust plan). Neither `legacy/routes/api.php` nor
`docs/contracts` defines an existing summary/feed response. These shapes are
Platform-local.

- `GET /api/v1/account/summary`: `{account_id, locale, coins}`. Only a verified,
  active owner is admitted. Credentials and email are never returned.
  `coins: null` means the deployed composition has no balance source. The
  separately gated `CoinBalance` seam uses the public wallet `Ledger::balance`
  API when a host explicitly enables and supplies it.
- `GET /api/v1/feed?limit=20&unread_only=false`:
  `{items:[{id,subject,body,read}]}`. The private notification feed uses T36's
  public `Notifications::list` API and its deterministic newest-first ordering.
  Limits are 1–100. This is a bounded latest-items view without cursor or
  acknowledgement mutations. Public news remains served by T11's `/news`;
  its crate currently exposes no typed read API to compose into this feed.
- Invalid query fields/values return 400. Missing, malformed, duplicate or
  invalid bearer credentials return 401. The OAuth authority refuses inactive,
  unverified or unknown accounts. Disabled OAuth and backend failures return 503.
- All responses are private and no-store, including errors. Cookies and
  caller-selected account IDs are never used for authentication.

The binary uses the existing `PORTAL_OAUTH_CONFIG` client registration and the
single `account:read` grant. The OAuth authority verifies current account,
client, expiry, revocation and scope. `PrivateReads` rechecks Identity state
and uses Notify's read interface independently of email configuration.
See [GAP-08 account data qualification](../../../docs/product/GAP-08_ACCOUNT_DATA.md).

Tests cover HTTP success/refusal/input validation and PostgreSQL owner
isolation, account state and unavailable balance behavior. Set
`PORTAL_TEST_DATABASE_URL` to run the PostgreSQL test; it creates and removes
an isolated schema. Without it the test prints a skip notice.
