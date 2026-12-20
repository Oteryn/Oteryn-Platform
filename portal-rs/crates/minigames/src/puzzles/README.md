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
The audit record carries only the date, kind and world UUID. An authorized
retry of the same request by the same staff account returns the original
puzzle ID. A competing request for an occupied slot returns a conflict.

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
## Publish a UTC day

Run the admin CLI from a trusted operator shell, with the portal database
configured and `OTERYN_DAILY_PUZZLES_ENABLED=true`. Enable World reads with
`OTERYN_WORLD_ENABLED=true`, `PORTAL_WORLD_ENABLED=1`, or both. Every World
flag you set must use its enabled value. Pass the UUID of an active,
email-verified staff account with the `puzzles.publish` permission, granted to
the built-in `platform_admin` role.

```sh
oteryn-portal admin-cli puzzles publish publication.json --actor <account-uuid>
```

The JSON file is limited to 64 KiB. It contains a non-nil UUID
`publication_id`, a UTC `day` in `YYYY-MM-DD` format, and a `puzzles` array
with one to three entries and at most one entry per kind. Each entry supplies
the existing `definition` and, for image puzzles, a `media` reference. The
following quiz uses an already active and approved catalogue.

```json
{
  "publication_id": "019a0000-0000-7000-8000-000000000023",
  "day": "2099-01-01",
  "puzzles": [{
    "definition": {
      "kind": "quiz",
      "world_version": "019a0000-0000-7000-8000-000000000022",
      "question": {"pl": "Które zwierzę ma spiczaste uszy?", "en": "Which animal has pointed ears?"},
      "clue": {"pl": "Poszukaj małego leśnego zwierzęcia.", "en": "Look for a small woodland animal."},
      "choices": [
        {"label": {"pl": "Lis", "en": "Fox"}, "source": {"kind": "Creature", "key": "fox"}},
        {"label": {"pl": "Wilk", "en": "Wolf"}, "source": {"kind": "Creature", "key": "wolf"}}
      ],
      "correct_choice": 0
    }
  }]
}
```

`correct_choice` is zero-based. Every choice must reference an allow-listed
entity in the same active world version. Editorial staff verify the questions,
bilingual clues and labels, correct entity, and its correspondence to any image.

For monster media, use `{"kind":"monster","manifest":"sprites/manifest.json","request":{"kind":"creature","appearance_id":1,"pattern":null}}`
with the sprite pipeline's immutable manifest. The portal verifies the thumbnail
and stores a silhouette. For Atlas media, use
`{"kind":"atlas","manifest":"atlas/manifest.json","tile":"0/0/0.webp"}`
with the immutable public tile pipeline manifest for the supplied world version's
source commit.
Relative manifest paths resolve next to the publication JSON. Asset paths resolve
inside the manifest directory and the portal checks their digests against that
manifest. Quiz entries omit media. The portal fails closed if an asset or approved
source is unavailable.

New publications store all supplied slots and append one `puzzles.publish`
audit entry in the same transaction. Future slots are staged until midnight UTC.
Before release, submit a new publication ID to replace the staged slots for the
kinds in the document. If the catalogue changed, include every existing kind
for that date so the replacement uses one catalogue throughout. Slots for the
current UTC day are playable and immutable.

Repeating the same document and ID returns `replayed: true` without reopening
its assets or restoring superseded slots. Reusing an ID with changed content,
replacing a released slot, or mixing catalogue versions on one date returns
`Conflict`.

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
checked after acquiring the lock and before committing. Released definitions
cannot be updated or deleted. A revoked source fails closed.

Tests use synthetic data only. PostgreSQL tests read
`PORTAL_TEST_DATABASE_URL`, print a skip notice when absent, and otherwise
create isolated schemas with the full migration chain.
