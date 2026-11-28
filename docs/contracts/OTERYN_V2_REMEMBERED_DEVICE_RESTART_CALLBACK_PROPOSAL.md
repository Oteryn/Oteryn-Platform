# Oteryn-v2 remembered-device restart recovery callback (U23)

**Status — PROPOSED by Platform 2026-11-28.** Pending acceptance by the coordinator and owner. Implementation not authorized by this document.

Owner decisions (2026-11-28) — I05 = yes. I04 = option B (public WebPKI, no pinning). Option D (per-route SPKI pin) is deferred. Edge = Cloudflare Tunnel. “6 pisz” assigns Platform the listener-key and PITR-fence proposals.

## Basis

The accepted remembered-device protocol governs enrollment and rotation. Its existing callbacks rotate the bearer for character reads and ticket issuance. U23 asks whether a persistent family may recover an existing actor after restart when the in-memory handle is gone. `docs/contracts/OTERYN_V2_NATIVE_REMEMBERED_DEVICE_SESSION_CONTRACT.md:3–10,44–69,79–99,140–184`, `docs/contracts/OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:1070,1242–1286`.

The current issuer looks up and locks a handle by hash, refuses absence, revocation or expiry, and rechecks its bound family and current play generation. The same live-handle check applies to a stored-attempt retry. Fresh redemption can record the account, Character, World, Channel, generations and device family when issuing a handle. Device rotation already locks family and credential rows, checks their sequences, consumes the predecessor and applies the selected callback within the transaction. `portal-rs/crates/gameauth/src/admission/recovery.rs:454–478,498–551,683–699,741–764`, `portal-rs/crates/gameauth/src/admission/protocol3.rs:182–197`, `portal-rs/crates/gameauth/src/devices.rs:349–375,390–475`.

## Purpose and transport

- Add `NativeRestartRecovery` on a dedicated `POST /api/v2/game-auth/device-sessions/restart-recovery`. The native Game **client** calls Platform's public device-session authority over HTTPS through the Cloudflare Tunnel edge, in the same trusted origin as enrollment. Platform's device authority invokes the recovery issuer locally on the same PostgreSQL transaction. The client then presents the returned recovery grant to Game as `ClientResume`. Game remains the final authority on the actor and its placement. Platform opens no connection to Game.
- The server selects the purpose from the route. Keep the existing protocol-1 routes and protocol-3 handle recovery available under their current gates. Apply the accepted device-session transport checks using trusted edge/origin evidence, never caller forwarding headers. Require a remembered, bound family using the enrolled non-exportable key and its current bearer. An unbound or session family requires full browser sign-in for this path.
- Start a server-side restart binding at a successful fresh redemption that would issue a device-bound recovery handle. Bind it to that family, key, account, Character, World, original channel, security/play generations and the original handle's expiry bound. It is independent of the handle record and needs no handle on restart. A family with no qualifying binding is insufficient. A newer play generation, sign-out, explicit handle/actor recovery revocation, family revocation or deadline invalidates the binding. No backfill from a family or locator alone. Ordinary token rotation cannot extend the binding's deadline.

## Wire and proof

Use one `Authorization: OterynDevice <credential>` header with the accepted credential grammar. Require a strict JSON object (max 2048 bytes) with exactly these members:

| Member | Rule |
|---|---|
| `protocol_version` | Integer `2` |
| `client_id`, `family_id` | Canonical lowercase UUIDs from the enrolled client and vault |
| `rotation_counter` | Canonical decimal string, `0` through `9223372036854775807`, without leading zeros except `"0"`. Counter starts at 0 and equals the credential's stored sequence |
| `attempt_ref`, `character_id` | Canonical UUIDv7 |
| `offer` | Exact existing native Gateway §3.1 offer object |
| `device_proof` | Exact object with `kid` (43-character key thumbprint) and `sig` (86-character unpadded base64url Ed25519 signature) |

Sign the UTF-8 JCS of an object with exactly `purpose = "oteryn-native-restart-recovery-pop-v1"`, `protocol_version`, `client_id`, `family_id`, `rotation_counter`, `attempt_ref`, `character_id`, `offer`, `device_key_thumbprint = device_proof.kid`, and `device_credential_sha256` (lowercase hex SHA-256 of the exact presented bearer). Verify with the enrolled key. The distinct proof domain prevents use on enrollment or handle recovery. Changing any signed member invalidates the proof. Apply the accepted protocol's duplicate, unknown, encoding and transport refusal rules to the new shape.

Return HTTP 200 only after commit. The success object contains exactly `protocol_version: 2`, `device_credential` (successor), `family_id`, `rotation_counter` (successor), `absolute_expires_at`, `idle_expires_at`, and `recovery` (the existing §19.4 protocol-3 response object). Cap the full response at 8192 bytes. Use no-store and private cache controls on every result. The grant retains the existing `existing_actor_recovery` purpose, signing key, audience and profile. There is no fresh admission ticket, replacement recovery handle or OAuth token. The client atomically stores the successor and counter before using the grant. Qualifying clients track the counter from bound enrollment across all successful rotations. A vault with an unknown counter requires a fresh browser sign-in.

