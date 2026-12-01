Status **PROPOSED** · 2026-11-29 · bl-community H088

# Public game projection families — world totals V2

This proposal adds a world-scoped snapshot and watermark value to the
[accepted V2 public game families extension](OTERYN_V2_PUBLIC_GAME_FAMILIES_EXTENSION_CONTRACT_PROPOSAL.md).
Both owners must accept the wire and source mapping before implementation.
H088 tracks the missing snapshot route and closed watermark enum.
[Oteryn-Platform #1958](https://github.com/Oteryn/Oteryn-Platform/issues/1958)

## V2 envelope and bounds

| POST path | Operation | Body limit |
|---|---|---:|
| `/internal/v2/game-public/world-totals` | `PublishWorldTotalsV2` | 2048 bytes |
| `/internal/v2/game-public/watermark` | `PublishPublicProjectionWatermarkV2` | 512 bytes |

Both use profile `oteryn-game-public-projections-v2` and integer
`contract_version` 2. The extension's dedicated public-projection mTLS
identity, source authority allowlist, connection bounds and rate limits apply.
Its canonical UTF-8 JSON rules require one ordered object with neither BOM,
whitespace, escapes, duplicate or extra members, nulls, nor a trailing LF. The
shared depth ceiling is five nested containers below the root. Require
`Content-Type: application/json`, no `Transfer-Encoding`, and absent or
`identity` `Content-Encoding`. A supplied Content-Length is canonical
nonnegative decimal, at most ten digits and within the route limit. An invalid
or oversized body receives the extension's empty `400`.

A snapshot has these exact members in order.

| Member | Shape and limit |
|---|---|
| `contract_version` | JSON integer `2` |
| `operation` | String `PublishWorldTotalsV2` |
| `source_authority` | Configured, 1–128 ASCII bytes from `[A-Za-z0-9._:/-]` |
| `world_id` | Registered Platform WorldId, canonical lowercase non-nil UUIDv7 |
| `projection_epoch` | Canonical decimal string, 1–18446744073709551615 |
| `projection_revision` | Same bounds and encoding as epoch |
| `source_observed_at` | Canonical decimal string, 0–9223372036854775807 Unix seconds, at most Platform now + 1 s |
| `world_totals` | Array of zero or one closed record |

Canonical decimal strings use ASCII digits and prohibit signs and leading zeros
except the single character `"0"`. The record contains exactly these members in
order.

| Member | Shape and meaning |
|---|---|
| `online_players` | Canonical decimal string, 0–4294967295. Game's sampled concurrent player count for this world at the observation cut. |
| `player_deaths` | Canonical decimal string, 0–9223372036854775807. Game's cumulative committed player-death count for this world at the same cut. |

Game supplies both values from the same durable, fenced world sample, with the
revision and observation time read at that cut. This mirrors the two counters
documented in the [admin analytics source inventory](OTERYN_V2_ADMIN_ANALYTICS_CONTRACT_PROPOSAL.md).
The snapshot exposes aggregate counts only. Daily kills, online duration and
owner-only session intervals keep their existing contracts and sources.
A present all-zero record is an authoritative sample. An empty array is a
suppression of the world snapshot and supersedes an earlier eligible record.
Missing or stale evidence is unavailable. If either counter is unproven or
overflows, withhold the record and stall completeness for the missing cut.
Apply current world eligibility and privacy policy at publication and serving.

## Watermark

The exact ordered members are `contract_version` (2), `operation`
(`PublishPublicProjectionWatermarkV2`), `source_authority`, `family`,
`projection_epoch`, `complete_through`, and `observed_at`. The two times
have the same encoding and bounds as `source_observed_at`. Require
`complete_through ≤ observed_at ≤ Platform now + 1 s`.

Add `world_totals` to the closed shared V2 `family` enum. Its full proposed set
is `character_deaths`, `guild`, `house`, `character_skills`,
`character_achievements`, `character_equipment`, `character_outfit`,
`character_online_sessions`, `world_daily_kills`, `world_daily`, and
`world_totals`. Unknown values return `400`. The new watermark is scoped to
the source authority's full allocation of worlds and shares the existing
`F_pub` epoch fence. Each watermark attests that every committed family change
through the cut has been delivered. Poisoned revisions, incomplete scans and
unacknowledged cuts stall it. In testing and preproduction, emit at least every
10 s while healthy and serve only with a current baseline and same-epoch
freshness under the existing 30 s limit and 1 s uncertainty. Equal or lower
completeness in the same epoch is superseded and leaves freshness unchanged.

## Digest, retry and resync

The snapshot key is
`(source_authority, world_totals, world_id, projection_epoch, projection_revision)`.
Digest content is the object containing only `world_id` and `world_totals`.
Recursively sort object member names lexicographically by UTF-8 bytes, preserve
array order, encode as compact UTF-8 with no trailing LF, and take SHA-256.
Keep decimal values as strings. Exclude version, operation, source authority,
epoch, revision and observation time. A suppression hashes the same two
members with an empty array. The digest is internal equality evidence.
Watermarks use epoch and completeness ordering without a snapshot digest.

For [the sample fixture](fixtures/public-families-v2/valid-snapshot.json), the
exact digest input is

```json
{"world_id":"01934f10-7c02-7001-805b-3b1122334401","world_totals":[{"online_players":"42","player_deaths":"1234"}]}
```

Its lowercase SHA-256 is
`c328ee2d6d4a7c703211e113582a5bee984519b7b47b5678c7c9e29d2861730e`.

Order snapshots by the numeric epoch/revision pair. Return the existing V2
`accepted` acknowledgement on a new snapshot or an equal-pair/equal-digest
retry, retaining the first observation on retry. An equal pair with a
different digest returns empty `409`, preserves the first record and stalls
completeness. Lower pairs get the existing V2 `superseded` acknowledgement.
A higher pair replaces the full snapshot. Revision gaps may occur through
outbox coalescing. Persist the sample and outbox revision together and clear
only through the acknowledged revision. Retry ambiguous delivery with the
original bytes and key. A restore requires the existing operator-raised
epoch, a complete baseline including required suppressions, and resumed
watermark proof before serving.

## Capability agreement and old-byte compatibility

Capability agreement is explicit and out of band for each environment,
source authority and world allocation. Before Game sends either new message,
both operators must record support on exact peer revisions for the
`PublishWorldTotalsV2` snapshot and the `world_totals` V2 watermark value.
Require the existing qualified mTLS listener and public projection enablement,
including Game's default-off `[platform.public_projections] enabled` and
Platform's default-off `PORTAL_PUBLIC_PROJECTIONS_ENABLED`. Platform's existing
`PORTAL_STATS_WORLD_TOTALS_ENABLED` must also be on for future activation of
this family. That flag alone conveys no peer capability. Absent, stale, or
mismatched agreement keeps this family disabled. There is no HTTP discovery
endpoint. An old consumer can refuse a new message at the route or enum
boundary. A refusal or ambiguous reply holds delivery and the watermark
under the accepted extension's retry rules. Rollback disables the affected
family and retains epoch and privacy fences.

V1 routes, operations, bytes, acknowledgements and the closed V1 watermark
enum retain their existing interpretation. V1 continues to reject a
`world_totals` family value even with a V1 envelope and operation. Existing V2
routes, operation names, schemas, limits, watermark values, fixtures and
acknowledgement bytes retain their interpretation. A V2 watermark with an
existing family requires no re-encoding. There is no redirect, version
downgrade, translation to `world_online` or `world_daily_kills`, or fallback
to a legacy data source.

## Schema fixtures and qualification

[The Draft 2020-12 schema](fixtures/public-families-v2/schema.json) covers the
new snapshot and shared V2 watermark shapes. The synthetic `valid-*.json`
fixtures cover a populated record, authoritative zero counts, inclusive
counter/epoch bounds, suppression and the new watermark. The
`invalid-*.json` fixtures cover missing, extra and null members, too many
records, noncanonical decimal counts, wrong scalar types, overflow, zero
revision, unknown family and the V1 watermark form. The existing V2 skills
watermark also serves as a compatibility vector.

The [Platform test](../../portal-rs/crates/community/tests/world_totals_v2_schema.rs)
decodes JSON and checks only these schema constraints. Raw byte ordering,
transport limits, cross-field time comparisons, digest generation, runtime
freshness and capability enforcement are contractual rules outside this
schema test. This proposal registers no ingest route, dispatcher, database
schema or serving path.
