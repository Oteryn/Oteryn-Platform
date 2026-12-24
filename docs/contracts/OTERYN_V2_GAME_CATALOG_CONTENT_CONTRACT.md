# Oteryn-v2 Game Catalog Content Contract

Status: Accepted Platform semantic boundary under ADR 0034

Scope: native content authority → Platform `GameCatalog` consumer

Implementation: deferred

## Purpose

This contract defines the Platform-side semantics for consuming authoritative native game-content snapshots without assigning Oteryn-v2 implementation, transport or wire bytes. It is distinct from `GAME_CATALOG_IMPORT_CONTRACT.md`, which remains the legacy engine compatibility contract.

## Authority split

Oteryn-v2 owns canonical native content identity, executable gameplay definitions and relations, applicability, authoritative source revision/epoch, removal/replacement and whether content is loadable or reachable under a declared ruleset/profile.

Platform `GameCatalog` owns intake policy, validation, immutable imported persistence, candidate review, profile activation/rollback, catalogue projections, presentation localization, administration and audit. An imported row is evidence from the declared authority; Platform persistence does not transfer gameplay ownership.

Wiki owns editorial prose and guides. LiveOps owns current rotations/schedules/runtime observations. Neither may be promoted into deterministic content truth by a catalogue join.

## Semantic snapshot envelope

A native snapshot contract must provide, directly or through a pinned manifest:

```text
contract_id
schema_version
snapshot_id
content_authority_id
authority_epoch
source_revision
generated_at
ruleset_id
content_profile_id
capability_manifest
completeness_manifest
entities[]
relations[]
tombstones[]
payload_digest
```

Names, timestamps and payload hashes are not canonical entity identities. Every entity/relation identity is stable, typed and scoped by the declared native authority. Compatibility IDs may be carried only in namespaced aliases with provenance and can never substitute for native identity.

The producer defines deterministic ordering/canonicalization and digest scope. Platform rejects unsupported versions, duplicate identities, dangling relations, contradictory tombstones, unknown mandatory capabilities, invalid applicability or a digest mismatch.

## Completeness, availability and absence

The envelope distinguishes:

- complete inventory for a declared capability and scope;
- partial or unsupported capability;
- authoritative empty inventory;
- unavailable or stale evidence;
- removed content through an authoritative tombstone;
- conflicting evidence.

Missing data is not a tombstone. An incomplete capability cannot prove absence. Platform public/admin views must not render stale, unavailable or partial evidence as authoritative empty/not-found.

## Imported snapshot lifecycle

1. Receive one immutable artifact from one declared authority profile.
2. Verify bounds, schema, digest, identity uniqueness, relations, applicability and completeness/capabilities.
3. Persist as an inactive candidate with full provenance and findings.
4. Compare against the active snapshot without rewriting either artifact.
5. Activate atomically only for an exact compatible Platform profile after explicit gates.
6. Rebuild projections from the activated snapshot and preserve its identity/revision.
7. Roll back atomically to a retained validated snapshot when its authority epoch remains applicable.

Automatic import never means automatic activation. The one scoped exception is testing and pre-production publication by configured game servers (`OTERYN_V2_GAME_CATALOG_PUSH_CONTRACT.md`), where the publisher entry is the authorization and a staff rollback still wins; production is unchanged. Platform requires authoritative proof that an epoch is current before activation. After accepting a transition to a newer epoch, it permanently fences the retired epoch and rejects its snapshots regardless of their revision. A restore, replay or delayed artifact cannot lower the active high-water revision within the current epoch. Re-entering a retired epoch is permitted only through an explicit audited disaster-recovery transition that names the target epoch/snapshot, authority evidence, scope and rollback plan; ordinary import or rollback cannot perform it.

## Multiple sources and editorial metadata

One active profile has one declared authoritative gameplay-content source. Native, legacy engine and historical snapshots may coexist for comparison or different profiles, but records from different authorities are not combined field by field into a single authoritative entity.

Reviewed Platform metadata may supplement only allowlisted presentation fields. Each supplemented field carries its source/revision and an explicit precedence rule. It cannot change identifiers, executable parameters, relations, availability, completeness, tombstones or ruleset applicability.

## Non-native reference content

ADR 0042 and `NON_NATIVE_REFERENCE_CONTENT_CONTRACT.md` define a separate `ReferenceContent` boundary for provenance-pinned, non-native, non-executable reference evidence.

A `ReferenceContent` snapshot:

- is not a `GameCatalog` authority profile and cannot be activated through this contract;
- cannot use the `legacy-engine` authority name or inherit legacy engine compatibility identity semantics;
- may be compared offline against an authoritative native/compatibility snapshot without rewriting either side;
- may hold candidate crosswalks, but cannot mint or infer canonical native identity;
- cannot supply executable gameplay definitions, availability/reachability or authoritative tombstones;
- cannot become an automatic fallback when native authority is unavailable;
- remains source-labelled when consumed by Wiki or PlayerCompanion.

A verified mapping from a reference entity to a native entity changes only the mapping state. It does not transfer native authority to the reference fields. For native claims, this contract remains the controlling source boundary.

## Legacy Engine Compatibility

`GAME_CATALOG_IMPORT_CONTRACT.md` and supported schemas `1.0.0`–`1.2.0` remain current legacy engine compatibility artifacts. Programme #330 and draft PR #338 carry proposed schema `1.3.0`; it remains inactive and non-authoritative until its separate consumer/producer compatibility gate is terminal. Final-registry assumptions and canonical keys are valid only for the exact supported legacy engine source profile/schema.

