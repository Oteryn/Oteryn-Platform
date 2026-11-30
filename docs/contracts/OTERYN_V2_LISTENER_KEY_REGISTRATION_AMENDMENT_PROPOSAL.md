# Oteryn-v2 listener key registration amendment proposal

Status: accepted for testing, pre-production and staging (owner 2026-11-28, "2 tak" / "6 pisz"; coordinator acceptance after Codex review 6b0b1a85 CLEAN); production acceptance requires a separate owner decision.

Prior status (superseded 2026-11-28): Proposed by Platform 2026-11-28; pending acceptance by the coordinator and owner; implementation not authorized by this document.

Owner decisions (2026-11-28) — I05 = yes. I04 = option B (public WebPKI, no pinning). Option D (per-route SPKI pin) is deferred. Edge = Cloudflare Tunnel. “6 pisz” assigns Platform the listener-key and PITR-fence proposals.

## Basis

This is the Platform consumer amendment for Game RS-A1 §16.2, `Oteryn/Oteryn-Game/docs/contracts/OTERYN_GAME_NATIVE_RUNTIME_STATUS_PRODUCER_V1.md` (owner-supplied excerpt):

> Platform's identity registry binds each client identity to exactly one purpose: native evidence, runtime status for listed scopes, ownership authority, or Character projection. Platform refuses to register an identity whose public key (SPKI) equals the key of an identity registered for another purpose. It authenticates each operation only with an identity of that operation's purpose. It also holds the listener key of every routed node: the route descriptor of each scope registers the SPKI of the listener certificate that serves its tls_server_name, and Platform refuses a listener key equal to any client identity key, and a client identity key equal to any registered listener key. A listener key is never a client identity and authenticates no operation.

- The internal TLS adapter extracts the verified leaf's single DNS SAN. Native purpose setup parses exact SAN identities, including runtime status for configured scopes. Scope assignment calls the same isolation gate. `portal-rs/bin/oteryn-portal/src/internal_tls.rs:132–154`, `portal-rs/crates/gameauth/src/runtime.rs:699–729`, `portal-rs/crates/gameauth/src/scopes.rs:416–454`.
- `IdentityMap` rejects duplicate identities, including cross-purpose SAN reuse. The shared Game-route configuration keeps routes unavailable on overlap or malformed identities. `portal-rs/crates/internal-api/src/guard.rs:92–107`, `portal-rs/bin/oteryn-portal/src/game_routes.rs:38–40,183–186,267–285,446–455`.
- The internal guard has an SPKI SHA-256 identity variant, but its identity comparison matches one kind at a time. Gameauth configures the SAN variant. `portal-rs/crates/internal-api/src/guard.rs:14–45,120–126`, `portal-rs/crates/gameauth/src/runtime.rs:699–725`.
- The route digest covers `tls_server_name` and has no listener key. The Gateway and issuer endpoint structs also carry only `tls_server_name` for TLS identity. `portal-rs/crates/gameauth/src/admission/grant.rs:451–477`, `portal-rs/crates/gateway/src/wire.rs:51–60`, `portal-rs/crates/gameauth/src/admission/wire.rs:286–295`.

## Proposed contract replacements

The old blocks quote the specified base commit verbatim. Each new block replaces its corresponding old block upon acceptance.

### `OTERYN_V2_RUNTIME_STATUS_PROJECTION_CONTRACT.md:273–274`

Old

~~~~markdown
- authenticated service-to-service producer identity;
- authorization for status ingestion/consumption where required;
~~~~

Proposed

