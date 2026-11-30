# Oteryn-v2 remembered-device restart recovery callback (U23)

Status: accepted for testing, pre-production and staging (owner 2026-11-28, "2 tak" / "6 pisz"; coordinator acceptance after Codex review 6b0b1a85 CLEAN); production acceptance requires a separate owner decision.

Prior status (superseded 2026-11-28): Proposed by Platform 2026-11-28; pending acceptance by the coordinator and owner; implementation not authorized by this document.

Owner decisions (2026-11-28) — I05 = yes. I04 = option B (public WebPKI, no pinning). Option D (per-route SPKI pin) is deferred. Edge = Cloudflare Tunnel. “6 pisz” assigns Platform the listener-key and PITR-fence proposals.

## Basis

The accepted remembered-device protocol governs enrollment and rotation. Its existing callbacks rotate the bearer for character reads and ticket issuance. U23 asks whether a persistent family may recover an existing actor after restart when the in-memory handle is gone. `docs/contracts/OTERYN_V2_NATIVE_REMEMBERED_DEVICE_SESSION_CONTRACT.md:3–10,44–69,79–99,140–184`, `docs/contracts/OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md:1070,1242–1286`.

The current issuer looks up and locks a handle by hash, refuses absence, revocation or expiry, and rechecks its bound family and current play generation. The same live-handle check applies to a stored-attempt retry. Fresh redemption can record the account, Character, World, Channel, generations and device family when issuing a handle. Device rotation already locks family and credential rows, checks their sequences, consumes the predecessor and applies the selected callback within the transaction. `portal-rs/crates/gameauth/src/admission/recovery.rs:454–478,498–551,683–699,741–764`, `portal-rs/crates/gameauth/src/admission/protocol3.rs:182–197`, `portal-rs/crates/gameauth/src/devices.rs:349–375,390–475`.

## Purpose and transport

- Add `NativeRestartRecovery` on a dedicated `POST /api/v2/game-auth/device-sessions/restart-recovery`. The native Game **client** calls Platform's public device-session authority over HTTPS through the Cloudflare Tunnel edge, in the same trusted origin as enrollment. Platform's device authority invokes the recovery issuer locally on the same PostgreSQL transaction. The client then presents the returned recovery grant to Game using the existing `ClientResume` and its retained session checkpoint. Game remains the final authority on the actor and its placement. Platform opens no connection to Game.
- The server selects the purpose from the route. Keep the existing protocol-1 routes and protocol-3 handle recovery available under their current gates. Apply the accepted device-session transport checks using trusted edge/origin evidence, never caller forwarding headers. Require a remembered, bound family using the enrolled non-exportable key and its current bearer. An unbound or session family requires full browser sign-in for this path.
- Start a server-side restart binding at a successful fresh redemption that would issue a device-bound recovery handle. Bind it to that family, key, account, Character, World, original channel, security/play generations and the original handle's expiry bound. It is independent of the handle record and needs no handle on restart. A family with no qualifying binding is insufficient. A newer play generation, sign-out, explicit handle/actor recovery revocation, family revocation or deadline invalidates the binding. No backfill from a family or locator alone. Ordinary token rotation cannot extend the binding's deadline.

### Additive compatibility and activation

Game wire and persistence changes are strictly additive. Gate the callback, restart-binding writes and client restart path behind default-off Platform and client flags. Protocol-1 device-session HTTP messages, protocol-3 handle recovery, existing grant claims and the Game resume wire keep their current encodings and decoders. Existing Game session rows and device vault bytes still decode. Add any restart-only server records or Game client state in separate tables, nullable fields or separate versioned, origin-and-family-scoped protected vault entries. Keep the exact legacy vault encoding. Bind the restart metadata to the same credential generation and treat any missing, stale or partially saved state as ineligible for restart. An older client may still rotate the legacy credential. That rotation invalidates any unmatched restart metadata without changing legacy behavior.