Compatibility adapters must:

- declare `legacy-engine` authority and exact schema/source revision;
- keep legacy engine aliases and provenance namespaced;
- fail closed on unsupported producer/consumer combinations;
- preserve inactive import, transactional activation and rollback;
- never present compatibility availability as native authority;
- never silently fall back after a native profile has selected native authority.

## Cutover and rollback

Rollout is consumer-first: register support, import inactive, validate, shadow/diff, prove mixed-version behavior, then activate one exact profile. Cutover requires an explicit authority switch and prevents concurrent co-authoritative publication.

Rollback disables new native activation and restores a retained compatible snapshot/profile while preserving provenance and operator visibility. It must not merge newer native facts into an older legacy engine snapshot, discard tombstones or claim that compatibility fallback is native truth.

## Security and operations

- producer identity and artifact integrity are authenticated outside the browser;
- public/admin upload remains forbidden unless separately designed;
- artifact size/count/depth and text fields are bounded;
- activation/rollback require exact permission, confirmed MFA and durable audit;
- raw rejected payloads and sensitive operational paths do not enter ordinary logs;
- direct shared-database reads/writes are not the native steady-state boundary.

## Deferred implementation obligations

The external producer owner must separately select exact identity forms, capability taxonomy, revision/epoch allocation, canonical serialization, signing/authentication, transport, retention and runtime collection point. No Platform document may invent those bytes or claim external implementation exists.

## Acceptance invariants

1. Platform never becomes authoritative for executable gameplay content by importing it.
2. Native identity never depends on legacy engine numeric IDs, table names or schema keys.
3. One profile never exposes records from two co-authoritative content sources.
4. Partial/stale/unavailable evidence never becomes authoritative absence.
5. Activation and rollback are exact-snapshot, transactional and auditable.
6. Delayed/replayed evidence cannot silently lower accepted authority revision or reactivate a retired authority epoch.
7. Compatibility remains explicit and removable without changing the native contract.
8. Non-native `ReferenceContent` never participates in authoritative activation or fallback and cannot mint native identity.

## Proposed addition: `spell` entity (payload revision 1)

Status: proposed. The Platform reader for testing and pre-production accepts it; the Game producer side is not yet agreed as final. It applies to `content_profile_id` `oteryn:profile.public-content-view-v1`, `entities[]` with `type` and `capability_id` `spell`, public view only. A snapshot without spells is unchanged.

`content_key` is `oteryn:spell.<slug>` for carrier `instant` and `oteryn:spell.rune.<slug>` for carrier `rune`; `<slug>` is non-empty, under the envelope's key grammar. An instant key never starts with `oteryn:spell.rune.`. The 512-byte key and 256-byte name limits are Platform reader limits (the wiki projection bounds), not yet agreed payload.

`data` members, with no others allowed:

| member | required | value |
|---|---|---|
| `payload_revision` | yes | `1` |
| `definition_revision` | yes | as for the other entity types |
| `name` | yes | non-empty text, at most 256 bytes (reader limit) |
| `carrier` | yes | `instant` or `rune` |
| `words` | `instant` only, forbidden for `rune` | non-empty text |
| `magic_level` | `rune` only, forbidden for `instant` | integer 0..4294967295 |
| `vocations` | yes | non-empty array of text, sorted, unique |
| `level`, `soul`, `cooldown_ms` | yes | integer 0..4294967295 |
| `mana` | no | integer 0..4294967295 |
| `premium`, `wheel_unlock` | yes | boolean |
| `groups` | yes | non-empty array of `{"group": text, "cooldown_ms": integer 0..4294967295}`, primary first, `group` unique |

Text has no control characters and no leading or trailing whitespace. There is no price, formula or power member. Any other member, type, key or range refuses the whole snapshot. An absent optional member is unknown, not zero. As for the other categories, the wiki shows spells only when the capability is `complete`, and each entry only after the separate Platform visibility approval.

## Proposed addition: `town` entity (payload revision 1)

Status: proposed. The Platform reader for testing and pre-production accepts it; the Game producer sends it only after the reader is deployed. Same profile and view as `spell`: `entities[]` with `type` and `capability_id` `town`.

`town` is the ninth capability of the profile. A snapshot may leave `town` out of both manifests, as every export before it does; the other eight are always stated.

`content_key` is `oteryn:town.<slug>`; `<slug>` is non-empty, under the envelope's key grammar. The 512-byte key and 256-byte name limits are Platform reader limits, as for `spell`.

`data` members, with no others allowed:

| member | required | value |
|---|---|---|
| `payload_revision` | yes | `1` |
| `definition_revision` | yes | as for the other entity types |
| `town_id` | yes | integer 0..65535, unique in the snapshot: the town id of the World map |
| `name` | yes | non-empty text, at most 256 bytes, unique in the snapshot |
| `area_key` | no | `oteryn:content.area.<level>.<slug>`, unique in the snapshot; `<level>` is `city`, `region` or `subregion`, `<slug>` is `[a-z0-9_]+` |

A town without an area has no `area_key`. The slug of the town or of the area is never derived from the name, nor the name from a slug. Any other member, type, key or range refuses the whole snapshot. The house pages use `name` for a house whose town is `area_key`; the wiki has no town pages. Each name is shown only while the capability is `complete` and after the separate Platform visibility approval; otherwise the page shows a label made from the area's slug.