~~~~markdown
- authenticated service-to-service producer identity from a verified mTLS leaf, matched by both its exact single DNS SAN and SHA-256 of its DER-encoded SubjectPublicKeyInfo (SPKI). Each registered Game client identity belongs to exactly one operation purpose, including native evidence, runtime status, ownership authority, Character projection, and the dedicated recovery locator purpose in Gateway §19.6. Apply this rule to every registered Game client purpose. Runtime status identity grants access only for its listed canonical scopes. Each operation checks its own purpose and scope as applicable;
- authorization for status ingestion/consumption where required. Validate all Game client registrations and all gameplay listener keys as one configuration snapshot. Preserve exact SAN uniqueness. Refuse any client SPKI shared across purposes and any client SPKI equal to any registered gameplay listener SPKI, regardless of registration order. A listener SPKI grants no client identity or operation authority. Apply the comparison to every key accepted during rotation and to every registered route, including disabled routes. Malformed bindings or collisions make the Game routes governed by that registry unavailable, including native route issuance. Validate before activation and on every update. A failed snapshot cannot serve using partial bindings or cached readiness;
~~~~

### `OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:110–110`

Old

~~~~markdown
- **TLS identity:** the client verifies the server certificate for `tls_server_name` (SNI and name check) against the gameplay trust anchor and requires the negotiated ALPN to be exactly `alpn`; a mismatch terminates before any admission byte (FND-02). The trust anchor is Decision U3, a prerequisite of §7.3; until it is decided the dev/test path keeps the explicitly configured root used by `oteryn-dev-client`.
~~~~

Proposed

~~~~markdown
- **TLS identity:** under option B, the client verifies the public WebPKI chain and the Registry's `tls_server_name` (SNI and name check) and requires the negotiated ALPN to be exactly `alpn`. A mismatch terminates before any admission byte (FND-02). The endpoint carries no SPKI pin. The existing explicitly configured dev/test root remains limited to the dev/test mode that uses it.
~~~~

### `OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:258–267`

Old

~~~~markdown
For each Registry-issued `(WorldId, ChannelId)` the Registry holds one current route record: `host`, `port`, `tls_server_name`, `alpn = oteryn-game/1`, `protocol_major = 1`, `transport_profile = 1`, and `route_revision`, where

```text
route_revision = "rt." <registry route version, decimal> "." <first 32 hex of SHA-256(JCS(route descriptor))>
route descriptor = {world_id, channel_id, host, port, tls_server_name, alpn, protocol_major, transport_profile}
```

(at most 64 characters, FND-04 grammar). The digest binds the revision to one scope and one endpoint: a `route_revision` copied from another scope or another endpoint never matches, so it cannot redirect a client or be replayed elsewhere. The game node is deployed with the Registry's `route_revision` for its scope (node-boot D5 declared value) and reports it; Game admission compares the grant's `route_revision` with the node's (`ADMISSION_GRANT_ROUTE_STALE` on mismatch). Changing any descriptor field creates a new `route_revision`, which invalidates outstanding grants.

**U3 is a prerequisite of D3.** The client can trust a Registry-published `tls_server_name` only if the gameplay certificate chains to an anchor the client already holds. Recommendation: an Oteryn-operated gameplay CA, name-constrained to the gameplay domain, shipped with the client (pinned), with the server certificate's name equal to the Registry `tls_server_name`. Alternative: public WebPKI for the gameplay domain. D3 cannot be implemented until U3 is decided.
~~~~

Proposed

~~~~markdown
For each Registry-issued `(WorldId, ChannelId)` the Registry holds one current route record: `host`, `port`, `tls_server_name`, `listener_spki_sha256`, `alpn = oteryn-game/1`, `protocol_major = 1`, `transport_profile = 1`, and `route_revision`, where

```text
route_revision = "rt." <registry route version, decimal> "." <first 32 hex of SHA-256(JCS(route descriptor))>
route descriptor = {world_id, channel_id, host, port, tls_server_name, listener_spki_sha256, alpn, protocol_major, transport_profile}
```