## Transaction, replay and refusal

1. Rate-limit before verification. Resolve the credential locator, then lock and recheck account, client policy, family and credential. Require the named family/client, exact bearer digest, matching stored credential sequence and bound key proof. Under the account serialization point, share the recovery-attempt and play-generation fence with normal handle recovery and fresh issuance. Recheck current security state and the family deadlines. Establish a common lock order across the issuer and rotation paths before activation.
2. If the proof and predecessor binding are valid but the credential was consumed, commit terminal family revocation and the revocation of its restart bindings and handles, then return generic 401. This applies to identical retries and concurrent repeats. An unknown bearer, wrong client/family/counter or invalid proof cannot revoke a family. On the new route, reject a current credential if the family's sequence differs, or if the counter would overflow.
3. For a current credential require the live restart binding, matching target and generations, and an unused `attempt_ref` in the shared fresh/handle/restart namespace. Enforce §19.4's one unretired recovery attempt per account across both recovery paths. Use its ownership check before routing, an applicable same-owner locator if present and the bound channel as fallback only under §19.4. An explicitly absent/conflicted actor or changed World cannot steer to another channel. Game checks the still-present actor before attaching. Bound grant validity by the current family and restart deadlines as well as the profile's grant TTL.
4. Atomically consume the predecessor, insert exactly one successor, update the idle deadline within the existing remembered limit, and persist the recovery attempt and grant. Leave the restart binding's expiry fixed. A confirmed transaction abort rolls back rotation and issuance together. Follow the accepted device contract for bounded retries of confirmed aborts. An ambiguous commit or response loss has no plaintext recovery path. Clients and intermediaries must never retry a possibly consumed predecessor. The client clears uncertain vault state and falls back to browser sign-in. The shared retirement fence remains in force for any grant that may have committed.

Malformed input returns 400, oversize input 413, and credential/proof/security or binding refusal returns one generic 401 (`device_authorization_unavailable`). Authenticated attempt conflicts or pending retirement return 409, with `Retry-After` for retirement. A disallowed or absent actor requires fresh login. Disabled or unavailable dependencies return 503. Return retry guidance with the same credential only for a confirmed precommit refusal. Treat any ambiguous transport result as uncertain rotation. Emit redacted result and rate-limit metrics. Exclude bearers, digests, proof signatures and grant bodies from logs and traces.

## Limits and rollout

| Scope | Initial bound |
|---|---|
| Trusted source | 30 requests/minute, including malformed and unauthenticated requests |
| Verified family | 6 requests/minute, across all attempts on this route |
| Account | 20 committed recovery attempts/hour across handle and restart paths, with at most one unretired attempt |
| Body | 2048-byte request, 8192-byte response |

Use durable counters across issuer replicas. Return 429 with `Retry-After`. Apply a family throttle only after authenticated family attribution. Preserve the accepted native client policy and existing device callback limits. Qualify trusted source attribution at the edge before enabling this route.

Keep the new route default off. Start in testing, then staging with bound remembered enrollment, §19.15 release gates and independent security review. Qualify vault serialization across processes and disable HTTP retries on this path. Disable restart issuance after a Platform restore until current family, credential sequence and revocation evidence are verified or affected families are invalidated and re-enrolled. Rollback disables the callback and preserves rotation and attempt history. Production requires separate authority.

## Qualification

- End-to-end restart with the process handle gone, vault intact and Game actor still present. Verify successor persistence and `ClientResume` against Game, including a valid same-owner locator and an expired or missing actor.
- Refuse session/unbound families, missing restart bindings, wrong owner/client/key/Character/World, stale play or security generation, expiry boundary, sign-out, explicit revocation and superseded locators. Verify signed-member mutation and cross-purpose proof refusal.
- Race two uses of one predecessor, regular device rotation, both recovery paths and fresh login. Verify one successor, one unretired attempt, terminal authenticated replay revocation, and zero unauthenticated revocations. Reuse `attempt_ref` across purposes and verify conflict.
- Inject failures before commit and after commit before response. Verify atomic rollback or uncertain-state sign-in with no duplicate grant. Exercise throttles across replicas and verify edge source spoofing refusal and log redaction.
- Exercise disabled and mixed-version behavior, including an old client without a counter, and prove restored credential history cannot revive consumed or revoked state.

## Open questions

- Confirm the initial restart horizon uses the original handle deadline. Any extension needs agreement on Game actor retention and recovery revocation.
- Confirm Game can use the existing recovery grant profile for this path, and agree the stable actor and revocation evidence needed at the staging gate.
- Confirm the v2 callback origin and client vault migration plan, trusted edge source mechanism and initial rate limits.
