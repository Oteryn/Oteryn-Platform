| ID | Gap | Severity | Effort | Oteryn-Game | Owner decision | Primary evidence |
| --- | --- | --- | --- | --- | --- | --- |
| [IDENTITY-01](#identity-01) | Live signup needs published legal editions | blocker-for-launch | M | No | Yes | [portal-rs/crates/web/src/routes/register.rs:139](../../../portal-rs/crates/web/src/routes/register.rs#L139) |
| [IDENTITY-02](#identity-02) | Login omits password reset, key recovery and compromised-email entry points | important | S | No | No | [portal-rs/templates/account/login/page.html:7](../../../portal-rs/templates/account/login/page.html#L7) |
| [IDENTITY-03](#identity-03) | Signup email correction can accept a new address without mail readiness | important | S | No | No | [portal-rs/bin/oteryn-portal/src/main.rs:555](../../../portal-rs/bin/oteryn-portal/src/main.rs#L555) |
| [IDENTITY-04](#identity-04) | Verification delivery retains plaintext bearer material | important | M | No | No | [portal-rs/crates/identity/src/verify.rs:27](../../../portal-rs/crates/identity/src/verify.rs#L27) |
| [IDENTITY-05](#identity-05) | Abandoned pending signups keep account and address claims | important | M | Conditional | Yes | [portal-rs/crates/identity/src/accounts.rs:61](../../../portal-rs/crates/identity/src/accounts.rs#L61) |
| [IDENTITY-06](#identity-06) | Registration repeats breached-password screening | important | S | No | No | [portal-rs/crates/identity/src/abuse/http.rs:206](../../../portal-rs/crates/identity/src/abuse/http.rs#L206) |
| [IDENTITY-07](#identity-07) | Web session revocation has no player-wide containment action | important | L | Yes | Yes | [portal-rs/crates/identity/src/sessions.rs:184](../../../portal-rs/crates/identity/src/sessions.rs#L184) |
| [IDENTITY-08](#identity-08) | Game revocation consumer and enforcement evidence remain outstanding | blocker-for-launch | L | Yes | Yes | [docs/contracts/OTERYN_V2_ACCOUNT_SECURITY_REVOCATION_STREAM_CONTRACT_PROPOSAL.md:3](../../../docs/contracts/OTERYN_V2_ACCOUNT_SECURITY_REVOCATION_STREAM_CONTRACT_PROPOSAL.md#L3) |
| [IDENTITY-09](#identity-09) | Password reset and recovery-key completion send no credential-change notice | important | M | No | No | [portal-rs/crates/identity/src/reset.rs:210](../../../portal-rs/crates/identity/src/reset.rs#L210) |
| [IDENTITY-10](#identity-10) | Email-only MFA enrollment is absent | important | M | No | Yes | [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:261](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L261) |
| [IDENTITY-11](#identity-11) | Email MFA delivery happens inside the request | important | M | No | No | [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:789](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L789) |
| [IDENTITY-12](#identity-12) | Resolved · Authenticator replacement and backup-code renewal | important | M | No | No | [mfa.rs:578](../../crates/identity/src/mfa.rs#L578) |
| [IDENTITY-13](#identity-13) | Remembered browsers and passkeys are hard to distinguish before revocation | important | M | No | No | [portal-rs/templates/account/mfa/page.html:47](../../../portal-rs/templates/account/mfa/page.html#L47) |
| [IDENTITY-14](#identity-14) | Passkey cannot serve as a second factor for a TOTP-protected account | important | L | No | Yes | [portal-rs/crates/identity/src/passkeys.rs:150](../../../portal-rs/crates/identity/src/passkeys.rs#L150) |
| [IDENTITY-15](#identity-15) | New-device alerts conflate separate browsers | important | M | No | No | [portal-rs/crates/identity/src/sessions.rs:212](../../../portal-rs/crates/identity/src/sessions.rs#L212) |
| [IDENTITY-16](#identity-16) | Native remembered devices lack real client and Game qualification | important | L | Yes | Yes | [portal-rs/crates/identity/GAP-22_NATIVE_DEVICE_QUALIFICATION.md:20](../../../portal-rs/crates/identity/GAP-22_NATIVE_DEVICE_QUALIFICATION.md#L20) |
| [IDENTITY-17](#identity-17) | Accepted U23 restart-recovery callback has no Platform implementation | important | L | Yes | Yes | [docs/contracts/OTERYN_V2_REMEMBERED_DEVICE_RESTART_CALLBACK_PROPOSAL.md:3](../../../docs/contracts/OTERYN_V2_REMEMBERED_DEVICE_RESTART_CALLBACK_PROPOSAL.md#L3) |
| [IDENTITY-18](#identity-18) | Security overview and setup wizard do not lead to each unfinished step | important | S | No | No | [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:173](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L173) |
| [IDENTITY-19](#identity-19) | Resolved · Owner email settings | important | M | No | No | [email_change_http.rs:241](../../crates/identity/src/email_change_http.rs#L241) |
| [IDENTITY-20](#identity-20) | Email-change mail has no terminal retention for expired or cancelled payloads | important | M | No | Yes | [portal-rs/crates/identity/src/email_change_mail.rs:126](../../../portal-rs/crates/identity/src/email_change_mail.rs#L126) |
| [IDENTITY-21](#identity-21) | PARTIAL · Account export covers additional owner-scoped tables | blocker-for-launch | L | No | Yes | [Export table inventory](../../crates/identity/src/export_records.rs) |
| [IDENTITY-22](#identity-22) | Verified closure needs real Game conformance | blocker-for-launch | L | Yes | Yes | [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:585](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L585) |
| [IDENTITY-23](#identity-23) | PARTIAL · Closure schedules Platform disposal and standalone billing expiry | blocker-for-launch | L | No | Yes | [Retention migration](../../migrations/20261130150000_retention.sql) |
| [IDENTITY-24](#identity-24) | Closure has no authenticated receipt or out-of-band progress notices | important | M | No | Yes | [portal-rs/crates/identity/src/account_lifecycle_http.rs:659](../../../portal-rs/crates/identity/src/account_lifecycle_http.rs#L659) |
| [IDENTITY-25](#identity-25) | Login and reset limits lack a durable account-wide password-work budget | important | M | No | Yes | [portal-rs/crates/web/src/ratelimit.rs:57](../../../portal-rs/crates/web/src/ratelimit.rs#L57) |
| [IDENTITY-26](#identity-26) | MFA login never upgrades the password hash and repeats expensive verification | important | M | No | No | [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:732](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L732) |
| [IDENTITY-27](#identity-27) | Email MFA mail transport has no positive browser test | important | M | No | No | [portal-rs/e2e/security/auth-mfa.spec.mjs:23](../../../portal-rs/e2e/security/auth-mfa.spec.mjs#L23) |
| [IDENTITY-28](#identity-28) | Security mail readiness and delivery states are fragmented | important | M | No | No | [portal-rs/crates/admin/src/mail_ops/mod.rs:23](../../../portal-rs/crates/admin/src/mail_ops/mod.rs#L23) |
| [IDENTITY-29](#identity-29) | Native device activation documentation omits the canonical environment selector | important | S | No | No | [docs/contracts/OTERYN_V2_NATIVE_REMEMBERED_DEVICE_SESSION_CONTRACT.md:23](../../../docs/contracts/OTERYN_V2_NATIVE_REMEMBERED_DEVICE_SESSION_CONTRACT.md#L23) |
| [IDENTITY-30](#identity-30) | Flag inventory omits real identity prerequisites and worker effects | important | S | No | No | [portal-rs/docs/FLAG_BOUNDARY.md:46](../../../portal-rs/docs/FLAG_BOUNDARY.md#L46) |
| [IDENTITY-31](#identity-31) | Purpose-specific security notices stop at basic credential events | nice-to-have | M | No | Yes | [portal-rs/crates/notify/src/service.rs:97](../../../portal-rs/crates/notify/src/service.rs#L97) |
| [IDENTITY-32](#identity-32) | Security activity UI is limited to the latest web-session records | nice-to-have | M | No | Yes | [portal-rs/crates/identity/src/sessions.rs:163](../../../portal-rs/crates/identity/src/sessions.rs#L163) |
| [IDENTITY-33](#identity-33) | Published legal changes have no existing-player acceptance flow | nice-to-have | M | No | Yes | [portal-rs/crates/identity/src/register.rs:119](../../../portal-rs/crates/identity/src/register.rs#L119) |
| [IDENTITY-34](#identity-34) | Staff authentication has no phishing-resistant secondary proof option | nice-to-have | L | No | Yes | [portal-rs/crates/identity/src/mfa.rs:719](../../../portal-rs/crates/identity/src/mfa.rs#L719) |
| [IDENTITY-35](#identity-35) | Fresh PostgreSQL migration blocks qualifying the identity suites · **DONE** on `093f215b18e781deb160bc413dd69891746990c3` | blocker-for-launch | S | No | Yes | [PostgreSQL 18.6 clean migration](../../crates/db/tests/migrations.rs#L191) |
| [IDENTITY-36](#identity-36) | Signup character launch needs a joined browser-to-Game qualification | important | M | Yes | Yes | [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:338](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L338) |
| [IDENTITY-37](#identity-37) | Address-change requests do not share the worker’s mail-readiness check | important | S | No | No | [portal-rs/crates/identity/src/email_change_http.rs:21](../../../portal-rs/crates/identity/src/email_change_http.rs#L21) |
| [IDENTITY-38](#identity-38) | Player security step-up has no MFA assurance level | important | M | No | Yes | [portal-rs/crates/identity/src/credentials_http.rs:395](../../../portal-rs/crates/identity/src/credentials_http.rs#L395) |
| [IDENTITY-39](#identity-39) | Resolved · Account devices | nice-to-have | M | No | No | [sessions_http.rs:80](../../crates/identity/src/sessions_http.rs#L80) |
| [IDENTITY-40](#identity-40) | Account overview reports native login status as permanently unavailable | important | M | Conditional | No | [portal-rs/templates/account/overview.html:16](../../../portal-rs/templates/account/overview.html#L16) |
| [IDENTITY-41](#identity-41) | Account overview omits several planned account-status notices | important | M | No | No | [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:297](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L297) |
| [IDENTITY-42](#identity-42) | Return-to-game mail has no distinct optional consent | nice-to-have | M | No | Yes | [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:326](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L326) |

# Identity gap audit

Audited `c55771ec0968cb8965cdd9b7716745838993a65f`, the head of `codex/integration-17`. Evidence links point to the audited source. Scope covers Identity, account mail in Notify, Web authentication and the binary composition that owns several Identity HTTP modules. Adjacent staff, Game-auth, character and player-data code was checked at the identity boundary.

Severity reflects launch impact for the intended portal. An optional product improvement is listed as a gap with its decision dependency. S means a localized change, M means work across a service and its callers, and L means a multi-domain change or cross-repository qualification. The Game column indicates a required Game implementation or proof. The owner column indicates a policy, publication, rollout or migration-history decision.

## Findings

### IDENTITY-01

**Live signup needs published legal editions.** Signup checks published immutable legal editions before rendering or accepting the form. Local and testing can use the packaged placeholder. The strict path needs final versions, and the startup test supplies final text explicitly after exercising refusal. The audit does not establish that a production database has approved text.

Evidence. [portal-rs/crates/web/src/routes/register.rs:139](../../../portal-rs/crates/web/src/routes/register.rs#L139) [L315](../../../portal-rs/crates/web/src/routes/register.rs#L315) [L336](../../../portal-rs/crates/web/src/routes/register.rs#L336) · [portal-rs/crates/identity/src/consents.rs:8](../../../portal-rs/crates/identity/src/consents.rs#L8) [L180](../../../portal-rs/crates/identity/src/consents.rs#L180) [L427](../../../portal-rs/crates/identity/src/consents.rs#L427) · [portal-rs/bin/oteryn-portal/tests/startup.rs:138](../../../portal-rs/bin/oteryn-portal/tests/startup.rs#L138) [L152](../../../portal-rs/bin/oteryn-portal/tests/startup.rs#L152)

**Implementation.** Have the owner approve the bilingual terms and privacy editions, publish through the existing editorial workflow, and verify the exact configured versions with the live signup check and a disposable signup. Owners are legal/editorial, `crates/content/src/pages/`, `crates/identity/src/consents.rs`, and `crates/web/src/routes/register.rs`.

### IDENTITY-02

**Login omits password reset, key recovery and compromised-email entry points.** Both login variants expose signup and optional passkeys. The MFA variant offers recovery-key factor removal. Password reset is linked from editorial help, while the signed-out key and email recovery routes have no corresponding login links. The existing services implement the plan’s signed-out operations (§5.5).

Evidence. [portal-rs/templates/account/login/page.html:7](../../../portal-rs/templates/account/login/page.html#L7) · [portal-rs/templates/account/mfa/page.html:7](../../../portal-rs/templates/account/mfa/page.html#L7) · [portal-rs/crates/identity/src/reset_http.rs:210](../../../portal-rs/crates/identity/src/reset_http.rs#L210) · [portal-rs/crates/identity/src/recovery_key_http.rs:35](../../../portal-rs/crates/identity/src/recovery_key_http.rs#L35) · [portal-rs/crates/identity/src/email_change_http.rs:50](../../../portal-rs/crates/identity/src/email_change_http.rs#L50) · [portal-rs/templates/pages/editorial.html:1](../../../portal-rs/templates/pages/editorial.html#L1)

**Implementation.** Put flag-aware localized links to a recovery choice page or the existing endpoints on both login variants, with a discoverable path from a refused login to resend and pending-address correction where enabled. Test navigation with features on and off in both locales. Owners are `templates/account/{login,mfa,reset}/`, `crates/identity/src/{login_http,mfa_http,reset_http,email_change_http,recovery_key_http}.rs` and `e2e/security/`.

### IDENTITY-03

**Signup email correction can accept a new address without mail readiness.** The production composition blocks signup and verification resend POSTs when mail configuration cannot register the delivery handler. The correction POST aliases are outside that guard. Correction changes the pending account address and issues a replacement verification job, so the same missing-handler configuration can strand the corrected signup.

Evidence. [portal-rs/bin/oteryn-portal/src/main.rs:555](../../../portal-rs/bin/oteryn-portal/src/main.rs#L555) · [portal-rs/bin/oteryn-portal/src/registration_delivery.rs:354](../../../portal-rs/bin/oteryn-portal/src/registration_delivery.rs#L354) [L367](../../../portal-rs/bin/oteryn-portal/src/registration_delivery.rs#L367) · [portal-rs/crates/web/src/routes/verify.rs:321](../../../portal-rs/crates/web/src/routes/verify.rs#L321) [L495](../../../portal-rs/crates/web/src/routes/verify.rs#L495) [L518](../../../portal-rs/crates/web/src/routes/verify.rs#L518)

**Implementation.** Extend the admission guard to every correction POST alias and test the composed route with readiness on and off, including assertion of unchanged address, token and outbox on refusal. Owners are `bin/oteryn-portal/src/registration_delivery.rs` and `crates/web/src/routes/verify_budget_tests.rs`.

### IDENTITY-04

**Verification delivery retains plaintext bearer material.** Verification tokens are hashed in their authority table, but the job stores the URL bearer in plaintext and resend reads it back from job history. Job completion leaves the payload intact, scheduler pruning is for scheduled rows, and token cleanup only removes verification rows from the authority table. Reset delivery already establishes an encrypted-payload pattern.

Evidence. [portal-rs/crates/identity/src/verify.rs:27](../../../portal-rs/crates/identity/src/verify.rs#L27) [L36](../../../portal-rs/crates/identity/src/verify.rs#L36) [L97](../../../portal-rs/crates/identity/src/verify.rs#L97) · [portal-rs/crates/db/src/outbox.rs:168](../../../portal-rs/crates/db/src/outbox.rs#L168) [L241](../../../portal-rs/crates/db/src/outbox.rs#L241) · [portal-rs/bin/oteryn-portal/src/worker.rs:83](../../../portal-rs/bin/oteryn-portal/src/worker.rs#L83) · [portal-rs/crates/identity/src/reset_delivery.rs:60](../../../portal-rs/crates/identity/src/reset_delivery.rs#L60)

**Implementation.** Use a purpose-bound delivery envelope and a bounded resend window, retain a usable encrypted payload only while its link can be resent, and scrub terminal or invalidated material with a bounded worker. Preserve already-issued link behavior through the transition. Owners are `crates/identity/src/verify.rs`, `bin/oteryn-portal/src/{registration_delivery,worker}.rs`, and an additive migration if needed.

### IDENTITY-05

**Abandoned pending signups keep account and address claims.** Verification cleanup expires tokens. Neither it nor the account creation and address-claim logic releases abandoned pending identities. Pending identities can recover through the existing mail and correction paths. Indefinite storage and reservation of never-verified signups still need an explicit policy, including signups that already issued a character command.

Evidence. [portal-rs/crates/identity/src/accounts.rs:61](../../../portal-rs/crates/identity/src/accounts.rs#L61) [L90](../../../portal-rs/crates/identity/src/accounts.rs#L90) · [portal-rs/bin/oteryn-portal/src/worker.rs:83](../../../portal-rs/bin/oteryn-portal/src/worker.rs#L83) · [portal-rs/crates/web/src/routes/register_character.rs:117](../../../portal-rs/crates/web/src/routes/register_character.rs#L117) [L132](../../../portal-rs/crates/web/src/routes/register_character.rs#L132) · [portal-rs/crates/identity/src/reset.rs:244](../../../portal-rs/crates/identity/src/reset.rs#L244)

**Implementation.** Choose a disclosed pending retention period and implement bounded reconciliation that distinguishes safe abandoned signups from accounts with pending or committed Game-side work. Test resend and correction races and verify that released addresses can register again. Owners are `crates/identity/src/{accounts,verify}.rs`, `crates/web/src/routes/register_character.rs`, and `bin/oteryn-portal/src/worker.rs`; coordinate with Game if the policy disposes of committed characters.

### IDENTITY-06

**Registration repeats breached-password screening.** The proof middleware checks the proposed password after proof consumption, then both normal signup branches check it again. Separate policy reads add work to every valid signup and can surface inconsistent outcomes if the dependency changes between checks. The proof client already marks the form busy while processing.

Evidence. [portal-rs/crates/identity/src/abuse/http.rs:206](../../../portal-rs/crates/identity/src/abuse/http.rs#L206) · [portal-rs/crates/identity/src/register.rs:97](../../../portal-rs/crates/identity/src/register.rs#L97) · [portal-rs/crates/web/src/routes/register_character.rs:81](../../../portal-rs/crates/web/src/routes/register_character.rs#L81) · [portal-rs/crates/identity/src/abuse/registration.js:1](../../../portal-rs/crates/identity/src/abuse/registration.js#L1)

**Implementation.** Give the registration service a typed, request-bound result of the accepted password policy check, while preserving checks for callers that enter the service directly. Verify valid, breached and unavailable submissions. Owners are `crates/identity/src/{abuse,register}.rs`, `crates/identity/src/abuse/`, and `crates/web/src/routes/register_character.rs`.

### IDENTITY-07

**Web session revocation has no player-wide containment action.** The player’s all-sessions action deletes web sessions. Native-family removal is separate, and the game-login “not me” panel links to sessions and password change. Staff has a separate broader domain action. The player has no single action to terminate web, OAuth, remembered devices and active Game sessions while retaining a clear completion status.

Evidence. [portal-rs/crates/identity/src/sessions.rs:184](../../../portal-rs/crates/identity/src/sessions.rs#L184) [L294](../../../portal-rs/crates/identity/src/sessions.rs#L294) · [portal-rs/crates/identity/src/native_devices.rs:119](../../../portal-rs/crates/identity/src/native_devices.rs#L119) · [portal-rs/crates/playerdata/src/logins/web.rs:82](../../../portal-rs/crates/playerdata/src/logins/web.rs#L82) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:840](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L840)

**Implementation.** Add an explicit recent-proof containment action and reuse the durable credential revocation boundary. Publish the appropriate account generation event and distinguish local revocation from a Game-confirmed terminal result. Cover stale proofs, duplicate submissions and subsequent browser, native and Game refusal. Owners are `crates/identity/src/{sessions,sessions_http,security_revocations}.rs`, `crates/playerdata/src/logins/web.rs` and the Game consumer. The owner decides scope of the new self-service action.

### IDENTITY-08

**Game revocation consumer and enforcement evidence remain outstanding.** Platform implements the producer and staff kick seam. The environment-limited accepted contract requires Game to terminalize older sessions, deny affected reconnect proofs and refuse reconnect when its stream evidence is stale. The contract records the remaining Game implementation authority and requires a real actor-to-reconnect E2E result. Platform source cannot establish either.

Evidence. [docs/contracts/OTERYN_V2_ACCOUNT_SECURITY_REVOCATION_STREAM_CONTRACT_PROPOSAL.md:3](../../../docs/contracts/OTERYN_V2_ACCOUNT_SECURITY_REVOCATION_STREAM_CONTRACT_PROPOSAL.md#L3) [L77](../../../docs/contracts/OTERYN_V2_ACCOUNT_SECURITY_REVOCATION_STREAM_CONTRACT_PROPOSAL.md#L77) [L88](../../../docs/contracts/OTERYN_V2_ACCOUNT_SECURITY_REVOCATION_STREAM_CONTRACT_PROPOSAL.md#L88) [L108](../../../docs/contracts/OTERYN_V2_ACCOUNT_SECURITY_REVOCATION_STREAM_CONTRACT_PROPOSAL.md#L108) · [portal-rs/crates/identity/src/security_revocations.rs:212](../../../portal-rs/crates/identity/src/security_revocations.rs#L212) [L269](../../../portal-rs/crates/identity/src/security_revocations.rs#L269) · [portal-rs/bin/oteryn-portal/src/main.rs:564](../../../portal-rs/bin/oteryn-portal/src/main.rs#L564)

**Implementation.** Obtain Game consumer authorization, qualify ordered application and freshness, and run an admitted-session lifecycle for password change, ban and staff kick. Expose only evidence-backed operator status and obtain separate production acceptance. Owners are Game’s session service, `crates/identity/src/security_revocations.rs` and the Platform integration qualification.

### IDENTITY-09

**Password reset and recovery-key completion send no credential-change notice.** The signed-in password change enqueues a security notification. Mail reset completion and key recovery record credential changes and revoke authorization, then commit without enqueueing the same notice. The reset-request email precedes completion and is a different event.

Evidence. [portal-rs/crates/identity/src/reset.rs:210](../../../portal-rs/crates/identity/src/reset.rs#L210) [L223](../../../portal-rs/crates/identity/src/reset.rs#L223) · [portal-rs/crates/identity/src/recovery_key.rs:249](../../../portal-rs/crates/identity/src/recovery_key.rs#L249) [L263](../../../portal-rs/crates/identity/src/recovery_key.rs#L263) · [portal-rs/crates/identity/src/credentials.rs:132](../../../portal-rs/crates/identity/src/credentials.rs#L132) · [portal-rs/crates/notify/src/service.rs:98](../../../portal-rs/crates/notify/src/service.rs#L98)

**Implementation.** Enqueue a localized mandatory security notice transactionally on confirmed password replacement, addressed to the eligible current mailbox with an account recovery pointer. Check rollback, replay, and changed-recipient delivery refusal. Owners are `crates/identity/src/{reset,recovery_key,credentials}.rs` and `crates/notify/src/service.rs`.

### IDENTITY-10

**Email-only MFA enrollment is absent.** The mail code is an implemented fallback to an already-enrolled, confirmed TOTP challenge. An account whose player cannot enroll an authenticator has no separate email MFA enrollment and management path. Staff proof intentionally accepts fresh TOTP.

Evidence. [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:261](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L261) [L284](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L284) · [portal-rs/crates/identity/src/mfa.rs:325](../../../portal-rs/crates/identity/src/mfa.rs#L325) [L498](../../../portal-rs/crates/identity/src/mfa.rs#L498) [L536](../../../portal-rs/crates/identity/src/mfa.rs#L536) [L543](../../../portal-rs/crates/identity/src/mfa.rs#L543) · [portal-rs/crates/identity/src/mfa_http.rs:74](../../../portal-rs/crates/identity/src/mfa_http.rs#L74)

**Implementation.** Decide which player operations can accept an email-only factor and preserve the strong staff boundary. Add explicit opt-in using verified mail, recovery and revocation rules, plus PL/EN setup, login and removal tests. Owners are `crates/identity/src/{mfa,mfa_http}.rs`, `templates/account/mfa/`, `crates/notify/` and an additive migration.

### IDENTITY-11

**Email MFA delivery happens inside the request.** The fallback issues and commits a short-lived secret, then waits for SMTP in the HTTP handler. T36 calls for outbox mail. Transport failure presents a failed request and leaves code lifecycle to retry or expiry. The current code intentionally preserves older codes until SMTP accepts a replacement.

Evidence. [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:789](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L789) · [portal-rs/crates/identity/src/mfa_http.rs:790](../../../portal-rs/crates/identity/src/mfa_http.rs#L790) [L811](../../../portal-rs/crates/identity/src/mfa_http.rs#L811) [L820](../../../portal-rs/crates/identity/src/mfa_http.rs#L820) · [portal-rs/crates/identity/src/mfa.rs:543](../../../portal-rs/crates/identity/src/mfa.rs#L543) [L563](../../../portal-rs/crates/identity/src/mfa.rs#L563)

**Implementation.** Use a bounded durable delivery job with encrypted code material, stable delivery ID, current challenge/address checks and acknowledgement-driven replacement. Keep absent-worker and transport failure visible and cover retry, expiry and stale mail under actual PostgreSQL. Owners are `crates/identity/src/{mfa,mfa_http}.rs`, `crates/notify/`, and `bin/oteryn-portal/src/worker.rs`.

### IDENTITY-12

**Resolved.** An owner can renew backup codes with password and authenticator proof. Old codes are retired and a security notice is queued in the same transaction. Replacement keeps the old authenticator active until the new manual key is confirmed. No QR encoder is locked.

### IDENTITY-13

**Remembered browsers and passkeys are hard to distinguish before revocation.** The remembered browser form shows a removal ordinal rather than recognizable metadata. The passkey page’s view model is a list of IDs, so it cannot show a user-chosen label, last used time or authenticator description. Players with several devices cannot reliably pick the device they lost.

Evidence. [portal-rs/templates/account/mfa/page.html:47](../../../portal-rs/templates/account/mfa/page.html#L47) · [portal-rs/templates/account/passkeys/page.html:20](../../../portal-rs/templates/account/passkeys/page.html#L20) · [portal-rs/crates/identity/src/mfa_http.rs:853](../../../portal-rs/crates/identity/src/mfa_http.rs#L853) · [portal-rs/crates/identity/src/passkeys_http.rs:106](../../../portal-rs/crates/identity/src/passkeys_http.rs#L106) [L150](../../../portal-rs/crates/identity/src/passkeys_http.rs#L150)

**Implementation.** Add sanitized owner-scoped labels, created and last-used dates, expiry and an intelligible current-device indicator where evidence exists. Cover owner-only rename and revocation, escaped labels, stale entries and safe fallback for existing rows. Owners are `crates/identity/src/{mfa,mfa_http,passkeys,passkeys_http}.rs`, `templates/account/{mfa,passkeys}/` and additive migrations.

### IDENTITY-14

**Passkey cannot serve as a second factor for a TOTP-protected account.** Passkey sign-in and management exist. The service and browser navigation deliberately exclude mandatory-MFA accounts, and passkey login discards pending MFA state. A player who already enabled TOTP cannot add a security key as a second factor or a backup. This is a product capability gap, with policy coverage for the current restriction.

Evidence. [portal-rs/crates/identity/src/passkeys.rs:150](../../../portal-rs/crates/identity/src/passkeys.rs#L150) [L239](../../../portal-rs/crates/identity/src/passkeys.rs#L239) [L327](../../../portal-rs/crates/identity/src/passkeys.rs#L327) · [portal-rs/crates/identity/src/passkeys_http.rs:342](../../../portal-rs/crates/identity/src/passkeys_http.rs#L342) [L350](../../../portal-rs/crates/identity/src/passkeys_http.rs#L350) · [portal-rs/e2e/security/auth-passkey-navigation.spec.mjs:9](../../../portal-rs/e2e/security/auth-passkey-navigation.spec.mjs#L9) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:735](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L735)

**Implementation.** Decide whether a verified passkey replaces or supplements TOTP for players and which proof can satisfy staff or native OAuth. Implement dedicated bound ceremonies and factor provenance in the relevant login or step-up paths, with explicit no-downgrade tests. Owners are `crates/identity/src/{passkeys,passkeys_http,mfa,mfa_http}.rs` and `templates/account/`.

### IDENTITY-15

**New-device alerts conflate separate browsers.** Login history and alerts are wired, but the stored known-device identifier is only the hash of a user-agent summary. Different browsers on the same browser and OS build can share it, and missing evidence always looks new. The security message has no actionable suspicious-login route.

Evidence. [portal-rs/crates/identity/src/sessions.rs:212](../../../portal-rs/crates/identity/src/sessions.rs#L212) [L226](../../../portal-rs/crates/identity/src/sessions.rs#L226) [L235](../../../portal-rs/crates/identity/src/sessions.rs#L235) · [portal-rs/crates/web/src/session.rs:162](../../../portal-rs/crates/web/src/session.rs#L162) · [portal-rs/crates/notify/src/service.rs:153](../../../portal-rs/crates/notify/src/service.rs#L153) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:737](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L737)

**Implementation.** Use an expiring, purpose-specific first-party browser identifier for alert deduplication without using it as authentication. Show time and useful device context, link to containment, and test separate profiles with identical user agents, no identifier and expired identifiers. Owners are `crates/web/src/session.rs`, `crates/identity/src/sessions.rs`, and `crates/notify/{src,locales}/`.

### IDENTITY-16

**Native remembered devices lack real client and Game qualification.** The protocol and browser management are present. The accepted service contract restricts Rust activation to qualified nonproduction and requires client vault, serialized rotation, real TLS, Game-world behavior and independent review for release evidence. Browser fixture rows and the configuration status cannot prove those results.

Evidence. [portal-rs/crates/identity/GAP-22_NATIVE_DEVICE_QUALIFICATION.md:20](../../../portal-rs/crates/identity/GAP-22_NATIVE_DEVICE_QUALIFICATION.md#L20) [L33](../../../portal-rs/crates/identity/GAP-22_NATIVE_DEVICE_QUALIFICATION.md#L33) · [docs/contracts/OTERYN_V2_NATIVE_REMEMBERED_DEVICE_SESSION_CONTRACT.md:21](../../../docs/contracts/OTERYN_V2_NATIVE_REMEMBERED_DEVICE_SESSION_CONTRACT.md#L21) [L164](../../../docs/contracts/OTERYN_V2_NATIVE_REMEMBERED_DEVICE_SESSION_CONTRACT.md#L164) [L186](../../../docs/contracts/OTERYN_V2_NATIVE_REMEMBERED_DEVICE_SESSION_CONTRACT.md#L186) · [portal-rs/crates/identity/src/native_devices.rs:119](../../../portal-rs/crates/identity/src/native_devices.rs#L119) · [portal-rs/crates/identity/src/credentials_http.rs:588](../../../portal-rs/crates/identity/src/credentials_http.rs#L588)

**Implementation.** Qualify client enrollment and opt-in, protected custody, rotation across process boundaries and sign-out, then prove browser revocation through native issuance, Game redemption and active-session policy. Keep launch enablement subject to the applicable owner decision. Owners are `crates/gameauth/src/devices.rs`, `crates/identity/src/{native_devices,credentials_http}.rs`, Game client/session code, and deployment configuration.

### IDENTITY-17

**Accepted U23 restart-recovery callback has no Platform implementation.** The latest U23 contract accepts a distinct v2 callback for limited environments. The existing handle recovery and v1 device route inventory contain no restart adapter. Absent in the products after running `rg -ni -e 'restart.recover' -e 'restart.binding' -e restart_callback portal-rs/{crates,bin,migrations,docs,README.md}`. The browser qualification note still calls the contract question open.

Evidence. [docs/contracts/OTERYN_V2_REMEMBERED_DEVICE_RESTART_CALLBACK_PROPOSAL.md:3](../../../docs/contracts/OTERYN_V2_REMEMBERED_DEVICE_RESTART_CALLBACK_PROPOSAL.md#L3) [L17](../../../docs/contracts/OTERYN_V2_REMEMBERED_DEVICE_RESTART_CALLBACK_PROPOSAL.md#L17) [L42](../../../docs/contracts/OTERYN_V2_REMEMBERED_DEVICE_RESTART_CALLBACK_PROPOSAL.md#L42) [L76](../../../docs/contracts/OTERYN_V2_REMEMBERED_DEVICE_RESTART_CALLBACK_PROPOSAL.md#L76) · [portal-rs/crates/gameauth/src/devices_http.rs:54](../../../portal-rs/crates/gameauth/src/devices_http.rs#L54) · [portal-rs/crates/identity/GAP-22_NATIVE_DEVICE_QUALIFICATION.md:47](../../../portal-rs/crates/identity/GAP-22_NATIVE_DEVICE_QUALIFICATION.md#L47) · [portal-rs/docs/FLAG_BOUNDARY.md:89](../../../portal-rs/docs/FLAG_BOUNDARY.md#L89)

**Implementation.** Implement the accepted separate default-off boundary with transactionally bound rotation, issuance, accounting and persistent revocation. Qualify end-to-end restart and refusals using the real Game client and session authority, update qualification documentation, and keep production behind separate acceptance. Owners are `crates/gameauth/src/{devices,admission}/`, `crates/web/src/surface.rs`, `bin/oteryn-portal/`, and Game’s native client and resume paths.

### IDENTITY-18

**Security overview and setup wizard do not lead to each unfinished step.** Account navigation exposes several implemented security pages. The plan’s security landing redirects directly to password change, and the wizard links the key and generic security link while rendering MFA and backup email steps as static status text. It can link a disabled recovery-key page when flags are independent.

Evidence. [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:173](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L173) [L281](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L281) · [portal-rs/crates/identity/src/credentials_http.rs:104](../../../portal-rs/crates/identity/src/credentials_http.rs#L104) [L135](../../../portal-rs/crates/identity/src/credentials_http.rs#L135) · [portal-rs/crates/identity/src/security_wizard.rs:263](../../../portal-rs/crates/identity/src/security_wizard.rs#L263) [L286](../../../portal-rs/crates/identity/src/security_wizard.rs#L286) · [portal-rs/crates/identity/src/navigation.rs:125](../../../portal-rs/crates/identity/src/navigation.rs#L125) [L175](../../../portal-rs/crates/identity/src/navigation.rs#L175)

**Implementation.** Make the existing security landing a localized index or direct it to a complete wizard and present reachable, flag-aware actions for verification, MFA, passkeys, recovery, backup email and devices. Keep independent password and sudo routes. Owners are `crates/identity/src/{credentials_http,navigation,security_wizard}.rs`, `templates/account/` and account-navigation tests.

### IDENTITY-19

**Resolved.** Settings show the masked backup address and pending deadline. The owner can cancel the pending change or remove the backup address with fresh proof. Removal invalidates dependent recovery grants in the transaction.

### IDENTITY-20

**Email-change mail has no terminal retention for expired or cancelled payloads.** The worker blanks body text after successful delivery or irreparably malformed input. Cancelled, reverted or past-window changes are excluded from the selection and their unsent metadata and link bodies are left behind. Repeated delivery failures back off without a distinct operator-visible terminal state before the window closes.

Evidence. [portal-rs/crates/identity/src/email_change_mail.rs:126](../../../portal-rs/crates/identity/src/email_change_mail.rs#L126) [L135](../../../portal-rs/crates/identity/src/email_change_mail.rs#L135) [L148](../../../portal-rs/crates/identity/src/email_change_mail.rs#L148) [L190](../../../portal-rs/crates/identity/src/email_change_mail.rs#L190) · [portal-rs/bin/oteryn-portal/src/worker.rs:711](../../../portal-rs/bin/oteryn-portal/src/worker.rs#L711) [L745](../../../portal-rs/bin/oteryn-portal/src/worker.rs#L745)

**Implementation.** Define retention for delivery metadata and old/new addresses, scrub undeliverable link bodies in bounded batches, and surface redacted failed and aged-out counts. Preserve live rollback links and the audit evidence the owner requires. Owners are `crates/identity/src/email_change_mail.rs`, `bin/oteryn-portal/src/worker.rs` and an additive migration if needed.

### IDENTITY-21

**PARTIAL.** Owner decision 2026-11-29 requires all account-held personal data in the export. The sudo-authorized ordinary download now streams explicit owner projections for the tables below in the same repeatable-read snapshot. It includes backup addresses, login/device history, support correspondence and attachments, and billing and wallet history. Credential material, private session state, internal support messages and other subjects' direct identifiers are excluded from these browser projections. The existing qualified Journal export remains opt-in and ownership-fenced.

Evidence. [Owner snapshot and cursor](../../crates/identity/src/export.rs) · [Table and field allowlists](../../crates/identity/src/export_records.rs) · [Browser success, CSRF/owner refusal, bad input and interruption on PostgreSQL](../../crates/identity/src/export_tests.rs)

#### Account data inventory for review

Inventory the migration definitions with `rg -ni 'account_id|email' portal-rs/migrations`. Cross-check the migrated PostgreSQL columns and foreign keys for indirect owners, account columns named `actor`, `payer`, `author`, `owner`, `buyer` or `seller`, and address columns named `recipient`. The inventory below lists the projected tables and the remaining classes discovered in that pass. Views are named only where the export queries them.

| Domain | Tables projected in the ordinary download |
| --- | --- |
| Identity and access | `account_backup_emails`, `account_badge_selections`, `account_consents`, `account_email_changes`, `account_email_tokens`, `account_mfa_tokens`, `account_mfa_totp`, `account_notification_prefs`, `account_passkeys`, `account_password_resets`, `account_privacy_events`, `account_recovery_codes`, `account_recovery_key_events`, `account_recovery_keys`, `account_roles`, `account_terminations`, `accounts`, `credential_security_events`, `device_sessions`, `game_login_tickets`, `identity_effective_suspensions`, `identity_security_revocations`, `journal_export_requests`, `native_admissions`, `native_login_challenges`, `native_play_generations`, `native_recoveries`, `native_recovery_handles`, `notifications`, `oauth_authorization_codes`, `oauth_security_events`, `oauth_token_families`, `passkey_ceremonies`, `security_events`, `web_known_devices`, `web_sessions` |
| Support and communications | `email_outbox`, `newsletter_campaign_recipients`, `operational_mail_recipients`, `player_mfa_reset_requests`, `player_notes`, `player_report_submission_limits`, `sanctions`, `support_enforcement_decisions`, `support_mfa_reset_evidence`, `support_sanction_export_revisions`, `tickets` |
| Community and player settings | `atlas_map_reports`, `atlas_private_markers`, `character_create_web_limits`, `character_profile_events`, `character_profiles`, `collection_battles`, `collection_decks`, `collection_pvp_entries`, `collection_pvp_owned_decks`, `collection_pvp_purchases`, `collection_pvp_set_grants`, `forum_mail_batches`, `forum_mutation_limits`, `forum_profiles`, `forum_read_markers`, `forum_subscriptions`, `hireling_commands`, `hireling_expeditions`, `hireling_weekly_limits`, `hirelings`, `league_predictions`, `loyalty_state`, `loyalty_stream_events`, `loyalty_stream_state`, `pass_challenge_progress`, `pass_claims`, `pass_events`, `pass_progress`, `pd_journal_goals`, `pd_journal_push_subscriptions`, `pd_journal_reminder_preferences`, `pd_party_posts`, `pd_party_reports`, `pd_places_preferences`, `pd_price_overrides`, `pd_progress_goals`, `pd_reminders`, `pd_report_deliveries`, `pd_report_notes`, `pd_report_preferences`, `pd_scoped_reminders`, `pd_weekly_notes`, `profile_b_authority`, `profile_b_changes`, `puzzles_answers`, `puzzles_streaks`, `referral_activity`, `referral_campaign_rewards`, `referral_links`, `referral_loyalty_credits`, `stats_g4_opt_ins`, `stats_watch_budgets`, `stats_watch_deliveries`, `stats_watches` |
| Payments, wallet and marketplace | `bazaar_coin_holds`, `bazaar_live_funding`, `bazaar_notification_outbox`, `character_placement_requests`, `character_placement_orders`, `character_service_orders`, `code_redemptions`, `coin_debt_settlements`, `coin_outstanding_debts`, `coin_purchase_hold_releases`, `coin_purchase_holds`, `commerce_refunds`, `invoices`, `payment_intents`, `premium_audit`, `premium_authority`, `premium_ledger`, `store_fulfilment_units`, `store_orders`, `store_purchase_requests`, `store_web_topups`, `wallet_accounts`, `wallet_adjustments`, `wallet_bazaar_reserve_sources`, `wallet_coin_wire_intents`, `wallet_credential_changes`, `wallet_entries`, `wallet_incoming_capacity`, `wallet_lifted_credential_events`, `wallet_maturity_receipts`, `wallet_outgoing_guards`, `wallet_purchase_lots`, `wallet_reservations` |
| Staff actions and Platform command metadata | `admin_control_approvals`, `admin_control_previews`, `admin_control_requests`, `admin_control_step_up_attempts`, `admin_sanction_review_grants`, `admin_sanction_review_targets`, `announcements`, `character_bootstrap_intents`, `character_commands`, `character_restore_queue`, `code_batches`, `editorial_revisions`, `events`, `hireling_command_intents`, `newsletter_campaign_tests`, `newsletter_campaigns`, `operational_mail_campaigns`, `privileged_role_grants`, `support_enforcement_commands`, `support_sanction_identities`, `support_sanction_revisions`, `wiki_reviews`, `world_operation_planning_grants`, `world_operation_plans` |
| Related rows, shared records and secondary roles | `account_email_change_mail`, `account_termination_events`, `audit_log`, `bazaar_authority_bid_requests`, `bazaar_authority_browser_requests`, `bazaar_authority_destinations`, `bazaar_authority_gold_bids`, `bazaar_authority_gold_sales`, `bazaar_bids`, `bazaar_character_intents`, `bazaar_history_dismissals`, `bazaar_history_preferences`, `bazaar_history_searches`, `bazaar_history_settled`, `bazaar_history_watches`, `bazaar_item_details`, `bazaar_item_requests`, `bazaar_item_sales`, `bazaar_listings`, `bazaar_offers`, `bazaar_promotions`, `bazaar_reports`, `bazaar_saved_searches`, `bazaar_settlements`, `bazaar_watches`, `coin_purchase_orders`, `coin_purchase_quotes`, `coin_purchase_reversals`, `commerce_operations`, `device_session_credentials`, `forum_posts`, `forum_threads`, `news_discussion_replies`, `oauth_tokens`, `payment_events`, `payment_provider_webhook_events`, `player_reports`, `referral_campaign_invitations`, `referral_email_attempts`, `referral_email_invitations`, `referral_email_refusals`, `referral_invitations`, `staff_character_cases`, `staff_invitations`, `store_operations`, `store_order_lines`, `store_receipts`, `stripe_checkouts`, `support_appeal_workflows`, `support_sanction_export_reasons`, `ticket_messages`, `ticket_screenshots`, `wallet_op_authorizations`, `wallet_operations`, `wallet_transfer_reversals`, `wallet_transfers` |

| Other inventory findings | Current access or remaining gap |
| --- | --- |
| `account_character_snapshots`, `account_characters`, `character_service_states`, `native_recovery_locators`, Game-owned character/authority snapshots and public feeds | Game conformance remains under IDENTITY-22. |
| `pd_g9_commands`, `pd_g9_records`, `pd_g9_streams`, `pd_drop_sessions`, `pd_game_logins`, `pd_hunt_access`, `pd_hunt_sessions`, `pd_item_heads`, `pd_ownership_baselines`, `pd_places_sessions`, `pd_progress_records`, `pd_progress_streams`, `pd_records`, `pd_streams`, `pd_t76_events`, `pd_t76_records`, `pd_t76_streams`, `pd_t78_records`, `pd_t78_streams` | Authority and replay stores contain opaque wire or mixed-subject payloads. The Journal path exports the qualified owner projections it serves. |
| `outbox`, `pd_journal_push_queue`, `pd_erasure_jobs`, `web_rate_limits` and source budget tables | Queue bodies and rate-limit hashes are operational data. Export covers owner-linked delivery state where projected in the mail and reminder tables. |
| `plat3_closure_*`, `admin_control_results`, `admin_control_stream_chunks`, `admin_sanction_reviews`, `support_enforcement_results`, `support_enforcement_lineage`, `audit_evidence_records` and `audit_evidence_seals` | Signed or sealed evidence, and mixed staff/subject payloads. The ordinary download has audit and command metadata. Full subject-only projections still need case-specific redaction. |
| `stripe_events`, `bazaar_reversal_waits`, `bazaar_closed_reversal_waits`, `bazaar_funding_reversals`, `bazaar_chargeback_allocations`, `wallet_bazaar_sale_allocations`, `wallet_lot_allocations`, `wallet_coin_wire_operations`, `bazaar_all_transfers`, `bazaar_current_transfers` | Provider IDs, ledger linkage and mixed-subject or signed operational details need domain projections. |

### IDENTITY-22

**Verified closure needs real Game conformance.** Request, cancellation, the worker and private proof exchange exist. Final disposition is gated on proof, and the documented browser E2E uses a fixture-backed producer. The plan explicitly marks Game implementation unverified. Real Game leases, kick, cancellation and domain disposition remain qualification gaps.

Evidence. [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:585](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L585) [L741](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L741) · [portal-rs/bin/oteryn-portal/src/account_closure.rs:28](../../../portal-rs/bin/oteryn-portal/src/account_closure.rs#L28) [L75](../../../portal-rs/bin/oteryn-portal/src/account_closure.rs#L75) · [portal-rs/crates/identity/src/termination/game_closure.rs:784](../../../portal-rs/crates/identity/src/termination/game_closure.rs#L784) · [portal-rs/crates/identity/src/termination/README.md:99](../../../portal-rs/crates/identity/src/termination/README.md#L99)

**Implementation.** Qualify the real Game producer against the pinned closure exchange, including a character-bearing account, active lease races, hold, reversible cancellation and verified finalization. Verify private TLS identity and recovery fence in the release environment before activating intake. Owners are `crates/identity/src/termination/`, `bin/oteryn-portal/src/account_closure.rs` and Game’s closure authority. The owner controls rollout and any unresolved legal disposition.

### IDENTITY-23

**PARTIAL.** Owner decision 2026-11-29 requires Platform personal data disposal 30 days after closure and five years of tax retention with minimized payment fields. The hourly worker picks verified, finalized, closed accounts after 720 hours. Account and termination locks, the completion marker and a transactionally linked audit event make the sweep retryable. Each successful disposal removes personal records such as device/IP history, address-change mail, credential metadata, support messages and attachments, invitations, and Platform preferences. Forum history keeps content-free placeholders to preserve other users' references. The existing Game closure proof and Journal authority erasure paths continue to own their respective records.

The tax sweep detaches terminal standalone billing from the original account, hashes provider references, and retains amounts, currencies, dates and outcomes until five calendar years from the last recorded billing activity. It then removes the associated intent, invoices and events as one transaction. Native checkout URLs and character fields are minimized where the retained checkout records support it.

Remaining. Sealed audit rows still include identifying fields. The evidence reader verifies the original rows against their seals, and amended or removed rows need support in that reader. Linked native, store, Stripe and refund histories retain replay keys and joins into the immutable wallet and Bazaar ledgers. Full disposal and expiry for those records requires a coordinated payment and evidence retention change. Free text and identifying fields in shared moderation evidence and signed authority exchanges have a corresponding outstanding disposal gap.

Evidence. [Worker registration](../../bin/oteryn-portal/src/worker.rs) · [Retryable sweep](../../crates/identity/src/termination/retention.rs) · [Disposal and tax SQL](../../migrations/20261130150000_retention.sql) · [PostgreSQL timing, refusal, rollback and retry cases](../../crates/identity/src/termination_tests.rs) · [Audit evidence verification](../../crates/admin/src/audit_evidence/store.rs#L136) · [Immutable wallet evidence](../../migrations/20261129140000_integration_coin_maturity_lots.sql#L20)

### IDENTITY-24

**Closure has no authenticated receipt or out-of-band progress notices.** The signed-in page shows scheduled, pending, cancelled and dependency-related states. Scheduling sends the browser to login, and finalization closes authentication and replaces the address. The finalization and cancel paths emit lifecycle records but no player receipt, deadline reminder or final-status mail. After redaction the account cannot re-enter its status page.

Evidence. [portal-rs/crates/identity/src/account_lifecycle_http.rs:659](../../../portal-rs/crates/identity/src/account_lifecycle_http.rs#L659) [L811](../../../portal-rs/crates/identity/src/account_lifecycle_http.rs#L811) [L849](../../../portal-rs/crates/identity/src/account_lifecycle_http.rs#L849) · [portal-rs/crates/identity/src/termination.rs:363](../../../portal-rs/crates/identity/src/termination.rs#L363) [L371](../../../portal-rs/crates/identity/src/termination.rs#L371) · [portal-rs/crates/notify/src/service.rs:96](../../../portal-rs/crates/notify/src/service.rs#L96)

**Implementation.** Decide lawful contact retention and a minimal receipt format. Enqueue lifecycle notices before address redaction, tie them to durable state changes, support opt-in reminders where appropriate and preserve a minimal receipt path after closure. Owners are `crates/identity/src/{termination,account_lifecycle_http}.rs`, `crates/notify/` and privacy operations.

### IDENTITY-25

**Login and reset limits lack a durable account-wide password-work budget.** The web login and reset prechecks use source-only and email-plus-source buckets. MFA challenge has an identity-only policy, but password login and reset completion do not have equivalent cross-source accounting. Normalization and per-account reset issuance cooldown are already present. Reset completion also performs expensive work before reading its token.

Evidence. [portal-rs/crates/web/src/ratelimit.rs:57](../../../portal-rs/crates/web/src/ratelimit.rs#L57) [L71](../../../portal-rs/crates/web/src/ratelimit.rs#L71) · [portal-rs/crates/identity/src/login_http.rs:184](../../../portal-rs/crates/identity/src/login_http.rs#L184) [L196](../../../portal-rs/crates/identity/src/login_http.rs#L196) · [portal-rs/crates/identity/src/mfa_http.rs:574](../../../portal-rs/crates/identity/src/mfa_http.rs#L574) [L590](../../../portal-rs/crates/identity/src/mfa_http.rs#L590) · [portal-rs/crates/identity/src/reset_http.rs:260](../../../portal-rs/crates/identity/src/reset_http.rs#L260) · [portal-rs/crates/identity/src/reset.rs:193](../../../portal-rs/crates/identity/src/reset.rs#L193)

**Implementation.** Decide progressive delay and lockout bounds that preserve recovery access, combine account-wide and source limits without exposing existence, and cap concurrent expensive verification at service boundaries. Test shared state across processes and concurrent requests using synthetic accounts. Owners are `crates/web/src/ratelimit.rs` and `crates/identity/src/{login,login_http,mfa_http,reset,reset_http}.rs`.

### IDENTITY-26

**MFA login never upgrades the password hash and repeats expensive verification.** The ordinary password path does an atomic hash upgrade. The MFA challenge path verifies the stored hash and issues the challenge against it without upgrading it. With the MFA router enabled, guests who do not complete the challenge branch can also repeat expensive password verification via the fallback, and successful password-only sessions reverify under the account lock.

Evidence. [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:732](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L732) · [portal-rs/crates/identity/src/login.rs:75](../../../portal-rs/crates/identity/src/login.rs#L75) [L90](../../../portal-rs/crates/identity/src/login.rs#L90) · [portal-rs/crates/identity/src/mfa.rs:122](../../../portal-rs/crates/identity/src/mfa.rs#L122) [L147](../../../portal-rs/crates/identity/src/mfa.rs#L147) [L469](../../../portal-rs/crates/identity/src/mfa.rs#L469) [L504](../../../portal-rs/crates/identity/src/mfa.rs#L504) · [portal-rs/crates/identity/src/mfa_http.rs:594](../../../portal-rs/crates/identity/src/mfa_http.rs#L594) [L637](../../../portal-rs/crates/identity/src/mfa_http.rs#L637) · [portal-rs/crates/identity/src/login_tests.rs:68](../../../portal-rs/crates/identity/src/login_tests.rs#L68)

**Implementation.** Use a shared password proof with optional policy-cost replacement, then lock and compare the verified hash and generation once before opening the matching MFA or password-only path. Bind MFA tokens to the committed hash, keep response parity and test both browser configurations with older hash parameters. Owners are `crates/identity/src/{login,mfa,mfa_http}.rs` and their tests.

### IDENTITY-27

**Email MFA mail transport has no positive browser test.** The existing browser spec refuses a no-CSRF email POST and exercises TOTP, remembered devices and backup-code completion. The domain test consumes an email code obtained directly from the service. No browser or HTTP test was found that reaches successful delivery and completes login using the delivered value. The reviewed E2E search was `rg -ni -e 'mfa.{0,30}email' -e 'email.{0,30}mfa' portal-rs/e2e -g '*.mjs'`.

Evidence. [portal-rs/e2e/security/auth-mfa.spec.mjs:23](../../../portal-rs/e2e/security/auth-mfa.spec.mjs#L23) [L42](../../../portal-rs/e2e/security/auth-mfa.spec.mjs#L42) [L78](../../../portal-rs/e2e/security/auth-mfa.spec.mjs#L78) · [portal-rs/crates/identity/src/mfa_tests.rs:193](../../../portal-rs/crates/identity/src/mfa_tests.rs#L193) · [portal-rs/crates/identity/src/mfa_http.rs:790](../../../portal-rs/crates/identity/src/mfa_http.rs#L790) [L811](../../../portal-rs/crates/identity/src/mfa_http.rs#L811) · [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:890](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L890)

**Implementation.** Use the disposable SMTP harness to exercise the localized challenge POST, receive the actual message and submit its code in the originating browser. Assert bad, expired, cross-challenge and replay refusal, SMTP failure/retry, and absence of a cookie until completion. Owners are `e2e/security/auth-mfa.spec.mjs`, `crates/identity/src/mfa_http_tests.rs` and the mail harness.

### IDENTITY-28

**Security mail readiness and delivery states are fragmented.** Staff already has a redacted outbox page and retries for supported kinds. Email-address-change delivery uses a separate table and the MFA fallback sends synchronously. They have no common mail-operations state. Registration readiness validates local configuration but tells nothing about delivery from the running worker, and an SMTP acceptance alone supplies no bounce or final delivery status.

Evidence. [portal-rs/crates/admin/src/mail_ops/mod.rs:23](../../../portal-rs/crates/admin/src/mail_ops/mod.rs#L23) [L49](../../../portal-rs/crates/admin/src/mail_ops/mod.rs#L49) [L63](../../../portal-rs/crates/admin/src/mail_ops/mod.rs#L63) · [portal-rs/bin/oteryn-portal/src/registration_delivery.rs:188](../../../portal-rs/bin/oteryn-portal/src/registration_delivery.rs#L188) [L206](../../../portal-rs/bin/oteryn-portal/src/registration_delivery.rs#L206) [L354](../../../portal-rs/bin/oteryn-portal/src/registration_delivery.rs#L354) · [portal-rs/crates/identity/src/email_change_mail.rs:126](../../../portal-rs/crates/identity/src/email_change_mail.rs#L126) · [portal-rs/crates/identity/src/mfa_http.rs:820](../../../portal-rs/crates/identity/src/mfa_http.rs#L820)

**Implementation.** Expose redacted lifecycle counters for account mail by type, include the separate email-change queue or move it behind the shared interface, and track worker health and aged jobs. If the mail provider supplies authenticated delivery events, use them to distinguish accepted, bounced and delayed states without exposing addresses or tokens. Owners are `crates/admin/src/mail_ops/`, `crates/notify/`, `crates/identity/src/email_change_mail.rs` and `bin/oteryn-portal/src/registration_delivery.rs`.

### IDENTITY-29

**Native device activation documentation omits the canonical environment selector.** The accepted activation text enumerates the legacy APP_ENV selector. Code and browser status also require canonical OTERYN_ENV to be testing or preprod. A deployment configured from the accepted activation list alone can still receive 503. The canonical production veto is intentional and has code-level coverage.

Evidence. [docs/contracts/OTERYN_V2_NATIVE_REMEMBERED_DEVICE_SESSION_CONTRACT.md:23](../../../docs/contracts/OTERYN_V2_NATIVE_REMEMBERED_DEVICE_SESSION_CONTRACT.md#L23) · [portal-rs/crates/gameauth/src/devices_http.rs:80](../../../portal-rs/crates/gameauth/src/devices_http.rs#L80) [L84](../../../portal-rs/crates/gameauth/src/devices_http.rs#L84) · [portal-rs/crates/core/src/lib.rs:160](../../../portal-rs/crates/core/src/lib.rs#L160) · [portal-rs/crates/identity/src/credentials_http.rs:588](../../../portal-rs/crates/identity/src/credentials_http.rs#L588) [L594](../../../portal-rs/crates/identity/src/credentials_http.rs#L594)

**Implementation.** Reconcile the operator checklist and accepted activation wording to document both selectors and the exact allowed spellings without relaxing the production veto. Keep the browser status consistent with that configuration. Owners are `docs/contracts/OTERYN_V2_NATIVE_REMEMBERED_DEVICE_SESSION_CONTRACT.md`, `portal-rs/docs/FLAG_BOUNDARY.md`, and the Game-auth configuration owners.

### IDENTITY-30

**Flag inventory omits real identity prerequisites and worker effects.** The inventory treats MFA enablement as a single switch even though composition also needs account login. Its MFA row implies outbox effects for the mail endpoint that sends directly. Export navigation and authorization need credential sudo, and journal export adds reservation and audit writes. The closure POST is 405 when intake is off, while the combined enabled profile mounts the mutation.

Evidence. [portal-rs/docs/FLAG_BOUNDARY.md:46](../../../portal-rs/docs/FLAG_BOUNDARY.md#L46) [L48](../../../portal-rs/docs/FLAG_BOUNDARY.md#L48) [L93](../../../portal-rs/docs/FLAG_BOUNDARY.md#L93) [L112](../../../portal-rs/docs/FLAG_BOUNDARY.md#L112) · [portal-rs/crates/identity/src/mfa_http.rs:51](../../../portal-rs/crates/identity/src/mfa_http.rs#L51) [L790](../../../portal-rs/crates/identity/src/mfa_http.rs#L790) · [portal-rs/crates/identity/src/navigation.rs:12](../../../portal-rs/crates/identity/src/navigation.rs#L12) [L16](../../../portal-rs/crates/identity/src/navigation.rs#L16) · [portal-rs/crates/identity/src/account_lifecycle_http.rs:167](../../../portal-rs/crates/identity/src/account_lifecycle_http.rs#L167) · [portal-rs/crates/identity/src/export.rs:137](../../../portal-rs/crates/identity/src/export.rs#L137) · [portal-rs/bin/oteryn-portal/src/worker.rs:745](../../../portal-rs/bin/oteryn-portal/src/worker.rs#L745)

**Implementation.** Record qualified-on and off behavior, dependent flags, and actual write sets. Verify route-ledger assertions for these combinations without changing feature defaults. Owners are `portal-rs/docs/FLAG_BOUNDARY.md` and the relevant identity and binary route-boundary tests.

### IDENTITY-31

**Purpose-specific security notices stop at basic credential events.** New-device and signed-in password-change messages exist. MFA and passkey management and recovery-key generation/revocation leave security records but do not provide purpose-specific alerts to the account’s verified mailbox. Players cannot see an unexpected factor change from outside the portal.

Evidence. [portal-rs/crates/notify/src/service.rs:97](../../../portal-rs/crates/notify/src/service.rs#L97) [L131](../../../portal-rs/crates/notify/src/service.rs#L131) [L153](../../../portal-rs/crates/notify/src/service.rs#L153) · [portal-rs/crates/identity/src/mfa.rs:371](../../../portal-rs/crates/identity/src/mfa.rs#L371) [L449](../../../portal-rs/crates/identity/src/mfa.rs#L449) [L889](../../../portal-rs/crates/identity/src/mfa.rs#L889) · [portal-rs/crates/identity/src/passkeys.rs:316](../../../portal-rs/crates/identity/src/passkeys.rs#L316) · [portal-rs/crates/identity/src/recovery_key.rs:184](../../../portal-rs/crates/identity/src/recovery_key.rs#L184) [L264](../../../portal-rs/crates/identity/src/recovery_key.rs#L264)

**Implementation.** Decide which events must notify the player, add localized non-secret messages and enqueue them in the owning transaction. Use a single event identity across retries and assert no notification after rollback. Owners are `crates/identity/src/{mfa,passkeys,recovery_key}.rs` and `crates/notify/{src,locales}/`.

### IDENTITY-32

**Security activity UI is limited to the latest web-session records.** The session page shows at most 50 recent session/security-event entries and a separate bounded Game publication list. Credential, factor and recovery events live in other histories and are not presented as a unified player-visible activity timeline. There is no paging or filter when the first page is insufficient.

Evidence. [portal-rs/crates/identity/src/sessions.rs:163](../../../portal-rs/crates/identity/src/sessions.rs#L163) [L168](../../../portal-rs/crates/identity/src/sessions.rs#L168) [L197](../../../portal-rs/crates/identity/src/sessions.rs#L197) [L221](../../../portal-rs/crates/identity/src/sessions.rs#L221) · [portal-rs/crates/identity/src/sessions_http.rs:104](../../../portal-rs/crates/identity/src/sessions_http.rs#L104) · [portal-rs/crates/identity/src/security_revocations.rs:190](../../../portal-rs/crates/identity/src/security_revocations.rs#L190) · [portal-rs/crates/identity/src/credentials.rs:126](../../../portal-rs/crates/identity/src/credentials.rs#L126)

**Implementation.** Agree the player-visible schema and retention, merge owner-only event projections with safe labels and time, and support paginated filters without exposing staff records, internal IDs or secret state. Owners are `crates/identity/src/{sessions,sessions_http,security_revocations}.rs` and the corresponding localized templates.

### IDENTITY-33

**Published legal changes have no existing-player acceptance flow.** Signup records immutable versions. The signed-in consent screen manages optional purposes, and login checks account and credential eligibility without a mandatory-edition acknowledgement step. Existing players have no way in the account area to review and accept a new required edition if policy calls for it.

Evidence. [portal-rs/crates/identity/src/register.rs:119](../../../portal-rs/crates/identity/src/register.rs#L119) [L127](../../../portal-rs/crates/identity/src/register.rs#L127) · [portal-rs/crates/identity/src/consents_http.rs:90](../../../portal-rs/crates/identity/src/consents_http.rs#L90) [L145](../../../portal-rs/crates/identity/src/consents_http.rs#L145) [L168](../../../portal-rs/crates/identity/src/consents_http.rs#L168) · [portal-rs/crates/identity/src/login.rs:90](../../../portal-rs/crates/identity/src/login.rs#L90) · [portal-rs/crates/web/src/lib.rs:327](../../../portal-rs/crates/web/src/lib.rs#L327)

**Implementation.** Have the owner define when existing players must acknowledge revised terms or receive a notice, and which recovery/privacy paths remain available. Add a localized flow that records the immutable version with proof and supports refusal, rollout, rollback and an already accepted version. Owners are `crates/identity/src/{consents,consents_http,login_http,mfa_http}.rs` and `crates/web/src/lib.rs`.

### IDENTITY-34

**Staff authentication has no phishing-resistant secondary proof option.** Staff already has MFA and two-person recovery. Staff elevation explicitly requires fresh TOTP and the existing passkey policy excludes mandatory-MFA accounts. A staff user who needs a hardware security key for privileged actions cannot enroll and use it through the existing staff surface.

Evidence. [portal-rs/crates/identity/src/mfa.rs:719](../../../portal-rs/crates/identity/src/mfa.rs#L719) · [portal-rs/crates/identity/src/passkeys.rs:327](../../../portal-rs/crates/identity/src/passkeys.rs#L327) · [portal-rs/crates/admin/src/rbac/staff.rs:375](../../../portal-rs/crates/admin/src/rbac/staff.rs#L375) · [portal-rs/crates/admin/src/players/mod.rs:685](../../../portal-rs/crates/admin/src/players/mod.rs#L685) [L750](../../../portal-rs/crates/admin/src/players/mod.rs#L750)

**Implementation.** Agree the privileged authentication and emergency recovery policy before adding origin-bound, user-verified WebAuthn step-up for staff. Reuse the current RBAC mutation checks and two-person reset evidence, and verify cross-host, stale and lost-factor scenarios. Owners are `crates/admin/src/rbac/`, `crates/identity/src/{mfa,passkeys}.rs` and the staff sign-in adapters.

### IDENTITY-35

**DONE.** The SQLx chain passed from an empty PostgreSQL 18.6 database on integration base `093f215b18e781deb160bc413dd69891746990c3`. The upgrade fixture from migration 20261130060000 with existing reversals also passed. [Clean install](../../crates/db/tests/migrations.rs#L191) · [Upgrade](../../crates/db/tests/migrations.rs#L200) · [MONEY-37](money.md#money-37-reversal-migrations-break-clean-install-and-upgrade)

### IDENTITY-36

**Signup character launch needs a joined browser-to-Game qualification.** The signup branch creates the account and queues its first character transactionally when character issuance is qualified. With those flags off, it accepts account-only registration. Account overview can link pending commands. The signup tests exercise command persistence and the browser signup tests exercise mailbox activation, but the suite has no identified real Game-backed proof of signup, command disposition, and visible first character as one journey.

Evidence. [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:338](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L338) [L765](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L765) · [portal-rs/crates/web/src/routes/register.rs:147](../../../portal-rs/crates/web/src/routes/register.rs#L147) [L253](../../../portal-rs/crates/web/src/routes/register.rs#L253) · [portal-rs/crates/web/src/routes/register_character.rs:151](../../../portal-rs/crates/web/src/routes/register_character.rs#L151) [L195](../../../portal-rs/crates/web/src/routes/register_character.rs#L195) · [portal-rs/crates/web/src/routes/register_character_tests.rs:1](../../../portal-rs/crates/web/src/routes/register_character_tests.rs#L1) · [portal-rs/templates/account/overview.html:61](../../../portal-rs/templates/account/overview.html#L61)

**Implementation.** Qualify the flag-on launch profile with a real approved Game producer and show the pending, committed and recoverable refusal states after verification and first login. Cover unsupported worlds and temporary command unavailability. Owners are `crates/web/src/routes/register*.rs`, `crates/characters/src/{create_web,overview}/`, `e2e/` and the Game create authority.

### IDENTITY-37

**Address-change requests do not share the worker’s mail-readiness check.** The server enables the request routes using the flag, origin and MFA setup. The worker separately requires SMTP configuration before registering the job. A server with valid Identity settings and no usable delivery worker can accept a new pending request and promise mail. Existing valid confirmation and rollback links need to survive intake problems.

Evidence. [portal-rs/crates/identity/src/email_change_http.rs:21](../../../portal-rs/crates/identity/src/email_change_http.rs#L21) [L39](../../../portal-rs/crates/identity/src/email_change_http.rs#L39) · [portal-rs/crates/identity/src/email_change.rs:317](../../../portal-rs/crates/identity/src/email_change.rs#L317) · [portal-rs/crates/identity/src/email_change_mail.rs:77](../../../portal-rs/crates/identity/src/email_change_mail.rs#L77) [L84](../../../portal-rs/crates/identity/src/email_change_mail.rs#L84) · [portal-rs/bin/oteryn-portal/src/worker.rs:745](../../../portal-rs/bin/oteryn-portal/src/worker.rs#L745)

**Implementation.** Share mail admission readiness for new requests and monitor scheduler health separately. Preserve existing confirmation and reversion paths and test missing SMTP configuration without consuming a recovery key or writing a pending request. Owners are `crates/identity/src/{email_change_http,email_change_mail}.rs` and `bin/oteryn-portal/src/worker.rs`.

### IDENTITY-38

**Player security step-up has no MFA assurance level.** The sudo flow confirms the password and uses a short expiry. Account export, closure and native-device revocation use that recent-password mechanism even on MFA-enrolled accounts. A trusted or unattended signed-in browser has no separate way to demand a fresh strong factor before these high-impact actions.

Evidence. [portal-rs/crates/identity/src/credentials_http.rs:395](../../../portal-rs/crates/identity/src/credentials_http.rs#L395) · [portal-rs/crates/identity/src/credentials.rs:146](../../../portal-rs/crates/identity/src/credentials.rs#L146) · [portal-rs/crates/identity/src/export.rs:456](../../../portal-rs/crates/identity/src/export.rs#L456) · [portal-rs/crates/identity/src/account_lifecycle_http.rs:811](../../../portal-rs/crates/identity/src/account_lifecycle_http.rs#L811) · [portal-rs/crates/identity/src/native_devices.rs:119](../../../portal-rs/crates/identity/src/native_devices.rs#L119)

**Implementation.** Choose assurance by action and retain proof method and time in the existing rotated session. Require a fresh enrolled factor when policy demands it, with a safe recovery route, and check the assurance again inside each mutation or download authorization. Owners are `crates/identity/src/{credentials,credentials_http,export,termination,native_devices}.rs`.

### IDENTITY-39

**Resolved.** The localized devices page shows signed-in browsers, remembered browsers and remembered game devices for the current account. Each enabled section links to its existing management page.

### IDENTITY-40

**Account overview reports native login status as permanently unavailable.** The player’s native-login shortcut targets a section that hardcodes the unavailable state. E2E asserts that placeholder. The separate admin readiness page and native-device configuration view exist, but the overview has no input that can represent the owner’s verified eligibility, configuration refusal or fresh Game evidence.

Evidence. [portal-rs/templates/account/overview.html:16](../../../portal-rs/templates/account/overview.html#L16) [L74](../../../portal-rs/templates/account/overview.html#L74) · [portal-rs/crates/characters/src/overview/mod.rs:469](../../../portal-rs/crates/characters/src/overview/mod.rs#L469) · [portal-rs/e2e/specs/gap-02.spec.mjs:14](../../../portal-rs/e2e/specs/gap-02.spec.mjs#L14) · [portal-rs/crates/admin/src/native_login.rs:75](../../../portal-rs/crates/admin/src/native_login.rs#L75)

**Implementation.** Wire a small player-safe status projection that distinguishes account-side eligibility from unavailable Game evidence, and link to concrete account actions. Test genuine status changes and unavailable/stale cases. Owners are `crates/characters/src/overview/`, `templates/account/overview.html`, and the Identity and Game-auth read adapters. Coordinate with Game if live Game readiness is included.

### IDENTITY-41

**Account overview omits several planned account-status notices.** The overview includes closure state and basic account facts. Its displayed facts and security shortcuts have no actionable pending email-change, new sanction or unread support-reply notice. The individual domains already retain relevant state. The post-signup verification inbox is a separate page.

Evidence. [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:297](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L297) · [portal-rs/crates/characters/src/overview/mod.rs:260](../../../portal-rs/crates/characters/src/overview/mod.rs#L260) [L284](../../../portal-rs/crates/characters/src/overview/mod.rs#L284) · [portal-rs/templates/account/overview.html:11](../../../portal-rs/templates/account/overview.html#L11) [L21](../../../portal-rs/templates/account/overview.html#L21) · [portal-rs/crates/identity/src/email_change.rs:317](../../../portal-rs/crates/identity/src/email_change.rs#L317)

**Implementation.** Compose owner-only, bounded status facts from Identity, Support and Moderation with links to resolution and explicit unknown handling. Keep details out of the dashboard when access is ambiguous, and test each notice, clearing and disabled feature behavior. Owners are `crates/characters/src/overview/`, `templates/account/overview.html`, and the email-change, Support and Moderation read paths.

### IDENTITY-42

**Return-to-game mail has no distinct optional consent.** News and other optional mail preferences are separate from required legal acceptance. The settings and mail taxonomy have no distinct return-to-game purpose. A search with `rg -ni -e winback -e 're.engagement' -e 'reactivation.(email

Evidence. [docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:326](../../../docs/architecture/OTERYN_PORTAL_RUST_PLAN.md#L326) · [portal-rs/crates/identity/src/notification_preferences.rs:21](../../../portal-rs/crates/identity/src/notification_preferences.rs#L21) [L68](../../../portal-rs/crates/identity/src/notification_preferences.rs#L68) · [portal-rs/crates/notify/src/service.rs:21](../../../portal-rs/crates/notify/src/service.rs#L21) · [portal-rs/crates/identity/src/consents_http.rs:90](../../../portal-rs/crates/identity/src/consents_http.rs#L90)

**Implementation.** mail)' -e powrotn portal-rs/{crates,bin,templates}` found no producer or preference.|Have the owner define the purpose and eligibility before enabling any campaign. Add a separate default-off purpose with localized consent, withdrawal and delivery-time recheck so existing newsletter choices do not authorize a new campaign. Owners are `crates/identity/src/{consents,notification_preferences,account_lifecycle_http}.rs`, `crates/notify/` and an additive migration if needed.

## Coverage cross-check

| Area | Existing implementation or test checked | Remaining evidence |
| --- | --- | --- |
| Signup and verification | Registration writes consent and verification atomically. Existing-address requests remain anonymous. Verification uses POST confirmation, resend and pending email correction. PostgreSQL coverage includes registration acceptance, duplicate/refused and bad inputs, plus correction, locale budgets and session handling. [registration.rs](../../crates/identity/tests/registration.rs) · [verify_budget_tests.rs](../../crates/web/src/routes/verify_budget_tests.rs) | IDENTITY-01–06, IDENTITY-36, IDENTITY-41 |
| Login, reset and recovery | Password-only login rehashes and rotates. Reset delivery encrypts its bearer. Backup-bound key replacement, recovery-driven email replacement and recovery-key-only MFA removal have implemented handlers and positive/refusal inputs. [login_http_tests.rs](../../crates/identity/src/login_http_tests.rs) · [reset_http_tests.rs](../../crates/identity/src/reset_http_tests.rs#L447) · [reset_delivery_tests.rs](../../crates/identity/src/reset_delivery_tests.rs#L4) · [recovery_key_tests.rs](../../crates/identity/src/recovery_key_tests.rs#L503) · [email_change_http_tests.rs](../../crates/identity/src/email_change_http_tests.rs#L212) · [mfa_http_tests.rs](../../crates/identity/src/mfa_http_tests.rs#L756) | IDENTITY-02, IDENTITY-09, IDENTITY-25 |
| MFA and passkeys | TOTP enrollment, single-use recovery codes, email fallback domain logic, remembered-device rotation and discoverable WebAuthn have explicit success/refusal/bad-input cases. Chromium virtual-authenticator E2E is present. [mfa_tests.rs](../../crates/identity/src/mfa_tests.rs#L193) · [auth-mfa.spec.mjs](../../e2e/security/auth-mfa.spec.mjs#L9) · [passkeys_tests.rs](../../crates/identity/src/passkeys_tests.rs#L154) · [auth-passkeys.spec.mjs](../../e2e/security/auth-passkeys.spec.mjs#L8) | IDENTITY-10–11, IDENTITY-13–14, IDENTITY-26, IDENTITY-34 |
| Sessions and Game-facing credentials | Web idle expiry, cookie rotation and scoped logout are implemented. Native family rotation and browser revocation have contract-vector, PostgreSQL and browser coverage. The Game revocation stream and the separate staff kick route exist. [session.rs](../../crates/web/src/session.rs#L48) · [session_tests.rs](../../crates/web/src/session_tests.rs) · [sessions_tests.rs](../../crates/identity/src/sessions_tests.rs#L20) · [devices_tests.rs](../../crates/gameauth/src/devices_tests.rs) · [security_revocations_tests.rs](../../crates/identity/src/security_revocations_tests.rs) | IDENTITY-07–08, IDENTITY-15–17, IDENTITY-28, IDENTITY-40 |
| Account settings, privacy and staff support | Privacy/language and consent saves are implemented. Notification preferences and signed one-click unsubscribe have browser tests. D14 backup swapping and old-address reversion exist. Staff account tools include evidence-backed two-person MFA reset. [privacy_web.rs](../../crates/identity/src/privacy_web.rs#L222) · [lifecycle.spec.mjs](../../e2e/specs/lifecycle.spec.mjs#L44) · [email_change.rs](../../crates/identity/src/email_change.rs#L497) · [players/mod.rs](../../crates/admin/src/players/mod.rs#L685) | IDENTITY-18, IDENTITY-20, IDENTITY-29–34, IDENTITY-37–38, IDENTITY-41–42 |
| GDPR export and closure | Owner/sudo checks, bounded streaming, optional Journal export, closure cancellation and verified Game finalization are implemented. PostgreSQL tests check owner/refusal, replay and lifecycle races. Closure triggers Journal erasure. [export_tests.rs](../../crates/identity/src/export_tests.rs#L38) · [termination_tests.rs](../../crates/identity/src/termination_tests.rs#L198) · [closure README](../../crates/identity/src/termination/README.md#L99) · [Journal erasure trigger](../../migrations/20261115110033_fix_l4c_lifecycle.sql#L16) | IDENTITY-21–23 |
| Rate limits and mail | Named durable browser buckets, trusted client-IP handling, actor/source budgets, SMTP TLS, encrypted reset delivery and mail operations were traced through real callers, including bad input and refusal cases. [ratelimit.rs](../../crates/web/src/ratelimit.rs#L57) · [ratelimit tests](../../crates/web/tests/ratelimit.rs) · [notify tests](../../crates/notify/tests/notifications.rs#L120) · [mail operations](../../crates/admin/src/mail_ops/mod.rs#L23) | IDENTITY-03–04, IDENTITY-11, IDENTITY-20, IDENTITY-24–27 |

## Validation boundary

PostgreSQL 18.6 was running with `PORTAL_TEST_DATABASE_URL` set to a disposable instance. The exact-base login success/refusal/bad-input regression failed during schema migration with SQLSTATE 42704. The result demonstrates fresh-schema failure before the product assertions. That failure applies to the suites which use the shared migrator. See [IDENTITY-35](#identity-35).

The contract comparison used the accepted Rust plan and the status recorded in each contract. The Account Identity architecture contract leaves implementation authorization separate. The Account Consents Client contract is proposed. Remembered-device service and the environment-limited U23 and Game revocation agreements are included. The superseded client wire proposal and deferred native production enablement supply context. Game runtime claims remain qualification items because Game source and deployments were outside the audit.