The revision remains at most 64 characters (FND-04 grammar). `listener_spki_sha256` is the 64 lowercase hex characters of SHA-256 over the DER SPKI of the gameplay TLS leaf serving this route's `tls_server_name`. Registry publication requires verified certificate inventory for the deployed listener, with a name match and the declared SPKI. Game must check the leaf actually loaded into the serving TLS configuration against the Registry name and SPKI before accepting admission or reporting readiness for that revision. Repeat this check on boot and before activating any TLS reload. A missing, malformed or mismatched binding makes the route unavailable. A configured revision or a matching certificate/private-key pair alone cannot establish readiness. Publish the validated identity and route snapshot atomically. The Runtime Status Projection Contract governs SAN-plus-SPKI client authorization and collision refusal across all routes.

The digest binds the revision to one scope and endpoint. The Game node reports the Registry's revision for its scope and compares it with the grant (`ADMISSION_GRANT_ROUTE_STALE` on mismatch). A descriptor change, including a listener key change, advances the version and invalidates outstanding grants for the old revision. Renewal with the same listener key and descriptor keeps the revision. Drain the route for a key cutover until the deployed certificate, Registry and current Game report agree.

**U3 / I04 — option B.** Clients use public WebPKI, verify the route name and ALPN, and use no pin. The SPKI field is Registry/configuration data for key separation only. It is absent from the login and recovery endpoint objects. Per-route client pinning (option D) is deferred.
~~~~

### `OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:441–441`

Old

~~~~markdown
| U3 | Client trust anchor for the gameplay TLS certificate; prerequisite of D3. Recommended: Oteryn-operated, name-constrained gameplay CA pinned in the client; alternative WebPKI. Options and recommendation: §17A.5 | N4, item 3 | architect + owner |
~~~~

Proposed

~~~~markdown
| U3 | Resolved by I04 on 2026-11-28: public WebPKI, option B, with no client pin. Per-route client SPKI pinning (option D) is deferred. See §17A.5 | N4, item 3 | owner |
~~~~

### `OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:479–479`

Old

~~~~markdown
**Mode 34a (D172): Registry route record for testing/preproduction.** The §7.3 route record is stored on `game_channels` (`native_route_host`, `native_route_port`, `native_route_tls_server_name`, `native_route_version`, `native_route_revision`) with the §7.3 `route_revision` digest. It is published only through `NativeTopologyRegistry::publishRouteForPreproduction`, which is restricted to `testing`/`preproduction` like topology issuance (U8), and every read of the records refuses outside those environments on its own. An unchanged endpoint keeps its revision, and any endpoint change advances the version. `native_login_enabled` (default false) is the per-scope native login policy of §7.4 condition 2 in this mode. A stored record whose revision does not equal the one recomputed from its descriptor routes nowhere. The client verifies `tls_server_name` against the explicitly configured root used by `oteryn-dev-client` (§3.2). **Release gate:** U3 (gameplay CA), then D3 acceptance and U7 (production login policy), before any production route record exists.
~~~~

Proposed

~~~~markdown
**Mode 34a (D172): Registry route record for testing/preproduction.** The §7.3 record on `game_channels` stores the listener SPKI alongside `native_route_tls_server_name` once the new descriptor is enabled. Publication stays restricted to `testing`/`preproduction` through `NativeTopologyRegistry::publishRouteForPreproduction`, and each read enforces that restriction. An unchanged descriptor keeps its revision. Any descriptor change advances the version. `native_login_enabled` (default false) remains the per-scope condition in §7.4. A revision mismatch routes nowhere. The dev/test client uses its explicitly configured root until the staging WebPKI transition. **Release gate:** I04 selects option B. D3 acceptance and U7 (production login policy) are still required before any production route record exists.
~~~~

### `OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:507–507`

Old

~~~~markdown
Status: `PROPOSED — OWNER DECISIONS REQUIRED (U3 architect + owner, U7 Platform, U8 Platform + owner, U9 owner); ACTIVATES NOTHING, CHANGES NO FLAG, AUTHORIZES NO IMPLEMENTATION, KEY, CERTIFICATE, ROUTE RECORD OR DEPLOYMENT`. §18 applies to this section unchanged. It is numbered 17A so that no existing section number moves, and it amends §17.
~~~~