For an opted-in bound family, checkpoint the non-authorizing continuity needed by the existing Game session client: the predecessor GameSessionId, World, connection generation, next CommandId, last applied server sequence, selected capabilities and any activity scope required by the existing lineage checks. Persist the checkpoint from an authenticated Game session and update it at committed session transitions and as continuity advances. Use the real predecessor and its last applied sequence in `ClientResume`. Validate the returned selection, continuity and full authoritative snapshot before exposing the recovered session. A missing checkpoint, insufficient continuity evidence or stale predecessor requires fresh sign-in. Game still authenticates the grant and adjudicates the actor and session under its existing rules. Clear restart metadata on sign-out, revocation, and uncertain local or remote rotation.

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

Return HTTP 200 only after commit. The success object contains exactly `protocol_version: 2`, `device_credential` (successor), `family_id`, `rotation_counter` (successor), `absolute_expires_at`, `idle_expires_at`, and `recovery` (the existing §19.4 protocol-3 response object). Cap the full response at 8192 bytes. All expiry times are integer UTC Unix seconds and equality is expired. All results carry `Cache-Control: no-store, private` and `Pragma: no-cache`. The grant retains the existing `existing_actor_recovery` purpose, signing key, audience and profile. There is no fresh admission ticket, replacement recovery handle or OAuth token. Under the existing cross-process credential lock, remove the predecessor from the live vault before sending the request, keeping the existing revocation journal. Persist the successor in the legacy format and publish matching counter metadata as one logical update before using the grant. A partial write leaves restart disabled until a new qualifying enrollment. Qualifying clients initialize the counter at zero on successful bound enrollment and increment it once for each validated protocol-1 successor under the credential lock. The protocol-1 responses keep their exact existing members. A vault with an unknown counter requires a fresh browser sign-in.

## Transaction, replay and refusal

1. Rate-limit before verification. Resolve the credential locator, then lock and recheck account, client policy, family and credential. Require the named family/client, exact bearer digest, matching stored credential sequence and bound key proof. Under the account serialization point, share the recovery-attempt and play-generation fence with normal handle recovery and fresh issuance. Recheck current security state and the family deadlines. Establish a common lock order across the issuer and rotation paths before activation.
2. If the proof and predecessor binding are valid but the credential was consumed, commit terminal family revocation and the revocation of its restart bindings and handles, then return generic 401. This applies to identical retries and concurrent repeats. An unknown bearer, wrong client/family/counter or invalid proof cannot revoke a family. On the new route, reject a current credential if the family's sequence differs, or if the counter would overflow.
3. For a current credential require the live restart binding, matching target and generations, and an unused `attempt_ref` in the shared fresh/handle/restart namespace. Enforce §19.4's one unretired recovery attempt per account across both recovery paths. Require a live authoritative ownership projection and verify ownership before checking World or routing. The mode 33a ownership bypass is ineligible. Use an applicable same-owner locator if present and the bound channel as fallback only under §19.4. An explicitly absent/conflicted actor or changed World cannot steer to another channel. Game checks the still-present actor before attaching. Bound grant validity by the current family and restart deadlines as well as the profile's grant TTL. Budget for Game's accepted verifier skew and clock uncertainty so that the grant cannot still be accepted at the earlier authorization deadline. Refuse without rotating if the remaining window cannot carry a valid grant.
4. Atomically consume the predecessor, insert exactly one successor, update the idle deadline within the existing remembered limit, and persist the recovery attempt and grant. Leave the restart binding's expiry fixed. A confirmed transaction abort rolls back rotation and issuance together. Follow the accepted device contract for bounded retries of confirmed aborts. An ambiguous commit or response loss has no plaintext recovery path. Clients and intermediaries must never retry a possibly consumed predecessor. The client clears uncertain vault state and falls back to browser sign-in. The shared retirement fence remains in force for any grant that may have committed.

Errors carry exactly `{"error":"<value>"}` using the accepted device-session envelope. Send the same cache headers as for success.

| HTTP | Exact error value | Meaning |
|---|---|---|
| 400 | `invalid_request` | Malformed input, including invalid proof encoding |
| 413 | `invalid_request` | Declared or actual body exceeds the bound |
| 401 | `device_authorization_unavailable` | Credential, proof, account, security, replay, binding or target refusal. A missing or disallowed actor requires fresh login. |
| 409 | `NATIVE_RECOVERY_ATTEMPT_CONFLICT` | Authenticated request reuses an attempt reference |
| 409 | `NATIVE_RECOVERY_ATTEMPT_PENDING` | An unretired attempt exists for the authenticated account. Include `Retry-After` through retirement. |
| 429 | `too_many_requests` | Throttle. Include `Retry-After`. |
| 503 | `device_authorization_unavailable` | Disabled route, transport or dependency unavailable |

