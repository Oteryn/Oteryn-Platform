# Oteryn-v2 IP ban ownership amendment (2026-11-29)

## Status

`PROPOSED — DEFAULT-OFF`

soc-077. Adds the IP policy deferred by the [Game enforcement command contract](OTERYN_V2_GAME_ENFORCEMENT_COMMAND_CONTRACT.md), *Command families and capability negotiation*, and a versioned profile to the [enforcement wire](OTERYN_V2_ENFORCEMENT_AND_ENTITLEMENT_WIRE_CONTRACT_PROPOSAL.md) Part A. The accepted v1 stream and fixtures retain their MUTE/JAIL scope.

## 1. Authority and scope

Platform enforcement owns issuance, replacement, expiry and revocation of IP bans. An authorized staff decision binds the exact canonical source address, a bounded effective interval, policy revision and opaque audit reference to one sanction lineage. Platform rechecks current support authorization and confirmed MFA when it records a decision. Game owns local applicability and its durable enforcement receipt.

The proposed `IP_BAN` profile denies new or resumed native admission for a matching source. The target is one host address (IPv4 or IPv6, canonicalized identically on both sides, including mapped IPv4). Ranges and expansion to account, character or device sanctions require separate policy. This profile performs admission denial. Active-session termination, if separately authorized, follows the existing account revocation policy and requires separately accepted targeting rules before use for an IP ban. [Account revocation stream](OTERYN_V2_ACCOUNT_SECURITY_REVOCATION_STREAM_CONTRACT_PROPOSAL.md)

## 2. Gateway source assertion

1. At the public edge the login gateway derives the source from socket metadata. Behind a configured trusted proxy, require a single parsed forwarding address written by that proxy after it removes inbound forwarding values. Direct clients use the socket peer. Missing, malformed or ambiguous trusted-proxy evidence cannot authorize an IP-checked admission. The existing `source_of` fallback to the proxy's own address serves rate limiting only.
2. The gateway forwards the normalized address as one proposed private `Oteryn-Client-Source` header on the existing authenticated Gateway → Platform issuer call. The gateway constructs the header from the resolved address for that request, never forwarding a public copy. Platform accepts it only on a private route from the configured, authenticated gateway workload. Require TLS 1.3 and gateway mTLS for this feature. An intermediary can carry the value only inside that authenticated boundary and must reject or strip any ingress copy. The header conveys an address, not peer authentication.
3. Platform validates a single canonical value and evaluates its current IP-ban decision before issuing or returning any native admission proof, including replay and remembered-device issuance. Bind the source to the attempt's immutable identity. Changed source on a retry requires a new admission attempt, which is checked on its own source. Invalid evidence or unavailable policy fails closed with the issuer's bounded refusal. A ban refusal is generic and omits the matched address and staff details. Apply the check on every gateway path capable of returning fresh admission authority.
4. Game evaluates the source it observes on the gameplay connection. A proxied Game connection requires equivalent trusted ingress evidence. Game refuses admission or reconnect under the profile when that evidence or the ban projection is unavailable. A login address never substitutes for the source of a later connection.

At the pinned Platform base, `source_of` supplies rate-limit context and `Issuer::admit` / `Issuer::admit3` send the parsed public request. They do not carry the proposed assertion. [Gateway ingress](../../portal-rs/crates/gateway/src/lib.rs#L199) · [Private issuer client](../../portal-rs/crates/gateway/src/issuer.rs#L221) · [Native Gateway login contract §3.3](OTERYN_V2_NATIVE_GATEWAY_LOGIN_CONTRACT.md#33-gateway-to-platform)

## 3. Enforcement stream and result

Platform writes the private address-scoped decision and outbox command in one transaction. Game learns the decision by pulling the existing enforcement command/stream path. Use a separately versioned A1–A4 route group under `/internal/v2/support/enforcement-commands` with the same stream/read, exact command read, result and reconcile operations. Use the existing private reader and result roles, peer guards, ordered cursor and digest/receipt pattern. v1 readers receive only their existing profiles. [Enforcement wire Part A §§3–6](OTERYN_V2_ENFORCEMENT_AND_ENTITLEMENT_WIRE_CONTRACT_PROPOSAL.md#part-a--game-enforcement-command-wire-oteryn-v2-game-enforcement-wire-v1)

- An `IP_BAN` command replaces the account/character target fields with a typed `source_address` target. The address is fixed for the lineage. Bind the operation ID, sanction stream ID, decision and prior revisions, policy revision and effective interval as in Part A. `APPLY`, `REPLACE`, `REVOKE` and `EXPIRE` follow the existing ordering rules. Game applies expiry at the accepted cutoff with trusted time. Overlapping active sanctions deny admission until every applicable sanction ends.
- Game persists the operation, revision fence and local admission state before publishing the authoritative result. Reuse terminal `APPLIED`, `REPLACED`, `REVOKED`, `EXPIRED` and typed `REJECTED` results. Unsupported scope or profile yields `UNSUPPORTED`. Results bind the exact command digest and revision and carry no address. Platform reconciles overdue or restored operations by identity and generation through the existing result and restore path.
- Game catches up to an authoritative stream checkpoint before serving the profile after startup, restore or a gap. An empty page alone does not establish policy freshness. Joint acceptance fixes the completeness and maximum staleness rules before activation. If the consumer cannot establish freshness, it refuses admissions that require the IP check. Platform retains its own admission check regardless of Game publication lag.

The existing Platform staff enforcement and producer only recognize MUTE and JAIL. The address field travels only on the authenticated issuer boundary and authorized private Game command reads. Keep raw addresses out of public projections, receipt bodies, staff reason text, access logs, traces, metric labels and fixtures. Audit with opaque IDs and restrict access and retention of address-bearing decisions and commands. [Admin profile](../../portal-rs/crates/admin/src/support.rs#L309) · [Enforcement producer](../../portal-rs/crates/support/src/sanctions/enforcement.rs#L123)

## 4. Validation required before activation

Prove direct and proxied source attribution, spoofed/duplicate/missing header refusal, wrong gateway identity, mapped-address equality, address-bound replay, apply/replace/revoke/expire ordering, independent account sanctions, restart and stream catch-up, and admission and reconnect refusal for matching sources. Prove v1 isolation and redaction using synthetic data.