Proposed

~~~~markdown
Status: `PROPOSED — OWNER DECISIONS REQUIRED (U7 Platform, U8 Platform + owner, U9 owner); ACTIVATES NOTHING, CHANGES NO FLAG, AUTHORIZES NO IMPLEMENTATION, KEY, CERTIFICATE, ROUTE RECORD OR DEPLOYMENT`. I04 resolves the U3 trust choice. §18 applies to this section unchanged. It is numbered 17A so that no existing section number moves, and it amends §17.
~~~~

### `OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:515–515`

Old

~~~~markdown
1. **U3 closed** (architect + owner): the gameplay TLS client trust anchor is chosen (options in §17A.5) and the released client verifies `tls_server_name` against it.
~~~~

Proposed

~~~~markdown
1. **U3 client readiness**: I04 selects option B. The released client must verify the public WebPKI chain, the published `tls_server_name` and exact ALPN without a pin.
~~~~

### `OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:531–531`

Old

~~~~markdown
| Gameplay TLS trust | the client uses the explicitly configured root of `oteryn-dev-client` (§3.2) | the client pins the U3 anchor shipped with the release |
~~~~

Proposed

~~~~markdown
| Gameplay TLS trust | the dev/test client uses its explicitly configured root (§3.2) until the staging WebPKI transition | the client uses public WebPKI with exact route name and ALPN verification, without a pin |
~~~~

### `OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:542–542`

Old

~~~~markdown
1. The owner accepts this amendment and closes U3, U7, U8 and U9; the architect accepts D3 — documentation.
~~~~

Proposed

~~~~markdown
1. The owner accepts this amendment and closes U7, U8 and U9. The architect accepts D3 using the I04 trust choice — documentation.
~~~~

### `OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:544–544`

Old

~~~~markdown
3. Game ships a client release that pins the U3 anchor; `testing`/`preproduction` routes keep working — `client-first-safe`.
~~~~

Proposed

~~~~markdown
3. Game ships a client release that verifies WebPKI, the route name and ALPN without pinning. Keep the explicit root mode for existing dev/test routes and qualify the option B staging routes before promotion.
~~~~

### `OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:577–577`

Old

~~~~markdown
Options with a recommendation only; not decided.
~~~~

Proposed

~~~~markdown
Owner decision, 2026-11-28 (I04): option B. The table records the options considered.
~~~~

### `OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:586–586`

Old

~~~~markdown
**Recommendation: option A**, as §7.3 and U3 already recommend: an offline root, one name-constrained issuing CA, server leaves valid at most 30 days, and two roots in the client during a root rotation. Option B is the fallback if the owner will not operate a CA. The U3 CA is separate from the internal client CA of §17A.6.
~~~~

Proposed

~~~~markdown
**Selected: option B.** Use public WebPKI with no pinning. Option D is deferred. The internal client CA of §17A.6 remains separate from public gameplay trust.
~~~~

### `OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:592–592`

Old

~~~~markdown
- **Public Gateway** (`gateway` role): the only native-login endpoint exposed to the internet, behind the public TLS terminator, listening on `GATEWAY_LISTEN_ADDR`. It holds only the Gateway service credential (`OTERYN_PLATFORM_SERVICE_TOKEN_FILE`) and calls the issuer at `OTERYN_PLATFORM_BASE_URL`. It never holds a signing key or a database credential.
~~~~

Proposed

~~~~markdown
- **Public Gateway** (`gateway` role): the public native-login Gateway is reached through the Cloudflare Tunnel edge (owner decision, 2026-11-28). It listens on `GATEWAY_LISTEN_ADDR`, holds only the Gateway service credential and calls the private issuer. It holds neither signing keys nor database credentials. Internal Game mTLS remains on its private listener. The edge decision grants no change to gameplay TLS termination.
~~~~

### `OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:594–594`

Old

