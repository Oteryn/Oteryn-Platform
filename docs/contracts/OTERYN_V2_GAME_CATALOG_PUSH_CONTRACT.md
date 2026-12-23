# Oteryn-v2 Game Catalogue Publication Contract

Status: Platform receiver for testing and pre-production; the matching Game publication profile is still open

Scope: a running game server (or its installer) -> Platform, `CATALOG_EXPORT_V1` artifacts

Content semantics stay in `OTERYN_V2_GAME_CATALOG_CONTENT_CONTRACT.md`. This contract adds only the transport and the ordering of publications.

## Availability

The route exists only when `OTERYN_ENV` is `testing` or `preprod`, `APP_ENV` is `testing` or `preproduction`, and `OTERYN_WORLD_CATALOG_PUSH_ENABLED=true` (default off). Otherwise it is not mounted. Production publication stays a manual, separately authorized step.

The push and the operator-pinned source (`OTERYN_WORLD_CATALOG_FILE`, `_URL` and their pins) are two sources of truth: with both configured the portal refuses to start.

## Publishers

`OTERYN_WORLD_CATALOG_PUBLISHERS` is a JSON array with one entry per server:

```json
[{"publisher_id":"server-one","san":"content.server-one.example","worlds":["<world uuid>"],
  "authority_epoch":"<epoch>","ruleset_id":"<namespace:key>","content_profile_id":"<namespace:key>"}]
```

Unknown keys, an empty list, a repeated publisher id or SAN, or a world listed twice refuse startup. A publisher never speaks for a world outside its entry. The SAN is a lowercase DNS name used by no other internal identity, including the admin control evidence peers (`PORTAL_ADMIN_CONTROL_EVIDENCE_PEERS_JSON`). With the push on, a shared or otherwise invalid internal identity setting refuses startup.

`OTERYN_WORLD_CATALOG_PRIMARY_WORLD` names one listed world. The wiki shows one version and follows that world's publications. Other worlds only record theirs. The wiki also needs `OTERYN_WORLD_CATALOG_PUBLICATION_ENABLED=true`.

The wiki is read with the ruleset, profile and authority epoch of the primary world's entry. Changing any of them, or the primary world to a server with other values, makes the wiki unavailable until the next publication that matches them.

## Authority epochs

`testing-1` is Game's testing epoch. A publisher entry with it is an ordinary entry and activates in testing and pre-production. In production, or when the environment is not stated, `testing-1` is refused on every intake path: publication, the pinned-source refresh, staff authorization and staff rollback.

When the wiki moves to another epoch, the previous one is retired. A publication for the primary world with a retired epoch is refused. A publication that does not name the primary world is only recorded, so it skips that refusal and still never moves the wiki: after a change of primary world, a server on the earlier epoch keeps reporting what it runs.

`preproduction-unallocated` grants no activation authority. A publisher entry with it refuses startup unless the test-only `OTERYN_WORLD_CATALOG_PUSH_ALLOW_UNALLOCATED_EPOCH=true` (default false) is set. Its publications are then stored and reported as `recorded`, and never move the wiki. This contract does not change how the pinned-source refresh treats that epoch.

## Request

`POST /internal/v1/world-catalog/publications` on the internal mutual-TLS listener (HTTP/1.1, TLS 1.3, a purpose-specific client certificate). No bearer token, signature or API key. The body is the exact artifact bytes.

| Header | Value |
|---|---|
| `Content-Type` | `application/json` |
| `Content-Length` | required framing; no `Transfer-Encoding`, no content encoding |
| `X-Oteryn-Artifact-SHA256` | lowercase 64-hex SHA-256 of the body bytes |
| `X-Oteryn-Game-Revision` | lowercase 40-hex revision, equal to the artifact's `source_revision` |
| `X-Oteryn-Deployment-Sequence` | Unix seconds of the deployment, a positive decimal integer at most 300 s in the future |
| `X-Oteryn-World-IDs` | comma-separated canonical world UUIDs that run this build |

Limits: the body is at most `OTERYN_WORLD_CATALOG_PUSH_MAX_BYTES` (default 67108864, hard cap 268435456). Identity, headers, worlds and the declared length are checked before the body is read. The existing artifact limits and verification apply.

One body per publisher is read and held at a time, and it must arrive within 30 s. One publication at a time is verified and stored; a body that arrives while another publisher's publication runs is discarded with `503`. Database lock waits are bounded to 5 s and each statement to 20 s; these bound single statements, not the whole publication. A publication continues when its connection is closed.

The container needs memory in proportion to the body: the bytes, the parsed document, its canonical form and the record cache are held in part at the same time, and each publisher may have one body in memory. Peak use is not derived here and must be measured with the real 18.6 MB export before a memory limit is chosen.

## Ordering and results

Order comes from the deployment sequence, never from the revision, per world. All worlds of one request are accepted together or not at all.

`200` answers `{"contract_version":1,"result":...,"snapshot_id":...}`:

| `result` | Meaning |
|---|---|
| `activated` | Stored, and the wiki now shows this snapshot |
| `recorded` | Stored, the wiki was not moved (non-primary world, staff rollback, publication off, unallocated epoch, or the wiki already shows it) |
| `unchanged` | The same sequence and snapshot were already stored |
| `superseded` | A listed world already has a higher sequence; the declaration was not stored. If the higher one arrived while this publication ran, an inactive candidate may remain |

A higher sequence may name an older retained snapshot: a server that goes back to an earlier build is a new deployment, and the wiki returns to that snapshot. Only this route may re-activate a retired snapshot. A retired authority epoch stays refused. Repeating the current publication after staff restored the configured catalogue activates it again.

A selected staff rollback always wins: the publication is recorded and the wiki stays. Restoring the configured catalogue does not show a newer build recorded meanwhile; only another publication from the server does. The installer must therefore repeat its publication after a restore.

No declaration or wiki change is stored for a `503`, but the verified inactive candidate may already be.

## Retention

After a stored publication the portal drops at most two candidates, oldest first, with their record cache, that have no wiki version, were never selected, are not the selected or configured snapshot, are not the latest declaration of any world and are not among the 5 received last. A rollback target always has a wiki version, so it is never dropped. An operator authority recovery can therefore only name a retained candidate.

Open point: snapshots with a wiki version are never dropped, so storage still grows with each primary-world build. Their world versions are referenced by other features (active world version, daily puzzles, atlas markers and reports), and removing them needs its own decision. The staff World page shows, per world, the published revision, the wiki revision, the build the connected node reports, and a warning on a mismatch or a missing publication.

## Failures

Empty body, no diagnostics. A `4xx` refusal stores nothing.

| Status | Cause |
|---|---|
| `400` | Framing, headers, a sequence too far ahead, or an artifact that is invalid or does not match its digest |
| `401` | No verified identity of a listed publisher |
| `403` | A world outside the publisher's entry |
| `409` | Revision, epoch, ruleset or profile does not match; retired epoch; or the same sequence with another snapshot |
| `413` | Body or artifact capacity exceeded |
| `503` | Unavailable, busy, a lock or statement timeout, or a body that did not arrive in time; always with `Retry-After`, and the same request may be repeated |
