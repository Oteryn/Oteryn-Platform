# Profile selections

`OTERYN_ACCOUNT_BADGES_ENABLED` is false unless its value is exactly `true`.
The browser route is `/pl/account/badges` or `/en/account/badges`, behind the
existing browser session, account status and synchronizer CSRF boundaries.
The account identifier always comes from the session.

The mounted adapter reads whole account years and consumed Premium days.
The Premium read uses the final lifecycle event of each interval and sums
elapsed seconds before flooring whole days. Viewing or saving these
preferences issues no Premium authority revision or loyalty snapshot.

Character choices use the existing T45 and LCFA feature gates and source
configuration. The account row protects profile and account privacy, the
command fence protects ownership receipts, and the LCFA feed lock protects the
current roster through commit. Only an available character with a unique,
fresh ownership match and a saved, visible profile on a verified account can
be selected. The selection is bound to the ownership receipt where present
and otherwise to the current roster revision. Refreshing a receiptless
roster to a new revision requires reselection.

Complete level and profession totals remain unavailable. When
`OTERYN_ACCOUNT_BADGES_ENABLED=true`, the portal mounts the same selection
service on the owner page and public profile. Its Community adapter uses
`PORTAL_PUBLIC_PROJECTIONS_ENABLED`, `PORTAL_G4_ACHIEVEMENTS_SERVING_ENABLED`
and `PORTAL_PUBLIC_PROJECTIONS_AUTHORITY` under the existing restricted
environment policy. It validates the Game ownership cut, feed watermark and
active catalogue in the caller's transaction.

The form submits ordered achievement IDs and a selection version. Under the
account lock, a mismatched version returns HTTP 409, unless the form resubmits the
stored selection: that replay passes the usual checks and changes nothing. A save that adds, reorders,
or clears achievements on an eligible subject requires a complete feed.
Saved badges and achievements whose eligibility cannot be checked make the
owner page read-only. Saves recheck the stored choices under the account lock,
including the old achievement subject when changing profiles. If saved
character ownership cannot be checked, the owner and save endpoints return
unavailable.
Owners can clear an invalidated subject with the current selection version.
Selection rows retain stable IDs across catalogue changes. The feed resolves the canonical display name
and determines whether each ID is currently featureable.

Badge values represent whole years, consumed Premium days, the complete sum
of owned character levels, and the minimum level across every profession.
Missing profession coverage is unavailable. The plan defines no award tiers;
this implementation introduces none. The stable badge keys are
`account-age`, `loyalty`, `total-levels`, `all-professions`, and `premium`.
The selection limit is four. Premium can be newly selected only while the
account has active time in the store ledger. Its saved opt-in is retained
after expiry or a source error. The public profile displays only the badge
label while Premium is active.

Profile and ranking consumers must use `Service::public` and
`Service::loyalty_character` at serving time, using a trusted owner resolver.
Raw preference rows are not permission to publish. The service rechecks
eligibility and the saved ownership generation. A hidden, transferred,
unknown or unavailable character suppresses the selection. Pass the resulting
`PublicView::achievements` to `http::render_featured` after profile privacy
checks. It renders selected eligible names or localized unavailability with the
generation-scoped last successful update when available.

PostgreSQL tests create an isolated schema and read
`PORTAL_TEST_DATABASE_URL`. The Premium regression requires this variable.

## Issue #323 verification

The PostgreSQL router test in
`bin/oteryn-portal/tests/featured_achievements.rs` verifies selection, order,
stale edits, clearing, catalogue retirement, feed unavailability and flag-off
refusal. It passed on `a11e69595a420f9c01138833e09bd125bc69d7b8` with PostgreSQL
18.6, alongside workspace formatting and Clippy on the four changed crates.

The Playwright Game-data spec in `e2e/specs/game-data.spec.mjs` passed in
English and Polish at desktop and mobile widths. It publishes earned achievements
through the authenticated G-4 endpoint before exercising selection, reorder and
clear in the browser.
