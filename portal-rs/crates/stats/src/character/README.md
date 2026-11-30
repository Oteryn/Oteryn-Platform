# Character statistics

T66 serves bounded public observations. Public routes:

- `/{pl|en}/stats/characters/{id}/{history|experience|rankings|deaths|progress|online}`
- `/{pl|en}/stats/compare?ids=<2–5 comma-separated UUIDs>&metric=level`

Queries accept canonical UTC `start` and `end` dates, at most 366 inclusive
observations, defaulting to the last 30 days. Comparison supports experience and
the eight G-4 skill keys. A single-character request may include a positive
`target` level. Duplicate/unknown fields, malformed dates, oversize queries,
duplicate comparison subjects and invalid metrics return 400. Unknown/hidden
subjects return 404; failed or ambiguous dependencies return 503. Responses are
private and never stored by caches. Collections use stable date and ID ordering.
Charts plot observations only, with exact values in adjacent accessible cards;
gaps are never interpolated. Daily/weekly/monthly gains require exact endpoints.
The displayed record is limited to the requested interval, and losses stay signed.

`PORTAL_CHARACTER_STATS_ENABLED` is off by default. The configured Game read
requires testing or preproduction, public projections and public profiles
enabled, and fresh profile and LCFA evidence with the current T45/T09c privacy
decision. All subjects in a comparison are checked against one committed cut.
A hidden subject or a changed profile, ownership epoch or privacy revision
blocks the comparison.

The configured routes serve dated observations from the current public profile
and, with `PORTAL_G4_SKILLS_SERVING_ENABLED`, the same-world G-4 skills record.
XP and skills require the character's current skills permission, a matching
source and epoch, and a fresh watermark that covers the observation. The dates
are the source observation days. Older T65 rows need per-observation epoch and
consent evidence before they can supply Game history. The staging sample and
injected adapters can still use the bounded T65 `store::history` path.

Rank history requires retained public rank observations from the adapter, not
inferred historical ranks from a current population. No producer is available
on main; `None` renders unavailable. XP prediction requires the adapter's accepted
world-specific level threshold and eight consecutive daily observations ending
on the selected date. Positive seven-day net growth is extrapolated with integer
ceiling division; estimates beyond ten years are unavailable. No game formula is
invented here.

The progress tab lists available public level, XP and skills observations.
Private progress and online time remain unavailable. Public achievement
points are stripped because G-4 facts may be account-scoped. No earned list,
equipment, outfit, private quest facts, raw participant JSON, source identities
or account associations are rendered. Online is excluded from navigation and no
G-8 intervals or rejected activity family are consumed. Configured Game reads
leave the held G-4 deaths surface inactive. Injected death observations are
restricted to the G-4 rolling 30-day window. Event rendering uses a closed field
allowlist. Guild/world/sale observations carry labels without exposing opaque
source identifiers.

References: plan sections 4, 5.7, 6, 7, 8 and T66; G-4 public families contract;
Laravel PublicGameDataController::character for 404/503 behavior. No external
Game fixtures were copied. PostgreSQL tests use an isolated schema and skip with
a notice only when PORTAL_TEST_DATABASE_URL is unset.
