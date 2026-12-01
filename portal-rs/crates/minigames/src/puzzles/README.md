# Daily puzzles

T93 implements §4 and §5.10 of the portal plan. No existing puzzle route or
puzzle wire contract was found in the Laravel routes or `docs/contracts`.
The feature does not consume or produce a game API message.

`OTERYN_DAILY_PUZZLES_ENABLED=true` mounts `/pl/puzzles` and `/en/puzzles`,
their `/{id}/image` reads and `/{id}/answer` form submissions. The flag is
false by default and accepts only the exact string `true`. Routes and the
navigation link also require effective World reads. Set
`OTERYN_WORLD_ENABLED=true` or its legacy equivalent `PORTAL_WORLD_ENABLED=1`;
when both are set, both must enable World. Configure `OTERYN_PUBLIC_ORIGIN`
for browser Origin verification. Authentication uses the existing browser
session; only active, verified accounts may read or answer puzzles.

A trusted worker publishes a `Definition` with
`Puzzles::publish(day, definition, media)`. The staff counterpart is
`POST /admin/puzzles/publish` from `configured_publication_router`, gated
by the same daily puzzles flag. Pass the binary's configured staff guard
with `Permission::PublishWiki` as the router wrapper. The adapter
constructs `PublicationAuthority` from the guard's `CheckContext` and
`MutationAuthorization` extensions. On the supplied transaction it rechecks
`Access` and `PublishWiki` via `rbac::authorize_mutation` and appends
`puzzles.daily.published` via `audit::append`, targeting the puzzle ID.
The audit record carries only the date, kind and world UUID.

The staff request sends JSON with `day` (YYYY-MM-DD), `definition` (the
serialized `Definition`) and optional `media`. Supply the staff Origin and
the session's `X-CSRF-Token` header. For Atlas, `media` has `kind` set to
`atlas` and numeric `floor`, `zoom`, `x` and `y` tile coordinates. For a
monster, supply `kind` set to `monster`, the `manifest_sha256`, an
`appearance_id` and an optional `pattern` from the sprite builder. Quizzes
omit media. Success returns HTTP 201 with the puzzle `id`.

The editor verifies that the question, bilingual clues, choice labels,
correct entity and selected image agree. No source family or appearance
mapping is guessed. All choices must resolve through the public `WorldStore`
API to allow-listed entities in the same active version. Missing or hidden
entities and inactive versions deny reads and submissions.

Publish one immutable definition per UTC date and kind: monster silhouette,
Atlas location, and world quiz. Future dates may be scheduled. All slots for
a date must use the same world version. A version switch that would strand
today's published puzzles returns a conflict. Schedule the switch before
publishing puzzles for the switch date. Past dates cannot be published or
answered. `Media::monster` verifies a creature
thumbnail against the sprite pipeline's manifest and turns it into a light
silhouette before storing it. For staff requests, set
`OTERYN_PUZZLE_SPRITES_DIRECTORY` to the sprite builder's private output root.
Atlas uses the viewer's `OTERYN_ATLAS_DIRECTORY` root and manifest at
`<source-commit>/<floor>/manifest.json`. The active world UUID fences entity
evidence independently, including when two imports share a source commit.
Both media pipelines verify bytes and bound decoding. When a pipeline or
source is unavailable, publication remains unavailable.
The editorial caller supplies a meaningful equivalent clue in both languages.

Each account gets one attempt per puzzle. Repeating the same choice returns
the stored result; changing it returns a conflict. All three correct answers
on the same UTC date complete a day. Consecutive complete days increase the
streak; a gap resets the displayed current streak. Best streak and badges
at 3, 7 and 30 days persist. Badges cannot be transferred, purchased, redeemed
or sent to the game. There are no currencies or game rewards.

The server never returns the correct-choice index or entity keys. Database
uniqueness and a per-account row lock serialize answers and completion.
Source/account authorization precedes the transaction, using public crate
APIs without retaining a connection needed by those APIs. UTC expiry is
checked after acquiring the lock and before committing. Published definitions
cannot be updated or deleted; a revoked source fails closed rather than
silently changing a puzzle after players have answered it.

Tests use synthetic data only. PostgreSQL tests read
`PORTAL_TEST_DATABASE_URL`, print a skip notice when absent, and otherwise
create isolated schemas with the full migration chain.
