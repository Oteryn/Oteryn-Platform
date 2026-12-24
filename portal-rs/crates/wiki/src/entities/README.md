# World entity wiki

`PORTAL_WIKI_ENTITIES_ENABLED=true` explicitly enables the public world wiki.
Unset, false, malformed and unknown values keep it disabled. Editorial article
routes retain their existing behavior while the world feature is disabled.

Routes are `/wiki/{kind}`, `/wiki/{kind}/{key}` and their `/pl` and `/en`
variants. The enabled home and `/wiki/search` combine world entities with T13
published guides. Search accepts `q`, `kind`, `category`, `classification` and
`page`; lists accept the same filters with their route's fixed kind. Empty
search returns no results unless a type or exact category/classification filter
is supplied. Page numbering starts at 1. World results use 24 rows per page;
editorial search retains T13's 12 rows. Ordering is stable by type then key.

Route slugs map explicitly to T14 families: `items` → `Item`, `creatures` →
`Creature`, `npcs` → `NPC`, `spells` → `Spell`, `quests` → `Quest`, `loot` →
`Loot`, `achievements` → `Achievement`, `areas` → `Area`. Keys remain opaque
and are percent-encoded in links. No family or identity aliases are inferred.

All entity reads go through `WorldStore`'s public API, including allow-list and
source publication vetoes. No active version means unavailable, not an empty
world. Reads spanning an active-version change fail closed. Filter scans use
keyset batches, stop once the requested page and its successor are known, and
fail as unavailable rather than silently truncate a type beyond 100,000 scanned
rows. This is a bounded fallback until the public world API offers indexed
search. No query reads the world's tables directly.

T13 descriptions bind using `{kind}:{key}`, with entity keys up to 512 UTF-8 bytes.
On the staff article edit form, enter the exact kind and key from the entity route in
the Entity binding field (for example, `creatures:dragon`). Save the draft and
use the normal review and publish workflow. To remove the binding, clear the
field, save, and publish again. Only the current published revision in the
requested locale is rendered, through T13's Markdown sanitizer. Missing prose
is explicit. When multiple published bindings match the requested locale, the
entity page still shows verified facts and omits the ambiguous prose.
World updates never rewrite prose.

The projection recognizes the pinned native source's definition/declaration,
spell bundle, known item presentation and creature authoring profile shapes.
Only selected numeric facts, names, category and classification are rendered.
Catalogue spells (marked by `carrier`) also show their published type, words,
vocations, requirements, costs, premium and wheel flags and cooldown groups; an
absent value is left out, never shown as zero.
Unknown item presentation states remain unknown; hidden creature health is
omitted. Source metadata, raw payloads, dialogue and unapproved related entities
are never rendered. Tests use synthetic data rather than copied game fixtures.

## Thumbnail publication

Item, Creature, and NPC thumbnails use the legacy WorldStore publication.
The active version has to contain both the entity and its separately approved
sprite mapping. The generic `WorldStore::import_directory` API accepts an
import configuration with explicit mappings. Use the same key for the entity and its mapping in
`Item.Sprite`, `Creature.Sprite`, or `NPC.Sprite`. The resolver requires matching
world commit, manifest digest and thumbnail bytes in the static artifact tree.
The [sprite source contract](../../../world/src/sprites/SOURCE.md) documents how
to prepare these artifacts.

The staff pinned-directory import mappings currently cover world facts. Those
mappings do not stage sprite records. Native catalogue publications currently
expose entity facts without sprite mappings, so Wiki shows the thumbnail
fallback for them. Native thumbnail support requires a publication contract for
approved sprite mappings tied to the selected native version.
