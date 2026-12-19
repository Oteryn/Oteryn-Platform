# Public character profiles

Routes: `/{pl,en}/characters` and `/{pl,en}/characters/{name}`. The
`PORTAL_PUBLIC_PROFILES_ENABLED=true` flag is off by default. The portal mounts
these routes and offers character search only in testing or preprod with
`OTERYN_CHARACTER_PROFILES_ENABLED=true`, `OTERYN_LCFA_ENABLED=true` and a valid
`OTERYN_LCFA_SOURCE_AUTHORITY`. The search form
redirects to an exact, case-insensitive current-name lookup. Invalid or oversized
input is 400, unknown/ambiguous/hidden is 404, and unavailable authority is 503.
Every rendered response is private and uncacheable. No internal subject or World
identifier is rendered.

The base reader uses T24's accepted snapshots, global epoch and 30-second
watermark policy (one-second uncertainty; no stale display). It resolves exactly
one World and refuses ambiguous name holders. The database test exercises real
HTTP handlers and PostgreSQL, including name handoff, epoch fencing and privacy
refusal. Set `PORTAL_TEST_DATABASE_URL` to run it; otherwise it prints a skip.

## Integration seams

T09c is merged. Its public `identity::privacy::Privacy::current` API is the account
upper bound, but does not prove ownership or character visibility. The configured `profiles::Privacy` implementation now combines current unique
LCFA ownership, saved T45 character/account-wide hiding and field switches with
current verified-account T09c preferences. The exact current World/name reference
must agree with LCFA. Missing/ambiguous/unreadable evidence denies; allows are
never cached. New characters remain hidden until the owner explicitly saves.
The public comment is limited to 500 Unicode characters and escaped by Askama.
Account association and account status have no representation in this reader;
there are no account identifiers, other-character links or account groupings.

`PORTAL_PUBLIC_PROFILE_DETAILS_ENABLED` defaults to off. Enable it only after
G-4 activation qualification and only in testing or preproduction, with
`PORTAL_PUBLIC_PROJECTIONS_ENABLED=true` and a configured
`PORTAL_PUBLIC_PROJECTIONS_AUTHORITY`. The existing family switches
`PORTAL_GUILDS_ENABLED`, `PORTAL_G4_SKILLS_SERVING_ENABLED` and
`PORTAL_DEATHS_ENABLED` independently permit their profile details. T45
preferences and the profile's Game guild visibility further restrict display.

The configured reader uses the existing V2 stores under the same projection
and privacy fences as the public profile lookup. A detail requires the current
epoch, configured authority, and a conflict-free family watermark covering the
snapshot observation. Guild and skills evidence must agree with the profile's
World. The guild ID, roster character ID and rank must agree with the profile.
Deaths are scoped to the stable character ID and the World of its current
profile. The death wire supplies no per-event World. A retained same-epoch
World change suppresses death snapshots observed before the new profile.
House ownership remains absent because the owner name is display-only.

`profiles::configured_search` uses the same fenced profile eligibility read
without loading optional details. The database tests exercise the profile
handler with eligible, stale, conflicting, withdrawn and wrong-World evidence.

Equipment, outfit and achievements are owner-only and have no public fields.
Historical killer names do not establish current identity and are omitted.
Online time remains unavailable until G-8 is accepted and separately activated;
no unaccepted activity family or fabricated zero is consumed. The 30-day deaths
view represents at most the latest 20 events, never a complete kill ledger.

References: the Platform public projection and profile preference contracts,
the G-4 extension with the owner's task notes, and read-only Game contract
`docs/contracts/OTERYN_GAME_PUBLIC_PROJECTIONS_V1.md` at
`857f15f376907c592bb28d854fccff18a15cdf87`. Test data is synthetic.