~~~~markdown
- **Internal mTLS listener** (`OTERYN_INTERNAL_TLS_BIND`, `OTERYN_INTERNAL_TLS_CERT_FILE`, `OTERYN_INTERNAL_TLS_KEY_FILE`, `OTERYN_INTERNAL_TLS_CLIENT_CA_FILE`): bound to a private interface of `<platform-host>` that only the game network reaches, never the public interface. It carries the runtime-status, scope-assignment and projection routes (§7.2, §5.2) with per-purpose client identities (U15) from an internal client CA, separate from the U3 gameplay CA.
~~~~

Proposed

~~~~markdown
- **Internal mTLS listener** (`OTERYN_INTERNAL_TLS_BIND`, `OTERYN_INTERNAL_TLS_CERT_FILE`, `OTERYN_INTERNAL_TLS_KEY_FILE`, `OTERYN_INTERNAL_TLS_CLIENT_CA_FILE`): bound to a private interface of `<platform-host>` reachable only from the game network. It carries the runtime-status, scope-assignment and projection routes (§7.2, §5.2) and uses the Runtime Status Projection Contract's per-purpose SAN and SPKI bindings. Its client CA is separate from public gameplay trust.
~~~~

## Qualification and rollout

- Verify correct SAN **and** SPKI, and refuse wrong SAN, wrong key, SAN from a different certificate, absent or ambiguous DNS SAN, untrusted chain and wrong purpose/scope. Exercise all protected operation purposes through the trusted TLS adapter.
- Refuse equal client keys under different SANs/purposes, equal listener/client keys in both insertion orders, and overlap through a disabled route or a rotation key. Present a verified listener certificate as a client with both unrelated and matching SANs. It must never authorize an operation.
- Verify missing and malformed fingerprints, a valid replacement TLS pair loaded with a stale Registry SPKI at boot or reload, concurrent registration/rotation, and fail-closed acquisition and reload with a previously valid snapshot. Verify that a collision serves neither an affected Game operation nor a new native route.
- Verify revisions against shared JCS fixtures. Test renewal with the same key, coordinated key replacement, stale Game evidence and old grant refusal. Confirm the endpoint response has exactly its existing members and WebPKI verifies name, chain and ALPN without a pin.
- Default off pending acceptance. Stage the client bindings, listener inventory and coordinated Game revision support in staging first. Compare inventory with deployed leaves, rehearse both rotations and the unavailable state, then enable enforcement and route issuance only for the fully qualified snapshot. If rollout fails, suspend affected issuance and exchange until a valid compatible snapshot is restored. Require separate production authorization.

## Game consumers

Game reference commit: `08cd69b736671c080870f653429ff5e5ae5b5042`. The listener boot path in `apps/game-server/src/node/serve.rs` validates the loaded leaf against the registered name and SPKI. Extend `RouteDescriptor` and the revision helper in `crates/gameplay/native-admission-source/src/runtime_status.rs` for shared digest fixtures. `apps/game-server/src/node/runtime_status.rs` continues to report the existing `route_revision` after that validation. The Registry gets the fingerprint from verified deployment inventory. `apps/game-server/src/bin/oteryn-game-ops.rs` is the Game-side RS-A1 key-separation check.

Capability bit: none. Command: none. Coordinate the descriptor and boot configuration behind the enforcement flag. Keep the existing endpoint, status report and admission grant shapes. Pin the accepted, merged amendment and its digest through Game's `docs/contracts/CROSS_REPOSITORY_CONTRACT_LOCK.json` before enabling the coordinated revision. The existing pin continues to identify its baseline.

## Open questions

- Which operator and evidence source attest the deployed gameplay leaf for each route, including after automated certificate renewal?
- What drain window and publication sequence will Game and Platform use for a listener key change, and what maximum overlap is needed for Game client key rotation?
- Which Cloudflare Tunnel ingress and origin TLS settings qualify the public Gateway edge? Gameplay TLS termination and any future client pin need separate decisions.
