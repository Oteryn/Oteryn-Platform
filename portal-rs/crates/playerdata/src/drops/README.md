# Drops, personal records and character chronicle

T75 derives private drop history, records and a chronicle from qualified T73
sessions. The browser page at `/{lang}/account/hunts/journal/{character}` reads
through the hunts journal composition with `OTERYN_PLAYERDATA_HUNTS_READ=true`
(default off) and the configured G-9 source authority. It uses the server-side
browser session and serves private, non-cacheable responses. Its records and
drop history cover the complete sessions displayed on the page. It returns 503
when it cannot verify a complete session. A verified session with no rare drops
can show an empty drop list. Price records require a complete valuation on a
comparable basis. The configured browser currently uses the unpriced adapter.

The browser uses the reconciled G-9 reader directly. The separate `Repository`
API defaults to disabled and rechecks the source before returning materialized
rows from `pd_drop_sessions`.

The upstream adapter must hold appropriate authority locks through transaction
completion; prove durable logout, contiguous applied revisions, every segment and
rare-drop count, catalogue rarity rules, ownership, erasure and consent; and suppress
expired or quarantined sessions. Source lookup failures abort rather than expose
cached projections. Session IDs never refer to runtime sessions or character leases.

## Conservative interpretations and integration requirements

- The owner's G-9 revision-2 direction overrides older proposal wording: sessions
  span game entry to durable logout; area exits and 15-minute inactivity end segments.
- Use the transfer receipt's character_revision, projection_revision,
  projection_epoch and recovery_generation cut. Any changed or unproven cut hides
  old projections. No seller-history exception is implemented until privacy and
  transfer policy are accepted consistently across G-9, G-10 and G-11.
- Rates use complete active duration. A zero denominator yields unavailable.
  A missing price is unavailable. Values with distinct price bases never compete.
  Negative profit remains negative. Rare drops never augment measured loot totals.
- Records describe available, proven history, not an asserted all-time baseline.
  T73 must retain sufficient aggregates before pruning source details; until then
  pruned source evidence hides projections rather than manufacturing records.
- G-9 kill counts and G-11 current bosstiary counts/last occurrence cannot prove a
  first boss kill across missing history. The first-boss field stays unavailable
  pending an authoritative first-occurrence receipt and complete history boundary.
- G-10 inventory and trade snapshots cannot establish rare drops. Only the pinned
  G-9 catalogue rarity rule is used; optional T74 value highlighting is not inferred.
- Account deletion, retention and anti-resurrection remain upstream authority.
  The adapter must deny erased data and the coordinator must connect projection
  purge/export hooks before activation. No user or game mutation is introduced.

The repository tests use the T75 migration. The browser route test uses the
portal migrations and publishes the G-9 contract examples through the ingest
router before testing owner access. Both suites use isolated schemas and read
`PORTAL_TEST_DATABASE_URL` for PostgreSQL checks.
