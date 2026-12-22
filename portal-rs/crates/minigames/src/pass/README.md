# Season pass

T89 implements immutable 6–8 week seasons, independently verified journal and
portal challenges, one-time XP awards, free and paid reward tracks, transactional
coin purchase through the public wallet API, and idempotent claims.
All feature flags default to false. Published seasons cannot overlap.
Database triggers refuse changes to a published season, its challenges and its
rewards. They accept challenges and rewards only from the transaction that
inserted the season, so publish without savepoints.

`Authority` must hold the current account/custody/erasure/restore fence for the
transaction and verify source facts. A browser cannot submit progress. Source
facts must be closed, owned, catalog-bound and immutable. Duplicate source IDs
with different payloads conflict. Challenge completion awards XP once.

`Wallet::new` classifies debits through the wallet's existing caller-owned
transaction API. Price and content come only from the immutable season. The
wallet must supply its own account and audit adapters and enabled flag.

`Rewards` delivers a claimed reward in the claim transaction. A failure rolls the
claim back.

- `PREMIUM_TIME` gives a fixed number of Premium days. `PremiumRewards` calls
  `grant_pass_in` on the Store Premium ledger, which referral Premium also uses,
  so the Game Premium snapshot reads it without a contract change. The request
  identity is derived from account, season, reward and track. A replay, a double
  click or two concurrent claims give one grant.
- `COSMETIC` has no delivery yet. It needs a nontransferable cosmetic entitlement
  and its DELIVER operation, issued together by the Store.

One reward gives 1 to 30 Premium days and one season at most 56 days on both
tracks together. `Season::validate` and the database check both limits. While
any reward of a season cannot be delivered, the season cannot be published and
its paid track cannot be bought. Earned Premium rewards stay claimable after the
flag returns and after the season ends. A grant over the 3660-day Premium limit
is refused without a claim, so the reward is kept. Pass purchases and granted
days have no automatic refund; see the handbook linked below.

Cosmetic rewards remain unavailable. The Store wire and Store purchase delivery
contracts are PROPOSED, and the Store owner amendment keeps COSMETIC disabled
pending the cosmetic authority read. G-9 revision 3 and G-11 revision 4 accept
the journal wires and semantics. The accepted revisions do not define a
season-pass metric mapping. The T89 plan reference to §5.8 now points to skull observations,
and the journal authority still refuses quest and achievement evidence pending
catalog or custody mapping. The configured Game event and reward paths fail closed.

`GET /{pl|en}/pass` renders account-private progress, challenges, free/paid
tracks and exact rewards. CSRF-protected POST routes at
`/{pl|en}/pass/{season}/buy` and `/claim` accept only operation/reward IDs; prices,
content, account and points are always server-owned. The generic router accepts
trusted adapters for integration. The configured router mounts only with
`OTERYN_SEASON_PASS_ENABLED=true`. The overview checks account eligibility in
a read-only snapshot and mutations lock the account. The `daily_puzzles.solved`
challenge syncs persisted correct answers with an account-scoped, CSRF-protected
POST to `/{pl|en}/pass/{season}/progress`. Configured Wallet purchases still
require `OTERYN_ENV=testing` and `OTERYN_SEASON_PASS_WALLET_ENABLED=true`.
Premium rewards require `OTERYN_ENV=testing`, `OTERYN_PREMIUM_ENABLED=true` and
`OTERYN_SEASON_PASS_REWARDS_ENABLED=true`.
Publishing a season with Premium rewards needs `products.premium.manage` as well
as `admin.access` and `events.publish`, checked in the publishing transaction.
The [qualification and operator handbook](../../../../../docs/product/GAP-63_SEASON_PASS.md)
describes staff publication and the outstanding Game and Store dependencies.
All responses are private/no-store.

PostgreSQL tests use isolated schemas, the full migration chain and synthetic
facts. Set `PORTAL_TEST_DATABASE_URL` to run them. The expired-season receipt,
purchase-key race and overview snapshot tests fail with a diagnostic when the
variable is unset. The other database tests report a skip in that case.
They cover verified sources, bad input, time boundaries, unknown authority,
account refusal, purchase and claim replay/concurrency, insufficient funds,
failed delivery rollback, paid eligibility, Premium grants and limits, feature flags and the real wallet API.
