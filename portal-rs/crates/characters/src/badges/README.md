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

Complete level and profession totals remain unavailable. Earned facts remain
unavailable until G-4 attribution, catalogue compatibility, source
completeness and the durable ownership-transition revision floor are proven.
LCFA and public projections alone cannot qualify those facts.

Badge values represent whole years, consumed Premium days, the complete sum
of owned character levels, and the minimum level across every profession.
Missing profession coverage is unavailable. The plan defines no award tiers;
this implementation introduces none. The four stable badge keys are
`account-age`, `loyalty`, `total-levels`, and `all-professions`.

Profile and ranking consumers must use `Service::public` and
`Service::loyalty_character` at serving time, using a trusted owner resolver.
Raw preference rows are not permission to publish. The service rechecks
eligibility and the saved ownership generation. A hidden, transferred,
unknown or unavailable character suppresses the selection. Public output
contains only explicitly selected eligible Platform badge values. G-4
earned achievement keys, earned times and totals stay owner-only.

PostgreSQL tests create an isolated schema and read
`PORTAL_TEST_DATABASE_URL`; an unset variable prints a skip notice.