The listed 409 and 429 responses are confirmed precommit refusals and permit the client to retain the predecessor for a new request. Use those responses only when no rotation or grant has committed. Other failures provide no predecessor retry guidance. A terminal replay denial leaves the family revoked. An attempt conflict requires a new reference. Pending retirement requires waiting and signing a new request. Treat ambiguous transport results as uncertain rotation. Emit redacted result and rate-limit metrics. Exclude bearers, digests, proof signatures and grant bodies from logs and traces.

## Limits and rollout

| Scope | Initial bound |
|---|---|
| Trusted source | 30 requests/minute, including malformed and unauthenticated requests |
| Verified family | 6 requests/minute, across all attempts on this route |
| Account | 20 committed recovery attempts/hour counted across handle and restart paths and enforced by the new callback, with at most one unretired attempt across both paths |
| Body | 2048-byte request, 8192-byte response |

Use durable counters across issuer replicas. Return 429 with `Retry-After`. Apply a family throttle only after authenticated family attribution. Preserve the accepted native client policy and existing device callback limits. Qualify trusted source attribution at the edge before enabling this route.

Keep the new route default off. Start in testing, then staging with bound remembered enrollment, §19.15 release gates and independent security review. Qualify vault serialization across processes and disable HTTP retries on this path. Disable restart issuance after a Platform restore until current family, credential sequence and revocation evidence are verified or affected families are invalidated and re-enrolled. Rollback disables the callback and preserves rotation and attempt history. Production requires separate authority.

## Qualification

- End-to-end restart with the process handle gone, vault intact and Game actor still present. Verify successor persistence and `ClientResume` against Game, including a valid same-owner locator and an expired or missing actor.
- Refuse session/unbound families, missing restart bindings, wrong owner/client/key/Character/World, stale play or security generation, expiry boundary, sign-out, explicit revocation and superseded locators. Verify signed-member mutation and cross-purpose proof refusal.
- Race two uses of one predecessor, regular device rotation, both recovery paths and fresh login. Verify one successor, one unretired attempt, terminal authenticated replay revocation, and zero unauthenticated revocations. Reuse `attempt_ref` across purposes and verify conflict.
- Inject failures before commit and after commit before response. Verify atomic rollback or uncertain-state sign-in with no duplicate grant. Exercise throttles across replicas and verify edge source spoofing refusal and log redaction.
- Exercise disabled and mixed-version behavior, including legacy vault and session decoding, an old client rotating the bearer, missing or stale checkpoints, and prove restored credential history cannot revive consumed or revoked state.

## Game consumers

Game reference commit: `08cd69b736671c080870f653429ff5e5ae5b5042`. Add the HTTP callback and strict success/error decoding in `crates/platform-client/src/native_login/owner_characters/device_transport.rs`. Extend the opt-in bound-key and vault handling in `crates/platform-client/src/device_sessions.rs` and `apps/client/src/device_login/`. The native entry flow in `apps/client/src/native_entry.rs` selects the restart path and uses `crates/session/src/recovery.rs` to restore continuity from the checkpoint before writing the existing `ClientResume`. Game's existing admission and resume authority still validates the grant, actor and session.

Gameplay capability bit: none. Gameplay command: none. The new operation is the versioned Platform HTTP callback `NativeRestartRecovery`. Use the existing negotiated recovery capabilities where required by the resume path. For any allocation in the cross-repository registry, number: assigned by coordinator. Pin the accepted, merged callback contract and digest via Game's `docs/contracts/CROSS_REPOSITORY_CONTRACT_LOCK.json` before enabling it.

## Open questions

- Confirm the initial restart horizon uses the original handle deadline. Any extension needs agreement on Game actor retention and recovery revocation.
- Confirm Game can use the existing recovery grant profile for this path, and agree the stable actor and revocation evidence needed at the staging gate.
- Confirm the v2 callback origin and client vault migration plan, trusted edge source mechanism and initial rate limits.
