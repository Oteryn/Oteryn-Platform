# Admin gap audit

| ID | Gap | Severity | Effort | Game or owner dependency | Evidence |
| --- | --- | --- | --- | --- | --- |
| [ADMIN-01](#admin-01) | Staff edge qualification is manual | blocker-for-launch | M | Game no. Owner approves production edge policy. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:122`<br>`portal-rs/crates/admin/src/web.rs:454` |
| [ADMIN-02](#admin-02) | Staff navigation omits mounted modules | important | M | Game no. Owner no. | `portal-rs/crates/admin/src/web.rs:907`<br>`portal-rs/crates/admin/src/web.rs:1127` |
| [ADMIN-03](#admin-03) | Console navigation ignores destination permissions | important | S | Game no. Owner no. | `portal-rs/templates/admin/roles.html:22`<br>`portal-rs/crates/admin/src/console/templates/read.html:3` |
| [ADMIN-04](#admin-04) | Account read readiness contains static labels | important | S | Game no for observability. Owner no. | `portal-rs/bin/oteryn-portal/src/main.rs:395`<br>`portal-rs/crates/admin/src/web.rs:704` |
| [ADMIN-05](#admin-05) | Native login readiness cannot record evidence | important | M | Game yes for end-to-end receipts. Owner approves rollout. | `portal-rs/crates/admin/src/native_login.rs:9`<br>`portal-rs/crates/admin/src/native_login.rs:62` |
| [ADMIN-06](#admin-06) | Feature flags have observation only | important | M | Game no. Owner decides which flags may change at runtime. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:244`<br>`portal-rs/crates/admin/src/system/mod.rs:32` |
| [ADMIN-07](#admin-07) | Protected role lifecycle lacks a safe edit workflow | important | M | Game no. Owner decides which changes and exceptions are permitted. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:232`<br>`portal-rs/crates/admin/src/rbac/storage.rs:9` |
| [ADMIN-08](#admin-08) | Operator grant does not apply protected-role approval policy (**DONE e7c1f303b08ef51f866cc1617cd5b5807d3d69be**) | blocker-for-launch | M | Game no. Owner decides whether local break-glass is an exception. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:246`<br>`portal-rs/bin/oteryn-portal/src/admin_cli.rs:20`<br>`portal-rs/crates/admin/src/rbac/staff.rs:128`<br>`portal-rs/crates/admin/src/web.rs:1202`<br>`portal-rs/crates/admin/src/rbac/staff_tests.rs:27` |
| [ADMIN-09](#admin-09) | Privileged role requests lack rejection and withdrawal | important | S | Game no. Owner no. | `portal-rs/crates/admin/src/rbac/privileged_grants.rs:20`<br>`portal-rs/crates/admin/src/rbac/privileged_grants.rs:89` |
| [ADMIN-10](#admin-10) | Scoped planners and sanction reviewers lack a provisioning path | important | M | Game no for Platform scopes. Owner decides how scopes are delegated. | `portal-rs/crates/admin/src/world_operations/http.rs:43`<br>`portal-rs/crates/admin/src/world_operations/store.rs:111` |
| [ADMIN-11](#admin-11) | Player character lookup cannot qualify in production | blocker-for-launch | M | Game yes for qualified LCFA source. Owner approves production enablement. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:239`<br>`portal-rs/crates/admin/src/players/projection.rs:31` |
| [ADMIN-12](#admin-12) | Ticket-scoped private journal read has no qualified policy or route | important | L | Game yes for qualified source. Owner resolves privacy and scope. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:504`<br>`portal-rs/crates/playerdata/src/dashboard/README.md:11` |
| [ADMIN-13](#admin-13) | Staff audit diff omits core action families | important | M | Game no. Owner no. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:676`<br>`portal-rs/crates/admin/src/console/audit.rs:288` |
| [ADMIN-14](#admin-14) | Audit investigations lack time-window search and joined navigation | important | M | Game yes for Game-side filtering/pagination if needed. Owner no for Platform search. | `portal-rs/crates/admin/src/console/audit.rs:45`<br>`portal-rs/crates/admin/src/console/audit.rs:345` |
| [ADMIN-15](#admin-15) | Game-control approvals and request-bound step-up cannot authorize | blocker-for-launch | L | Game yes for signed previews/receipts. Owner approves command rollout. | `portal-rs/crates/admin/src/control/controls_http.rs:53`<br>`portal-rs/crates/admin/src/control/controls_http.rs:330` |
| [ADMIN-16](#admin-16) | Staff-actions v1 defines operations without executable delivery | important | L | Game yes. Owner approves joint rollout. | `portal-rs/crates/admin/src/control/catalog.rs:11`<br>`portal-rs/crates/admin/src/control/catalog.rs:336` |
| [ADMIN-17](#admin-17) | GM live operations remain catalog or planning surfaces | important | L | Game yes. Owner chooses permitted operations; node management is deferred in the plan. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:46`<br>`docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:51` |
| [ADMIN-18](#admin-18) | Agent SPKI config and production transport are unqualified | important | L | Game yes for peer integration. Owner decides production trust policy. | `portal-rs/crates/admin/src/control/README.md:31`<br>`portal-rs/crates/admin/src/control/http.rs:180` |
| [ADMIN-19](#admin-19) | Agent health, streams and rollups have storage without consumers | important | M | Game yes for versioned data shape. Owner decides audience and retention. | `portal-rs/crates/admin/src/control/http.rs:599`<br>`portal-rs/crates/admin/src/control/http.rs:673` |
| [ADMIN-20](#admin-20) | Accepted analytics lacks end-to-end release qualification | important | L | Game yes. Owner approves source coverage and privacy/retention. | `docs/contracts/OTERYN_V2_ADMIN_ANALYTICS_CONTRACT_PROPOSAL.md:161`<br>`docs/contracts/OTERYN_V2_ADMIN_ANALYTICS_CONTRACT_PROPOSAL.md:176` |
| [ADMIN-21](#admin-21) | Admin-only analytics routes are composed onto the shared public router | important | M | Game no for router separation. Owner no. | `portal-rs/crates/admin/src/analytics/mod.rs:68`<br>`portal-rs/crates/admin/src/analytics/mod.rs:192` |
| [ADMIN-22](#admin-22) | IP bans have no policy and v2 command implementation | important | L | Game yes. Owner approved wire; rollout prerequisites still apply. | `docs/contracts/OTERYN_V2_IP_BAN_OWNERSHIP_AMENDMENT_2026-11-29.md:5`<br>`docs/contracts/OTERYN_V2_IP_BAN_OWNERSHIP_AMENDMENT_2026-11-29.md:24` |
| [ADMIN-23](#admin-23) | IP-ban trusted ingress and issuer checks are absent | important | L | Game yes for bootstrap and direct resume. Owner approved wire; rollout prerequisites still apply. | `docs/contracts/OTERYN_V2_IP_BAN_OWNERSHIP_AMENDMENT_2026-11-29.md:15`<br>`portal-rs/crates/gateway/src/lib.rs:195` |
| [ADMIN-24](#admin-24) | Typed MUTE/JAIL missing from player history and appeal entry | blocker-for-launch | M | Game no for Platform page. Game yes for receipt qualification. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:786`<br>`docs/contracts/OTERYN_V2_ENFORCEMENT_AND_ENTITLEMENT_WIRE_CONTRACT_PROPOSAL.md:332` |
| [ADMIN-25](#admin-25) | Generic account restriction is a record without defined effect | important | M | Game and owner decide restriction types and policy. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:786`<br>`portal-rs/crates/admin/src/support.rs:174` |
| [ADMIN-26](#admin-26) | Typed legacy sanction writers lack a staff caller | important | M | Game yes for any new Game effects. Owner selects supported operations. | `portal-rs/crates/support/src/sanctions/store.rs:337`<br>`portal-rs/crates/support/src/sanctions/store.rs:437` |
| [ADMIN-27](#admin-27) | Moderation behavior standing is absent | important | M | Game no for portal record. Owner defines scoring and disclosure. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:319`<br>`portal-rs/crates/support/src/appeals/player.rs:12` |
| [ADMIN-28](#admin-28) | Permanent sanction review lacks an ordinary refusal action | important | S | Game no. Owner no. | `portal-rs/crates/support/src/sanctions/store.rs:194`<br>`portal-rs/crates/support/src/sanctions/store.rs:275` |
| [ADMIN-29](#admin-29) | Disabling an active enforcement profile can drop the revoke handoff | important | M | Game yes for rollback qualification. Owner decides drain policy. | `portal-rs/crates/support/src/sanctions/store.rs:910`<br>`portal-rs/crates/support/src/sanctions/store.rs:942` |
| [ADMIN-30](#admin-30) | Generic report targets and dispositions are not linked to moderated objects | important | L | Game yes for in-client reporting/evidence. Owner approves handling and retention. | `portal-rs/crates/support/src/reports/web.rs:124`<br>`portal-rs/crates/support/src/reports.rs:83` |
| [ADMIN-31](#admin-31) | Ticket triage has no assignment, priority or search | important | M | Game no. Owner decides routing and SLA policy. | `portal-rs/crates/support/src/tickets/mod.rs:48`<br>`portal-rs/crates/support/src/tickets/staff.rs:223` |
| [ADMIN-32](#admin-32) | Ticket retention does not cover indefinitely active records | important | M | Game no. Owner sets retention/hold rules. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:319`<br>`portal-rs/crates/support/src/tickets/mod.rs:484` |
| [ADMIN-33](#admin-33) | Support help and bug reporting have incomplete contextual entry | important | S | Game no. Owner no. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:175`<br>`portal-rs/crates/content/src/pages.rs:263` |
| [ADMIN-34](#admin-34) | Players lack support case follow-up tools | nice-to-have | M | Game no. Owner sets messaging and satisfaction policy. | `portal-rs/crates/support/src/tickets/page.html:7`<br>`portal-rs/crates/support/src/tickets/web.rs:111` |
| [ADMIN-35](#admin-35) | Cross-case staff player history is fragmentary | important | M | Game yes if adding Game context. Owner decides data visibility. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:239`<br>`portal-rs/crates/admin/src/players/mod.rs:308` |
| [ADMIN-36](#admin-36) | Catalog activation lacks a second approver and staff review | blocker-for-launch | M | Game no for workflow. Owner no; plan specifies independent approval. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:246`<br>`portal-rs/bin/oteryn-portal/src/catalog_cli.rs:41` |
| [ADMIN-37](#admin-37) | Commerce still has only sandbox checkout and refund adapters | blocker-for-launch | L | Game no for provider integration. Owner selects provider under D3. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:908`<br>`portal-rs/crates/admin/src/commerce/configured.rs:88` |
| [ADMIN-38](#admin-38) | Payment reconciliation records a review without resolving divergence | important | L | Game no. Owner defines supported recovery and settlement actions. | `portal-rs/crates/admin/src/commerce/effects.rs:464`<br>`portal-rs/crates/admin/src/commerce/qualification.rs:26` |
| [ADMIN-39](#admin-39) | Refund support ends at full refunds of uncredited payments | important | L | Game no for wallet refunds. Owner decides dispute and partial-refund policy. | `portal-rs/crates/admin/src/commerce/mod.rs:55`<br>`portal-rs/crates/admin/src/commerce/effects.rs:427` |
| [ADMIN-40](#admin-40) | Balance adjustment threshold has no configured policy | important | S | Game no. Owner sets threshold and whether small changes need approval. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:246`<br>`portal-rs/crates/admin/src/commerce/mod.rs:70` |
| [ADMIN-41](#admin-41) | Finance UI lacks provider-readiness gating and case search | important | M | Game no. Owner no for UI. | `portal-rs/crates/admin/src/commerce/http.rs:101`<br>`portal-rs/crates/admin/src/commerce/http.rs:316` |
| [ADMIN-42](#admin-42) | Operator CLI discovery and staff access lifecycle are incomplete | important | M | Game no. Owner chooses break-glass interfaces. | `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:22`<br>`portal-rs/bin/oteryn-portal/src/main.rs:73` |
| [ADMIN-43](#admin-43) | Configured role CLI lacks actor-to-result executable tests | important | S | Game no. Owner no. | `portal-rs/bin/oteryn-portal/src/admin_cli.rs:20`<br>`portal-rs/bin/oteryn-portal/src/admin_cli.rs:74` |
| [ADMIN-44](#admin-44) | Control and scoped review tests bypass configured entry points | important | M | Game yes for real agent test. Owner no. | `portal-rs/crates/admin/src/control/integration_tests.rs:92`<br>`portal-rs/crates/admin/src/control/integration_tests.rs:235` |
| [ADMIN-45](#admin-45) | Flag boundary documentation lags mounted support and console routes | important | S | Game no. Owner no. | `portal-rs/docs/FLAG_BOUNDARY.md:61`<br>`portal-rs/docs/FLAG_BOUNDARY.md:64` |
| [ADMIN-46](#admin-46) | Character sanction form has no configured command handler | blocker-for-launch | M | Game yes for execution proof. Owner no for wiring. | `portal-rs/docs/FLAG_BOUNDARY.md:143`<br>`portal-rs/crates/admin/src/support_web.rs:618` |
| [ADMIN-47](#admin-47) | Game sanction issuer and staff receipt view retain default adapters | blocker-for-launch | M | Game yes for mTLS execution/receipt qualification. Owner no for wiring. | `portal-rs/crates/admin/src/support.rs:378`<br>`portal-rs/crates/admin/src/support.rs:409` |
| [ADMIN-48](#admin-48) | Ratified hello silently accepts unknown versions on phase-two names | important | S | Game no for Platform fix. Owner no. | `docs/contracts/ADMIN_CONTROL_AGENT_WIRE_RATIFICATION.md:20`<br>`portal-rs/crates/admin/src/control/http.rs:330` |
| [ADMIN-49](#admin-49) | Historical · Fresh PostgreSQL migration fails before admin/support cases initialize | blocker-for-launch | M | Game no. Owner or integration maintainer must authorize migration remediation. | [portal-rs/migrations/20261130060000_wallet_reversal_recovery_constraint.sql:8](https://github.com/Oteryn/Oteryn-Platform/blob/c55771ec0968cb8965cdd9b7716745838993a65f/portal-rs/migrations/20261130060000_wallet_reversal_recovery_constraint.sql#L8)<br>[portal-rs/migrations/20261130070000_bazaar_reversal_routing.sql:25](https://github.com/Oteryn/Oteryn-Platform/blob/c55771ec0968cb8965cdd9b7716745838993a65f/portal-rs/migrations/20261130070000_bazaar_reversal_routing.sql#L25)  · [Current folded migration](../../migrations/20261129190000_integration_wallet_maturity_fixes.sql#L9) |
| [ADMIN-50](#admin-50) | Staff appeal inbox excludes typed enforcement cases | important | M | Game no for queue. Owner no. | `portal-rs/crates/admin/src/support_web.rs:354`<br>`portal-rs/crates/admin/src/support_web.rs:364` |
| [ADMIN-51](#admin-51) | Staff cannot work a live enforcement exception queue | important | M | Game yes for peer reconciliation. Owner no for Platform display. | `portal-rs/bin/oteryn-portal/src/worker.rs:62`<br>`portal-rs/bin/oteryn-portal/src/worker.rs:222` |
| [ADMIN-52](#admin-52) | Staff wallet corrections lack source-bound maturity rules | important | M | Game no. Owner defines discretionary credit and recovery classification. | `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:16`<br>`portal-rs/crates/admin/src/commerce/mod.rs:87` |
| [ADMIN-53](#admin-53) | Rollout runbook still describes v2 coin wire as unimplemented | important | S | Game no to update the runbook. Game yes for activation proof. Owner approves activation. | `portal-rs/docs/ops/COIN_MATURITY_ROLLOUT.md:71`<br>`portal-rs/crates/wallet/src/ledger.rs:2622` |
| [ADMIN-54](#admin-54) | Finance operations lack provider dispute lifecycle evidence | important | L | Game no for provider facts. Owner selects provider and policy. | `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:72`<br>`portal-rs/crates/admin/src/commerce/qualification.rs:70` |

## Scope and evidence

Audited Platform base `c55771ec0968cb8965cdd9b7716745838993a65f` (integration-17). Governing sources include the Rust portal README, the accepted architecture (§§3.4, 5.4–5.5, 5.8, 6–8 and §10), accepted or ratified contract sections, and the portal flag inventory. Reviewed route composition, feature predicates, production adapters, authorization and persistence, staff and player callers, and relevant tests. Citations refer to the base and paths are repository-relative.

Blockers affect initial installation or a launch capability named in the plan. Game-dependent findings have the same priority only if their affected capability is in the launch scope. S is a contained change, M is a workflow or cross-module change, and L needs broader contract or authority integration. Dependency cells state where Game evidence or an owner decision is required.

Expected product additions include role lifecycle and approval disposition, searchable staff queues, ticket follow-up and case history, finance exception review and operator offboarding. These are scoped product gaps even where the plan does not mandate every interaction. Catalogued Game operations and explicitly deferred functions are described with their decision boundary.

Verified implemented paths include first-admin bootstrap, staff invitations, ordinary role edits and protected browser grants, append-only audit with the scoped analytics retention exception, sealed daily audit evidence, player session/revoke/reset tools, ticket limits and screenshots, local suspension admission/refusal and appeals, the v1 enforcement journal and restore participant, and the existing commerce ledger, approval and dead-refund commands. See findings for remaining limitations and tests at the actual entry points.

## Details

<a id="admin-01"></a>
### ADMIN-01 · Staff edge qualification is manual

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:122`, `portal-rs/crates/admin/src/web.rs:454`, `deploy/oracle/staging-deploy.py:362`, `deploy/oracle/README.md:589`, `deploy/oracle/README.md:607`.

The plan requires the separate staff host, Cloudflare Access and MFA. The panel checks the configured Host and portal staff session/MFA. Staging checks that the admin origin differs from the public origin and documents external Access setup. The release evidence in the tree does not establish that private staff routes require Access on the intended edge and cannot be reached around it.

Own deploy/oracle/, portal-rs/crates/admin/src/web.rs and portal-rs/e2e/. Qualify the admin hostname and protected origin path, verify rejection on the player hostname and at the origin boundary, and exercise successful staff login and rejection without Access, portal MFA or a valid session. Use the trusted ingress boundary for any edge assertion.

<a id="admin-02"></a>
### ADMIN-02 · Staff navigation omits mounted modules

**Evidence.** `portal-rs/crates/admin/src/web.rs:907`, `portal-rs/crates/admin/src/web.rs:1127`, `portal-rs/templates/admin/roles.html:4`, `portal-rs/crates/admin/src/analytics/web.rs:114`, `portal-rs/crates/admin/src/bazaar.rs:174`, `portal-rs/crates/wiki/src/web.rs:93`, `portal-rs/bin/oteryn-portal/src/main.rs:503`, `portal-rs/crates/content/src/media.rs:154`.

The staff landing links do not lead to the Game analytics or Bazaar moderation pages, or the wiki and media roots. Some modules have secondary links, such as the media picker in news, but their authorized specialists lack a landing-page entry. The console hub and the landing also expose different subsets of staff routes.

Own portal-rs/crates/admin/src/web.rs, portal-rs/templates/admin/roles.html and the module navigation adapters. Register each route from the same feature predicate and permissions as its router and test direct access and navigation together under minimal roles in both locales.

<a id="admin-03"></a>
### ADMIN-03 · Console navigation ignores destination permissions

**Evidence.** `portal-rs/templates/admin/roles.html:22`, `portal-rs/crates/admin/src/console/templates/read.html:3`, `portal-rs/crates/admin/src/console/templates/audit.html:15`, `portal-rs/crates/admin/src/console/access.rs:471`.

An auditor or Game player investigator can enter with the relevant read grant. The console templates still offer Access and Approvals, both of which require ManageRoles on the destination. Server-side permission enforcement refuses these users after they follow the links.

Own portal-rs/crates/admin/src/console/ and its navigation-facing tests. Compute visible destinations from current grants and configured capabilities, hide unavailable links, and test the audit-only, dossier-only and manager flows using the normal entry points.

<a id="admin-04"></a>
### ADMIN-04 · Account read readiness contains static labels

**Evidence.** `portal-rs/bin/oteryn-portal/src/main.rs:395`, `portal-rs/crates/admin/src/web.rs:704`, `portal-rs/templates/admin/roles.html:36`, `portal-rs/crates/admin/src/web_tests.rs:249`.

The account-read tile receives actual OAuth registration state, but the journal and coin sections always print fixed pending/off strings. The production page assembly supplies no journal or coin readiness and the current test expects the fixed copy.

Own portal-rs/crates/admin/src/web.rs, portal-rs/bin/oteryn-portal/src/main.rs and portal-rs/templates/admin/roles.html. Source each status from the real dashboard/feed gate and qualified source availability, distinguish configuration from operational readiness, and test enabled, unavailable and disabled configurations.

<a id="admin-05"></a>
### ADMIN-05 · Native login readiness cannot record evidence

**Evidence.** `portal-rs/crates/admin/src/native_login.rs:9`, `portal-rs/crates/admin/src/native_login.rs:62`, `portal-rs/crates/admin/src/native_login.rs:73`, `portal-rs/crates/admin/src/native_login.rs:98`.

The route displays an N4P-5 static decision/evidence checklist with three live environment switches. It has no source of qualification outcomes, receipt freshness or per-scope state. Its test covers rendering and intentionally keeps the checklist blocked when the local switches are on.

Own portal-rs/crates/admin/src/native_login.rs, portal-rs/crates/admin/src/native_login/ and portal-rs/bin/oteryn-portal/src/game_login.rs. Read a bounded, auditable qualification snapshot with the selected release and scope, keep producer facts and approvals distinct, and surface expiry and missing evidence without exposing custody or credentials.

<a id="admin-06"></a>
### ADMIN-06 · Feature flags have observation only

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:244`, `portal-rs/crates/admin/src/system/mod.rs:32`, `portal-rs/crates/admin/src/system/mod.rs:108`.

The System page reads a registry against process variables and displays configuration presence. Its two GET routes implement observation. There is no staff-controlled proposal, scheduled rollout, change history or emergency flag change workflow.

Own portal-rs/crates/admin/src/system/, portal-rs/templates/admin/ and the config paths of a small approved flag set. Keep startup/contract safety gates under deployment control and use audited, reversible runtime overrides only where the owner authorizes them, with permission and invalid-transition coverage.

<a id="admin-07"></a>
### ADMIN-07 · Protected role lifecycle lacks a safe edit workflow

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:232`, `portal-rs/crates/admin/src/rbac/storage.rs:9`, `portal-rs/crates/admin/src/rbac/storage.rs:114`, `portal-rs/crates/admin/src/rbac/storage.rs:289`, `portal-rs/templates/admin/roles.html:49`.

Creation, ordinary permission edits and role assignment work. The form offers a replacement permission text area for the listed roles while storage refuses all protected-role edits. There is no approved workflow for changing those roles and no archive, holder inventory or current per-role permission editor in that panel.

Own portal-rs/crates/admin/src/rbac/, portal-rs/crates/admin/src/web.rs, portal-rs/templates/admin/roles.html and additive migrations. Display current effective permissions and holders, separate editable roles from protected roles, and let the owner specify protected change reviews and custom-role retirement without losing the last eligible administrator.

<a id="admin-08"></a>
### ADMIN-08 · Operator grant does not apply protected-role approval policy

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:246`, `portal-rs/bin/oteryn-portal/src/admin_cli.rs:20`, `portal-rs/crates/admin/src/rbac/staff.rs:100`, `portal-rs/crates/admin/src/rbac/staff.rs:122`, `portal-rs/crates/admin/src/rbac/storage.rs:125`, `portal-rs/crates/admin/src/rbac/staff_tests.rs:27`.

The local grant command can select any role key, including a protected role. Its authority is the operator process. The transaction records an operator audit with no account actor and grants membership directly. It has no first-admin closure check or second approval. The ordinary role panel refuses the same direct protected grant. This is a policy gap in a privileged operator path, separate from the existing first-admin bootstrap.

Own portal-rs/bin/oteryn-portal/src/admin_cli.rs and portal-rs/crates/admin/src/rbac/staff.rs. Route protected changes through independent approval or a separately documented, tightly scoped break-glass policy with accountable execution. Preserve ordinary CLI idempotency and audit, and test the executable against real PostgreSQL with protected, ineligible and malformed inputs.

<a id="admin-09"></a>
### ADMIN-09 · Privileged role requests lack rejection and withdrawal

**Evidence.** `portal-rs/crates/admin/src/rbac/privileged_grants.rs:20`, `portal-rs/crates/admin/src/rbac/privileged_grants.rs:89`, `portal-rs/crates/admin/src/rbac/privileged_grants.rs:124`, `portal-rs/templates/admin/roles.html:53`.

The request page lists unexpired grants and offers approval. The store inserts and approves them, expiring equivalent pending rows after approval. Staff cannot reject or retract a mistaken request or retrieve a terminal decision from this view.

Own portal-rs/crates/admin/src/rbac/privileged_grants.rs, portal-rs/crates/admin/src/web.rs and portal-rs/templates/admin/roles.html. Add versioned reject/withdraw decisions with reasons, actor eligibility, durable terminal history and concurrency tests against approval and expiry.

<a id="admin-10"></a>
### ADMIN-10 · Scoped planners and sanction reviewers lack a provisioning path

**Evidence.** `portal-rs/crates/admin/src/world_operations/http.rs:43`, `portal-rs/crates/admin/src/world_operations/store.rs:111`, `portal-rs/crates/admin/src/console/sanctions.rs:297`, `portal-rs/migrations/20261125100030_gap_51_world_operations.sql:2`, `portal-rs/migrations/20261125100009_gap-12_sanction_reviews.sql:10`.

World planning and sanction review both consult explicit scope tables in addition to RBAC. The migrations define the tables and the runtime paths read them, but no shipped grant/revoke route or operator writer populates these scopes. Confirmed via rg -n 'world_operation_planning_grants|admin_sanction_review_grants' portal-rs -g '*.rs' -g '*.sql' and the corresponding handlers and CLI dispatch.

Own portal-rs/crates/admin/src/world_operations/, portal-rs/crates/admin/src/console/sanctions.rs and portal-rs/bin/oteryn-portal/src/admin_cli.rs. Provide bounded grant/revoke and readback under independent scope-management authority with auditable time limits, rechecking the grants at decisions. Test scope creation, refusal, expiry and bad targets without test-only inserts.

<a id="admin-11"></a>
### ADMIN-11 · Player character lookup cannot qualify in production

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:239`, `portal-rs/crates/admin/src/players/projection.rs:31`, `portal-rs/crates/admin/src/players/projection.rs:59`, `portal-rs/crates/admin/src/players/projection.rs:75`, `portal-rs/crates/admin/src/players/README.md:43`.

The configured adapter maps everything outside testing/preprod, including production, to Local. The LCFA search and character details therefore remain unavailable in production with the staff character flag enabled. Account search by email or UUID still works.

Own portal-rs/crates/admin/src/players/projection.rs, the LCFA config/authority adapters and portal-rs/bin/oteryn-portal/src/game_login.rs. Qualify the production owner projection and propagate the actual environment under the existing default-off safety policy. Prove fresh ownership, stale/wrong authority refusal and malformed inputs.

<a id="admin-12"></a>
### ADMIN-12 · Ticket-scoped private journal read has no qualified policy or route

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:504`, `portal-rs/crates/playerdata/src/dashboard/README.md:11`, `portal-rs/crates/admin/src/character_cases/web.rs:235`, `docs/contracts/OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md:262`.

The plan calls for audited, permissioned staff access in a support case. The private dashboard is owner-only and character-case intake checks a ticket without providing journal access. Absent search rg -n 'playerdata\.read|staff.*journal|journal.*ticket' portal-rs/crates portal-rs/templates. The accepted journal export rule excludes staff export.

Own portal-rs/crates/playerdata/, portal-rs/crates/admin/src/character_cases/ and portal-rs/crates/admin/src/rbac/. Resolve whether a minimal support view is permitted by the current privacy decision, then qualify a ticket/owner-bound read with separate permission, current provenance, expiry, safe field projection and a pre-release audit. Preserve the owner-only export boundary.

<a id="admin-13"></a>
### ADMIN-13 · Staff audit diff omits core action families

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:676`, `portal-rs/crates/admin/src/console/audit.rs:288`, `portal-rs/crates/admin/src/console/audit.rs:310`, `portal-rs/crates/support/src/tickets/mod.rs:364`, `portal-rs/crates/support/src/sanctions/store.rs:826`, `portal-rs/crates/admin/src/commerce/mod.rs:358`.

The console stores and pages audit event headers, but its typed field allowlist renders an empty before/after for ticket, sanction, appeal and commerce actions, among others. The ticket and sanction writers already record bounded versions and states. The separate sealed evidence export has a different purpose and does not fill the case-view gap.

Own portal-rs/crates/admin/src/console/audit.rs, its tests, and affected audit writers. Enumerate typed, bounded diffs for in-scope actions, including outcome and changes in authority, and exercise audit display against actual domain writes with redaction, refusal and malformed-data assertions.

<a id="admin-14"></a>
### ADMIN-14 · Audit investigations lack time-window search and joined navigation

**Evidence.** `portal-rs/crates/admin/src/console/audit.rs:45`, `portal-rs/crates/admin/src/console/audit.rs:345`, `portal-rs/crates/admin/src/console/audit.rs:367`, `portal-rs/crates/admin/src/audit_evidence/store.rs:217`.

The Platform audit can filter by actor, request, operation or target and seek backward. There is no explicit time window, and Game ledger rows are independently capped and post-filtered in the view, without a cross-source next result or row-to-row case navigation. The daily sealed evidence export already works.

Own portal-rs/crates/admin/src/console/audit.rs and its template, and reuse the evidence export for governed case handoffs. Add bounded date filters and correlation links; use the accepted Game query parameters for qualified search and preserve per-source permission and completeness labels.

<a id="admin-15"></a>
### ADMIN-15 · Game-control approvals and request-bound step-up cannot authorize

**Evidence.** `portal-rs/crates/admin/src/control/controls_http.rs:53`, `portal-rs/crates/admin/src/control/controls_http.rs:330`, `portal-rs/crates/admin/src/control/integration.rs:34`, `portal-rs/crates/admin/src/console/approvals.rs:22`, `portal-rs/bin/oteryn-portal/src/main.rs:384`.

The configured controls routes use real MFA, but both operation authorization and approver validation return Unavailable unconditionally. Request-bound proof and approval are implemented as services and tested with injected authority. The console displays a pending preview as text and provides no usable review link or submission flow.

Own portal-rs/crates/admin/src/control/controls_http.rs, portal-rs/crates/admin/src/control/integration.rs and portal-rs/crates/admin/src/console/approvals.rs. Resolve immutable operation and live scope from trusted storage, wire request/preview-bound step-up for both actors, link queue to review and return to the original request. Prove configured signed preview to approved execution, refusal and malformed input with real session MFA and PostgreSQL.

<a id="admin-16"></a>
### ADMIN-16 · Staff-actions v1 defines operations without executable delivery

**Evidence.** `portal-rs/crates/admin/src/control/catalog.rs:11`, `portal-rs/crates/admin/src/control/catalog.rs:336`, `portal-rs/crates/admin/src/control/catalog.rs:348`, `portal-rs/crates/admin/src/control/http.rs:450`, `portal-rs/crates/admin/src/control/result_schema.rs:18`, `portal-rs/crates/admin/src/control/result_schema.rs:94`, `portal-rs/crates/admin/src/control/README.md:94`.

Warning, notation, namelock, ban and unban have closed params and policy metadata. The only allowlist caller outside its definition is the catalog test, checked with rg -n 'with_staff_allowlist' portal-rs. Trusted hello type resolution exists, but channel claims only read queries and receipt validation only accepts qualified reads. The fixture signatures and preview digests are structural placeholders.

Own portal-rs/crates/admin/src/control/catalog.rs, portal-rs/crates/admin/src/control/http.rs, portal-rs/crates/admin/src/control/result_schema.rs and the support sanction authority. Add explicit deployment allowlists and Game capability proofs, canonical issuance and result union, replay and restore fences, and executed Game-signed qualification cases for all five operations.

<a id="admin-17"></a>
### ADMIN-17 · GM live operations remain catalog or planning surfaces

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:46`, `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:51`, `portal-rs/crates/admin/src/control/catalog.rs:220`, `portal-rs/crates/admin/src/control/http.rs:450`, `portal-rs/crates/admin/src/world_operations/store.rs:148`, `portal-rs/crates/admin/src/world_operations/store.rs:233`, `portal-rs/crates/admin/src/console/remediation.rs:27`, `docs/contracts/PANEL_PROPOSED_GAME_OPERATIONS.md:1`.

World announcements/MOTD and other live operations have catalog definitions; read delivery excludes their commands. World operations stores proposals and approvals without dispatch. Rescue, session disconnect, outfit correction, compensation and confiscation have qualification prose. These are different from the implemented Platform security kick and character case tracking.

Own portal-rs/crates/admin/src/world_operations/, portal-rs/crates/admin/src/console/remediation.rs and portal-rs/crates/admin/src/control/. Qualify each permitted Game executor and join the case or scheduled plan, authorized preview, command and result by stable identity. Carry cancellation, stale-revision and wrong-world refusal through the actor flow.

<a id="admin-18"></a>
### ADMIN-18 · Agent SPKI config and production transport are unqualified

**Evidence.** `portal-rs/crates/admin/src/control/README.md:31`, `portal-rs/crates/admin/src/control/http.rs:180`, `portal-rs/bin/oteryn-portal/src/internal_tls.rs:263`, `portal-rs/bin/oteryn-portal/src/game_routes.rs:650`.

Startup identity schema accepts SAN or SPKI. The current TLS agent adapter only qualifies DNS SAN; the documented SPKI mode cannot authenticate on the actual listener. The README also leaves production ingress qualification open. A router fixture with a VerifiedClient does not qualify the listener.

Own portal-rs/bin/oteryn-portal/src/internal_tls.rs, portal-rs/bin/oteryn-portal/src/game_routes.rs and portal-rs/crates/admin/src/control/http.rs. Either support verified SPKI at TLS ingress under the same single-purpose registry or reject that setting at startup until approved. Qualify scoped SAN/SPKI, overlap, wrong peer and unchanged ratified bodies through TLS before production activation.

<a id="admin-19"></a>
### ADMIN-19 · Agent health, streams and rollups have storage without consumers

**Evidence.** `portal-rs/crates/admin/src/control/http.rs:599`, `portal-rs/crates/admin/src/control/http.rs:673`, `portal-rs/crates/admin/src/control/http.rs:680`, `portal-rs/crates/admin/src/control/README.md:88`, `portal-rs/crates/admin/src/console/stored.rs:601`, `docs/contracts/OTERYN_V2_ADMIN_ANALYTICS_CONTRACT_PROPOSAL.md:149`.

The agent routes store chunks, optional health and opaque rollups. Production references to admin_control_stream_chunks, admin_control_health and analytics_cache are the writes plus schema definitions, confirmed by rg -n 'admin_control_stream_chunks|admin_control_health|analytics_cache' portal-rs. The console consumes verified requests/results and agent metadata, and the typed analytics feed is independent. No authorized presentation, retrieval or per-record retention path exists for these raw stores.

Own portal-rs/crates/admin/src/control/, portal-rs/crates/admin/src/console/ and additive migrations. Either disable unused payload admission or implement typed verified consumers tied to operation, agent, epoch and bounds, with explicit retention and safe fields. Qualify successful capture-to-display, stale owner refusal and invalid payload with actual peers.

<a id="admin-20"></a>
### ADMIN-20 · Accepted analytics lacks end-to-end release qualification

**Evidence.** `docs/contracts/OTERYN_V2_ADMIN_ANALYTICS_CONTRACT_PROPOSAL.md:161`, `docs/contracts/OTERYN_V2_ADMIN_ANALYTICS_CONTRACT_PROPOSAL.md:176`, `portal-rs/crates/admin/src/analytics/mod.rs:192`, `portal-rs/crates/admin/src/analytics/tests.rs:379`, `portal-rs/crates/admin/src/analytics/tests.rs:553`, `portal-rs/crates/admin/src/analytics/tests.rs:1273`.

Platform has parser, PostgreSQL publication, retention, access-audit and economy display tests. These use local fixtures and injected peers and cannot prove Game contributor counts, completeness, reclassification corrections or replay after restore. The accepted revision requires exact-revision Game producer/source evidence and names partial economy captures that must stay incomplete. Export at first activation is intentionally disabled.

Own portal-rs/crates/admin/src/analytics/, portal-rs/bin/oteryn-portal/src/game_routes.rs and test fixtures. Qualify both peers through mTLS with exact fixture revisions, realistic restore and correction evidence, and verify source proofs for supported metrics. Keep incomplete cells and use production policy only after the owner accepts the resulting coverage.

<a id="admin-21"></a>
### ADMIN-21 · Admin-only analytics routes are composed onto the shared public router

**Evidence.** `portal-rs/crates/admin/src/analytics/mod.rs:68`, `portal-rs/crates/admin/src/analytics/mod.rs:192`, `portal-rs/bin/oteryn-portal/src/main.rs:308`, `portal-rs/bin/oteryn-portal/src/main.rs:558`, `portal-rs/bin/oteryn-portal/src/main.rs:969`, `docs/contracts/OTERYN_V2_ADMIN_ANALYTICS_CONTRACT_PROPOSAL.md:84`.

The configured module merges private ingest and staff presentation before the listener split, so public/native routers carry the ingest routes. The guard requires a verified peer and these listeners lack that authority. Exposure is a listener-boundary mismatch, rather than evidence of a successful public ingest.

Own portal-rs/crates/admin/src/analytics/mod.rs and portal-rs/bin/oteryn-portal/src/main.rs. Split browser presentation and internal ingest composition with a shared validated identity registry, retaining Content-Type, bounds and wrong-peer refusals. Add real listener tests for external 404 and internal qualified success and bad input.

<a id="admin-22"></a>
### ADMIN-22 · IP bans have no policy and v2 command implementation

**Evidence.** `docs/contracts/OTERYN_V2_IP_BAN_OWNERSHIP_AMENDMENT_2026-11-29.md:5`, `docs/contracts/OTERYN_V2_IP_BAN_OWNERSHIP_AMENDMENT_2026-11-29.md:24`, `portal-rs/crates/support/src/sanctions/enforcement.rs:33`, `portal-rs/crates/support/src/sanctions/enforcement.rs:83`, `portal-rs/crates/support/src/sanctions/enforcement_decisions.rs:310`, `portal-rs/bin/oteryn-portal/src/game_routes.rs:510`.

The accepted default-off contract defines private exact-host decisions and separate v2 commands and receipts. The implemented producer, routes, profile enum, expiry and restore bindings describe v1 MUTE/JAIL. Absent search rg -n 'enforcement-commands|IP_BAN|ip-ban\.v2' portal-rs/crates portal-rs/bin portal-rs/migrations. The documented v1 journal does not provide v2 authority or checkpoints.

Own portal-rs/crates/support/src/sanctions/, portal-rs/bin/oteryn-portal/src/game_routes.rs and additive migrations. Implement v2 private lineage and transactional command storage, separate authenticated scopes and cursor/checkpoint, and support issuance/revocation with redaction. Qualify both restore directions, old bytes, replay and exact-address behavior with Game.

<a id="admin-23"></a>
### ADMIN-23 · IP-ban trusted ingress and issuer checks are absent

**Evidence.** `docs/contracts/OTERYN_V2_IP_BAN_OWNERSHIP_AMENDMENT_2026-11-29.md:15`, `portal-rs/crates/gateway/src/lib.rs:195`, `portal-rs/crates/gameauth/src/admission/http.rs:108`, `portal-rs/crates/gameauth/src/admission/http.rs:375`, `portal-rs/bin/oteryn-portal/src/internal_tls.rs:305`.

The gateway source helper supplies rate-limit context and the admission issuer uses the existing v1 loopback authentication paths. Absent search rg -n 'NATIVE_IP_POLICY_GATEWAY_IDENTITY|Oteryn-Client-Source|/internal/v2/game-auth/native-(admissions|recoveries)' portal-rs. A v2 policy journal alone would leave fresh or replayed issuer flows and direct Game resume outside that policy.

Own portal-rs/crates/gateway/, portal-rs/crates/gameauth/src/admission/ and portal-rs/bin/oteryn-portal/src/game_login.rs. Implement separately authenticated canonical source attribution and policy checks at issuance/replay with source-bound attempt identity. Require Game to prove current connection evidence and checkpoint on both bootstrap and resume, using synthetic addresses in qualification.

<a id="admin-24"></a>
### ADMIN-24 · Typed MUTE/JAIL missing from player history and appeal entry

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:786`, `docs/contracts/OTERYN_V2_ENFORCEMENT_AND_ENTITLEMENT_WIRE_CONTRACT_PROPOSAL.md:332`, `portal-rs/crates/support/src/appeals/player.rs:26`, `portal-rs/crates/support/src/appeals/web.rs:393`, `portal-rs/crates/support/src/sanctions/enforcement_decisions.rs:383`, `portal-rs/crates/support/src/tickets/staff.rs:405`.

The player list/detail and POST handlers use only the sanctions table and legacy mutation path. Typed enforcement stores in a different journal and has a callable appeal submission service. The staff adapter can decide a typed appeal, but rg -n 'submit_enforcement_appeal' portal-rs shows only the definition and tests. Players cannot open or acknowledge typed cases, submit the first appeal or see current Game effect evidence from that UI.

Own portal-rs/crates/support/src/appeals/, portal-rs/crates/support/src/sanctions/enforcement_decisions.rs and the support templates. Merge owner-scoped display and mutations for typed and local cases, distinguish the current verified Game receipt from the Platform decision, preserve historic and pending states, and test mixed lists, CSRF, ownership, bad input and real appeal-to-receipt flow.

<a id="admin-25"></a>
### ADMIN-25 · Generic account restriction is a record without defined effect

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:786`, `portal-rs/crates/admin/src/support.rs:174`, `portal-rs/crates/support/src/sanctions/store.rs:710`, `portal-rs/crates/support/src/sanctions/access.rs:32`, `docs/contracts/OTERYN_V2_SANCTION_EXPORT_CONTRACT.md:105`.

The staff form accepts a generic restriction and records it as a sanction. The local game admission guard recognizes the category but acts only on active suspensions and typed bans. N009 specifically excludes generic restrictions and the MUTE/JAIL command path requires a typed character decision. The generic label does not select a defined gameplay or portal capability to restrict.

Own portal-rs/crates/support/src/sanctions/, portal-rs/crates/admin/src/support_web.rs and portal-rs/crates/admin/src/support.rs. Make the display-only meaning explicit or replace the generic option with approved, enforceable typed actions under distinct policy. Avoid retroactively treating old generic records as an applied restriction.

<a id="admin-26"></a>
### ADMIN-26 · Typed legacy sanction writers lack a staff caller

**Evidence.** `portal-rs/crates/support/src/sanctions/store.rs:337`, `portal-rs/crates/support/src/sanctions/store.rs:437`, `portal-rs/crates/support/src/sanctions/access.rs:34`, `portal-rs/crates/admin/src/support.rs:83`, `docs/contracts/OTERYN_V2_SANCTION_EXPORT_CONTRACT.md:117`.

The revision API persists ban/unban, namelock/lift, warning and notation decisions. The runtime admission guard reads the typed ban projection. Absent outside tests via rg -n 'allocate_and_record\(|record_at_revision\(|SanctionAction::' portal-rs/crates portal-rs/bin -g '*.rs'. The main staff HTTP mutation set has ordinary suspension and MUTE/JAIL paths with different contracts; no production caller owns the low-level typed writer's required authorization/audit/public-reason transaction.

Own portal-rs/crates/support/src/sanctions/, portal-rs/crates/admin/src/support_web.rs and portal-rs/crates/admin/src/control/. Decide whether to retire the unused writer or give it one canonical scoped caller joined to authorization, immutable decision, audit and applicable Game publication. Cover typed bans, namelock, bad identities and observable results without duplicating account suspension.

<a id="admin-27"></a>
### ADMIN-27 · Moderation behavior standing is absent

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:319`, `portal-rs/crates/support/src/appeals/player.rs:12`, `portal-rs/crates/support/src/appeals/web.rs:224`.

Sanction history has category, effective window, acknowledgement and appeal state. There is no behavior level in the model, query, or template. Absent search rg -ni 'behavio[u]?r|conduct.score|conduct.level' portal-rs/crates/support portal-rs/templates/admin; the unrelated comments do not implement a behavior standing.

Own portal-rs/crates/support/src/appeals/, portal-rs/crates/support/src/sanctions/ and the player copy. Define an explainable standing against confirmed events and applicable expiry/appeal reversal, with localized status and evidence minimization. Test scheduled actions and overturned cases before displaying a score.

<a id="admin-28"></a>
### ADMIN-28 · Permanent sanction review lacks an ordinary refusal action

**Evidence.** `portal-rs/crates/support/src/sanctions/store.rs:194`, `portal-rs/crates/support/src/sanctions/store.rs:275`, `portal-rs/crates/support/src/sanctions/store.rs:745`, `portal-rs/crates/admin/src/support.rs:227`, `portal-rs/crates/admin/src/support_web.rs:639`.

The storage service can revoke a pending sanction, but the staff command transition accepts ordinary Sanction updates only for active, expired or revoked rows and offers ApproveSanction for pending rows. There is no browser action to reject or withdraw a pending proposal. Approval cannot safely serve the purpose of declining it.

Own portal-rs/crates/support/src/sanctions/store.rs and portal-rs/crates/admin/src/support{,_web}.rs. Add an audited reject/withdraw transition for pending permanent decisions with appropriate actor rules and a reason, retaining the exact decision version and proving that no player sanction or Game effect was activated.

<a id="admin-29"></a>
### ADMIN-29 · Disabling an active enforcement profile can drop the revoke handoff

**Evidence.** `portal-rs/crates/support/src/sanctions/store.rs:910`, `portal-rs/crates/support/src/sanctions/store.rs:942`, `portal-rs/crates/support/src/sanctions/enforcement_decisions.rs:315`, `portal-rs/crates/support/src/sanctions/enforcement_decisions.rs:431`, `docs/contracts/OTERYN_V2_ENFORCEMENT_AND_ENTITLEMENT_WIRE_CONTRACT_PROPOSAL.md:332`.

For a previously journaled MUTE/JAIL, the configured staff revoke or accepted appeal can commit while the profile or reader is off. The staff revocation helper returns success without recording a command; the typed service also gates dispatch solely on current profile selection. A prior durable Game restriction may remain in effect and a later re-enable has no queued revoke from that transition.

Own portal-rs/crates/support/src/sanctions/store.rs, portal-rs/crates/support/src/sanctions/enforcement_decisions.rs and portal-rs/bin/oteryn-portal/src/game_routes.rs. Define drain/freeze semantics for already issued commands and preserve the unapplied revocation for replay or refuse it explicitly until safe. Test flag transitions, accepted appeal, pending result and receipt-based completion.

<a id="admin-30"></a>
### ADMIN-30 · Generic report targets and dispositions are not linked to moderated objects

**Evidence.** `portal-rs/crates/support/src/reports/web.rs:124`, `portal-rs/crates/support/src/reports.rs:83`, `portal-rs/crates/support/src/reports.rs:210`, `portal-rs/crates/support/src/reports.rs:299`, `portal-rs/crates/support/src/reports.rs:399`, `portal-rs/crates/admin/src/support_web.rs:574`.

The generic player/content/guild form accepts a free text target and evidence summary. Forum has a typed post ID and the staff view can link there; Atlas has its own workflow. The remaining generic report categories do not resolve targets into player, guild or content records, attach evidence, or link a conclusion to a sanction/content action. There are no contextual links to the generic creation route from target pages, per rg -n 'support/reports/create' portal-rs/crates portal-rs/templates.

Own portal-rs/crates/support/src/reports/, portal-rs/crates/admin/src/support_web.rs and the owning profile/guild/content entry points. Add verified target-specific reporting plus authorized staff handoff to a case/action, normalized evidence and deduplication. Qualify Game-sourced report evidence separately from the existing website reports.

<a id="admin-31"></a>
### ADMIN-31 · Ticket triage has no assignment, priority or search

**Evidence.** `portal-rs/crates/support/src/tickets/mod.rs:48`, `portal-rs/crates/support/src/tickets/staff.rs:223`, `portal-rs/crates/support/src/tickets/web.rs:451`, `portal-rs/crates/admin/src/support.rs:83`, `portal-rs/migrations/20261105220218_t33_tickets.sql:1`.

Staff can reply, leave internal notes and transition status, and both lists paginate. The store has no assignee, priority, policy clock or escalation field, and the staff queue sorts all tickets by message recency. Absent search rg -ni 'assign|priority|sla|escalat|saved.filter' portal-rs/crates/support/src/tickets and inspection of the admin commands and schema.

Own portal-rs/crates/support/src/tickets/, portal-rs/crates/admin/src/support{,_web}.rs and additive migrations. Add permission-bound assignment and escalation history, bounded search and status/category/age filters, and staff queue alerts. Test transferred ownership, concurrent changes, permission loss and malformed filters.

<a id="admin-32"></a>
### ADMIN-32 · Ticket retention does not cover indefinitely active records

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:319`, `portal-rs/crates/support/src/tickets/mod.rs:484`, `portal-rs/crates/support/src/tickets/mod.rs:492`, `portal-rs/crates/support/src/tickets/staff.rs:223`.

The plan sets 180-day support retention. Cleanup removes terminal rows older than 180 days from closure and has no inactivity closure or age limit for tickets that remain open or waiting. Reapplying a terminal status can reset closed_at through the generic writer. An old queue item can outlive the stated period without a documented exception.

Own portal-rs/crates/support/src/tickets/mod.rs, portal-rs/crates/support/src/tickets/staff.rs, the worker registry and additive migrations. Get owner signoff on open-case exceptions, legal holds and the retention anchor, then make terminal timestamps stable and implement overdue classification plus bounded cleanup covering attachments and notifications where appropriate.

<a id="admin-33"></a>
### ADMIN-33 · Support help and bug reporting have incomplete contextual entry

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:175`, `portal-rs/crates/content/src/pages.rs:263`, `portal-rs/templates/pages/editorial.html:1`, `portal-rs/crates/support/src/tickets/web.rs:112`, `portal-rs/crates/support/src/navigation.rs:5`.

The help and bug pages show a generic ticket link only with the unpublished fallback. The published page relies on editorial body content. The link sends users to the ordinary ticket form without a bug category or reproduction fields. Account navigation exposes tickets, but the contextual help handoff is partial.

Own portal-rs/crates/content/src/pages.rs, portal-rs/templates/pages/editorial.html and portal-rs/crates/support/src/tickets/web.rs. Keep dedicated, flag-aware Help and Report a Bug actions on published and fallback pages and prefill structured bug details as editable fields. Cover signed-out redirect, flag-off and successful submission through the normal route.

<a id="admin-34"></a>
### ADMIN-34 · Players lack support case follow-up tools

**Evidence.** `portal-rs/crates/support/src/tickets/page.html:7`, `portal-rs/crates/support/src/tickets/web.rs:111`, `portal-rs/crates/support/src/tickets/mod.rs:479`, `portal-rs/crates/support/src/tickets/mod.rs:369`.

Ticket status, screenshot attachments, notifications and unread reply handling already exist. The current action set lacks ticket search, confirmation/tracking for expected response times, and resolution feedback. Absent search rg -ni 'satisfaction|csat|response.time|ticket.search' portal-rs/crates/support portal-rs/templates.

Own portal-rs/crates/support/src/tickets/ and its localized templates. Add bounded owner-only search, a status timeline and optional consent-aware feedback for resolved cases. Collect no extra evidence by default and test cross-account refusal and invalid feedback.

<a id="admin-35"></a>
### ADMIN-35 · Cross-case staff player history is fragmentary

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:239`, `portal-rs/crates/admin/src/players/mod.rs:308`, `portal-rs/crates/admin/src/players/mod.rs:337`, `portal-rs/crates/admin/src/players/page.html:47`, `portal-rs/crates/support/src/tickets/staff.rs:223`.

The player tool shows sessions, characters where enabled, and up to 50 note bodies. Notes lack displayed author/time and older pages. The player tool has no unified ticket/report/sanction case history to navigate, and support queues do not provide a shared account dossier. Character support cases and the separate Game dossier cover narrower workflows.

Own portal-rs/crates/admin/src/players/, portal-rs/crates/admin/src/character_cases/ and the bounded support projections. Add audited, separately authorized links and typed timelines for cases, notes and current sanctions, showing stable identifiers and freshness without copying sensitive contents into audit.

<a id="admin-36"></a>
### ADMIN-36 · Catalog activation lacks a second approver and staff review

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:246`, `portal-rs/bin/oteryn-portal/src/catalog_cli.rs:41`, `portal-rs/crates/store/src/catalog.rs:374`, `portal-rs/crates/admin/src/commerce/http.rs:54`, `portal-rs/bin/oteryn-portal/src/catalog_cli_tests.rs:117`.

The CLI imports and activates with permission and audit in its working operator path. One authorized actor can activate the immutable revision directly; the Commerce router has no catalog proposal/diff/review surface and activation consumes no independent approval.

Own portal-rs/crates/store/src/catalog.rs, portal-rs/crates/admin/src/commerce/ and portal-rs/bin/oteryn-portal/src/catalog_cli.rs. Add an immutable revision proposal with diff, distinct still-authorized approver, stale-current-pointer checks, and one audited activation transaction used by browser and CLI. Test stale approval, self-approval, same revision retry and invalid catalogs.

<a id="admin-37"></a>
### ADMIN-37 · Commerce still has only sandbox checkout and refund adapters

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:908`, `portal-rs/crates/admin/src/commerce/configured.rs:88`, `portal-rs/crates/admin/src/commerce/README.md:59`, `portal-rs/crates/payments/src/provider.rs:33`, `portal-rs/crates/payments/src/coin_store.rs:350`.

The live commerce adapter instantiates TestProvider and refuses production. Coin checkout is concretely typed to the test provider. The existing provider webhook handles events, but does not furnish a live checkout/refund client or merchant settlement qualification.

Own portal-rs/crates/payments/, portal-rs/crates/admin/src/commerce/ and the worker. Implement the chosen provider and operations evidence with stable idempotency, signed events and payment/order binding, then exercise money effects with provider test credentials before a separate production release decision.

<a id="admin-38"></a>
### ADMIN-38 · Payment reconciliation records a review without resolving divergence

**Evidence.** `portal-rs/crates/admin/src/commerce/effects.rs:464`, `portal-rs/crates/admin/src/commerce/qualification.rs:26`, `portal-rs/crates/payments/src/coin_store.rs:904`, `portal-rs/crates/admin/src/commerce/reconcile.rs:25`.

The browser reconciliation command records reviewed_no_payment_state_change. Qualification shows evidence by supplied intent/event ID. Coin processing and dead-refund revival have real paths, but there is no staff workflow to find unmatched or inconsistent records, verify provider truth and resolve divergent state through the owning ledger.

Own portal-rs/crates/admin/src/commerce/, portal-rs/crates/payments/ and portal-rs/bin/oteryn-portal/src/refund_reconcile_cli.rs. Add a bounded reconciliation queue and provider evidence fetch with explicit discrepancy categories, governed repair actions, independent approval where value changes, and safe retry and outage behavior.

<a id="admin-39"></a>
### ADMIN-39 · Refund support ends at full refunds of uncredited payments

**Evidence.** `portal-rs/crates/admin/src/commerce/mod.rs:55`, `portal-rs/crates/admin/src/commerce/effects.rs:427`, `portal-rs/crates/admin/src/commerce/effects.rs:481`, `portal-rs/crates/admin/src/commerce/tests.rs:2405`, `docs/contracts/OTERYN_PAYMENT_PROVIDER_WEBHOOK_V1.md:9`.

Staff refunds are full-intent only; the server explicitly refuses after wallet credit and tests that refusal. The native provider webhook handles external reversals separately. Staff have no supported request path for an ordinary credited purchase with provider refund plus local recovery, or for partial adjustments/refunds if product policy needs them.

Own portal-rs/crates/admin/src/commerce/, portal-rs/crates/payments/ and portal-rs/crates/wallet/. Define a safe refund and recovery policy with provider-verified settlement, wallet lot and chargeback handling, prior review, stable idempotency and a player-facing receipt. Leave unsupported cases refused until qualified.

<a id="admin-40"></a>
### ADMIN-40 · Balance adjustment threshold has no configured policy

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:246`, `portal-rs/crates/admin/src/commerce/mod.rs:70`, `portal-rs/crates/admin/src/commerce/mod.rs:86`.

All balance adjustments require four eyes. This is a deliberately conservative rule documented in code because there is no approved threshold; the plan describes approval above a threshold. Premium grants and refunds already have independent review.

Own portal-rs/crates/admin/src/commerce/mod.rs and its policy tests. Keep current conservative behavior until approval, then select the bounded threshold server-side and prove exact boundary, replay and approval behavior with a real ledger.

<a id="admin-41"></a>
### ADMIN-41 · Finance UI lacks provider-readiness gating and case search

**Evidence.** `portal-rs/crates/admin/src/commerce/http.rs:101`, `portal-rs/crates/admin/src/commerce/http.rs:316`, `portal-rs/crates/admin/src/commerce/http.rs:375`, `portal-rs/crates/admin/src/commerce/qualification.rs:26`, `portal-rs/crates/admin/src/commerce/page.html:48`.

The browser action list uses feature flags and RBAC but does not check whether the configured payment adapter exists. Operators can see Refund and Reconcile actions in an unsupported profile and learn only on submit. Intent and event lookup requires exact IDs and the approvals queue is limited to pending work; there is no account-level billing case search or exception inbox.

Own portal-rs/crates/admin/src/commerce/http.rs, portal-rs/crates/admin/src/commerce/qualification.rs and the commerce templates. Show the shared effect adapter's readiness with distinct reasons and permission-bound searchable payment, refund and review history. Test configured real-path success, no-adapter refusal and invalid filters.

<a id="admin-42"></a>
### ADMIN-42 · Operator CLI discovery and staff access lifecycle are incomplete

**Evidence.** `docs/architecture/OTERYN_PORTAL_RUST_PLAN.md:22`, `portal-rs/bin/oteryn-portal/src/main.rs:73`, `portal-rs/bin/oteryn-portal/src/main.rs:112`, `portal-rs/bin/oteryn-portal/src/admin_cli.rs:4`, `portal-rs/bin/oteryn-portal/src/admin_cli.rs:28`.

The binary dispatches working first-admin, catalog, game route, refund reconciliation and other commands by prefix. Top-level unknown-command help lists only server roles. admin-cli help covers grant and wallet lot reconcile, but provides no staff role listing or revoke command. The deployment operator has no supported access review/offboarding command when the panel is unavailable.

Own portal-rs/bin/oteryn-portal/src/main.rs, portal-rs/bin/oteryn-portal/src/admin_cli.rs and portal-rs/crates/admin/src/rbac/staff.rs. Provide one checked command registry and bounded readback/revoke paths with attributable audit, session revocation and last-eligible-admin protection. Run real executable success, refusal and invalid-argument cases.

<a id="admin-43"></a>
### ADMIN-43 · Configured role CLI lacks actor-to-result executable tests

**Evidence.** `portal-rs/bin/oteryn-portal/src/admin_cli.rs:20`, `portal-rs/bin/oteryn-portal/src/admin_cli.rs:74`, `portal-rs/crates/admin/src/rbac/staff_tests.rs:27`, `portal-rs/bin/oteryn-portal/src/first_admin_cli_tests.rs:112`.

The grant-role executable body invokes Config, pool creation and operator_grant and maps outcomes to process exit status. Its only local test exercises grant_args; existing real database tests call the service directly and first-admin has independent tests. Absent search rg -n 'admin-cli.*staff|grant_args\(' portal-rs/bin portal-rs/e2e mapped no executable grant-role success/refusal/bad-input matrix.

Own portal-rs/bin/oteryn-portal/src/admin_cli.rs and its bin integration tests. Spawn the shipped binary against an isolated migrated schema and assert successful audit and session effects, no-op replay, refused target/role, malformed flags and process exit codes.

<a id="admin-44"></a>
### ADMIN-44 · Control and scoped review tests bypass configured entry points

**Evidence.** `portal-rs/crates/admin/src/control/integration_tests.rs:92`, `portal-rs/crates/admin/src/control/integration_tests.rs:235`, `portal-rs/crates/admin/src/control/integration_tests.rs:371`, `portal-rs/e2e/COVERAGE.md:28`, `portal-rs/crates/admin/src/world_operations/tests.rs:24`, `portal-rs/crates/admin/src/world_operations/tests.rs:68`.

The control service tests prove binding, MFA and approval checks in isolation; the route inventory only proves refusal for the configured approval route. World planning exercises invalid domain data and scoped database decisions below the browser. No shipped actor-to-result test proves configured controls and world planning form submission under authentic browser middleware with success, refusal and bad input.

Own portal-rs/crates/admin/src/control/, portal-rs/crates/admin/src/world_operations/ and portal-rs/e2e/. Run through the real mounted routes with separate actor identities, real PostgreSQL, real form extraction and state assertions, and a signed test Game preview where that contract applies.

<a id="admin-45"></a>
### ADMIN-45 · Flag boundary documentation lags mounted support and console routes

**Evidence.** `portal-rs/docs/FLAG_BOUNDARY.md:61`, `portal-rs/docs/FLAG_BOUNDARY.md:64`, `portal-rs/docs/FLAG_BOUNDARY.md:106`, `portal-rs/crates/admin/src/console/access.rs:482`, `portal-rs/crates/admin/src/console/access.rs:500`, `portal-rs/crates/support/src/tickets/web.rs:123`, `portal-rs/crates/support/src/tickets/web.rs:170`, `portal-rs/docs/FLAG_BOUNDARY_ALWAYS_ON.txt:146`.

The flag table omits POST on the console players route and scoped sanction review routes. The always-on inventory also marks screenshot routes that are mounted only with tickets enabled, with an additional staff host guard on the staff attachment path.

Own portal-rs/docs/FLAG_BOUNDARY.md and portal-rs/bin/oteryn-portal/src/flag_boundary_tests.rs. Update method/route/guard/write-set entries from the actual mounts and add exact flag off/on and malformed request checks for any uncovered surfaces.

<a id="admin-46"></a>
### ADMIN-46 · Character sanction form has no configured command handler

**Evidence.** `portal-rs/docs/FLAG_BOUNDARY.md:143`, `portal-rs/crates/admin/src/support_web.rs:618`, `portal-rs/crates/admin/src/support_web.rs:849`, `portal-rs/crates/support/src/tickets/staff.rs:154`, `portal-rs/crates/support/src/tickets/staff.rs:404`, `portal-rs/crates/support/src/sanctions/store.rs:568`, `portal-rs/crates/support/src/sanctions/enforcement_decisions.rs:168`.

PORTAL_STAFF_CHARACTER_ENFORCEMENT_ENABLED exposes the form and stops the early route refusal. StaffSupport::prepare only recognizes ordinary Sanction creation; for CharacterSanction creation it tries to look up the newly minted ID in the existing queue. Its apply adapter also has no CharacterSanction branch. The separate decide_enforcement service has no production caller, confirmed with rg -n 'CharacterSanction|decide_enforcement\(' portal-rs/crates/{admin,support}/src. Turning on the form cannot create, update or revoke a decision through that form.

Own portal-rs/crates/support/src/tickets/staff.rs, portal-rs/crates/support/src/sanctions/enforcement_decisions.rs and portal-rs/crates/admin/src/support_web.rs. Route create, replace and revoke through the canonical typed service in one live-authorized transaction with the resolved owner, stable lineage and command/receipt evidence. Exercise create and update with real configured staff, wrong owner, stale version and invalid profile parameters.

<a id="admin-47"></a>
### ADMIN-47 · Game sanction issuer and staff receipt view retain default adapters

**Evidence.** `portal-rs/crates/admin/src/support.rs:378`, `portal-rs/crates/admin/src/support.rs:409`, `portal-rs/crates/admin/src/support_web.rs:22`, `portal-rs/crates/admin/src/support_web.rs:409`, `portal-rs/crates/support/src/tickets/staff.rs:121`, `portal-rs/crates/support/src/sanctions/issuance.rs:99`, `portal-rs/crates/admin/src/support_tests.rs:142`, `portal-rs/bin/oteryn-portal/src/main.rs:406`.

The configured StaffSupport backend only implements the ordinary load/apply paths. It inherits no game_sanction_issuer and generic load_enforcement without CharacterEnforcement data. The alternate MUTE/JAIL form therefore gets no available profiles and the staff detail cannot show the receipt-backed Game state. The lower-level producer/receipt journal and fake-backend UI tests exist. Search rg -n 'game_sanction_issuer|load_enforcement' portal-rs shows that only test backends override these hooks.

Own portal-rs/crates/support/src/tickets/staff.rs, portal-rs/crates/support/src/sanctions/issuance.rs and portal-rs/crates/admin/src/support_web.rs. Install one concrete issuer and snapshot-consistent reader, share the lifecycle with the character form, and return only current digest-matched result evidence. Test configured issuance, profile-off and validation refusals, and transitions from pending to terminal receipts.

<a id="admin-48"></a>
### ADMIN-48 · Ratified hello silently accepts unknown versions on phase-two names

**Evidence.** `docs/contracts/ADMIN_CONTROL_AGENT_WIRE_RATIFICATION.md:20`, `portal-rs/crates/admin/src/control/http.rs:330`, `portal-rs/crates/admin/src/control/http.rs:338`, `portal-rs/crates/admin/src/control/catalog.rs:220`.

Ratification says an unknown name or version refuses the whole hello with ADM_UNKNOWN_OPERATION. The HTTP adapter skips phase-two operation names before checking their version. A hello containing a phase-two name and an unrecognized version can register the remainder instead of rejecting the request. Skipping recognized deferred entries is distinct from accepting an unknown version.

Own portal-rs/crates/admin/src/control/http.rs, portal-rs/crates/admin/src/control/catalog.rs and portal-rs/crates/admin/src/control/http_tests.rs. Validate the pair against the catalog before dropping disabled-but-known capabilities, retaining ratified wire bytes and typed error codes. Prove successful registered read hello, known-disabled phase-two behavior and whole-request refusal for an unknown version.

<a id="admin-49"></a>
### ADMIN-49 · Fresh PostgreSQL migration fails before admin/support cases initialize

The migration fold resolved this fresh database failure. [Current folded migration](../../migrations/20261129190000_integration_wallet_maturity_fixes.sql#L9).

**Evidence.** [portal-rs/migrations/20261130060000_wallet_reversal_recovery_constraint.sql:8](https://github.com/Oteryn/Oteryn-Platform/blob/c55771ec0968cb8965cdd9b7716745838993a65f/portal-rs/migrations/20261130060000_wallet_reversal_recovery_constraint.sql#L8), [portal-rs/migrations/20261130070000_bazaar_reversal_routing.sql:25](https://github.com/Oteryn/Oteryn-Platform/blob/c55771ec0968cb8965cdd9b7716745838993a65f/portal-rs/migrations/20261130070000_bazaar_reversal_routing.sql#L25), `portal-rs/crates/admin/src/analytics/tests.rs:162`.

On PostgreSQL 18.6 the checked-in migrations remove coin_purchase_reversals_debit_outcome_check and then try to drop it again. An actual isolated-schema run of a2_committed_revision_rejects_unreceipted_page_identity fails during fixture migration with SQLSTATE 42704, before its admin assertions run. The same chain affects other fresh-schema admin/support fixtures and initial portal deployment.

Own the Wallet and Bazaar integration migration sequence under portal-rs/migrations/ and the boot qualification tests. The integration maintainer needs a forward-compatible correction that respects deployed migration checksums and makes the pre-failure transitional schema valid. Prove clean install and supported predecessor upgrade on PostgreSQL 18.6, then rerun the affected suites.

<a id="admin-50"></a>
### ADMIN-50 · Staff appeal inbox excludes typed enforcement cases

**Evidence.** `portal-rs/crates/admin/src/support_web.rs:354`, `portal-rs/crates/admin/src/support_web.rs:364`, `portal-rs/crates/support/src/tickets/staff.rs:229`, `portal-rs/crates/support/src/tickets/staff.rs:405`, `portal-rs/migrations/20261128134800_integration_staff_sanction_queue.sql:4`.

The dedicated staff Appeals inbox joins the legacy sanctions table directly. The general enforcement list uses the combined staff view and can sort typed cases with pending appeals, and StaffSupport can decide a typed appeal. The dedicated inbox still cannot see those cases even if the workflow already exists.

Own portal-rs/crates/admin/src/support_web.rs and portal-rs/crates/support/src/tickets/staff.rs. Read one bounded authoritative queue covering both local and typed cases, using the same display version and access policy as detail. Test mixed-source pagination, wrong staff permission and invalid page/record input.

<a id="admin-51"></a>
### ADMIN-51 · Staff cannot work a live enforcement exception queue

**Evidence.** `portal-rs/bin/oteryn-portal/src/worker.rs:62`, `portal-rs/bin/oteryn-portal/src/worker.rs:222`, `portal-rs/crates/admin/src/console/alerts.rs:23`, `portal-rs/crates/admin/src/support_web.rs:244`, `portal-rs/crates/support/src/sanctions/enforcement.rs:562`.

Workers scan for overdue Game outcomes and emit alarms. The staff dashboard's durable alerts read are restricted to player-data binding conflicts; the enforcement list is ordered for appeals/recency and has no filter for overdue, stale restore generation or rejected Game outcomes. The internal reconcile endpoint already serves the scoped Game path.

Own portal-rs/crates/admin/src/console/alerts.rs, portal-rs/crates/admin/src/support_web.rs and portal-rs/crates/support/src/enforcement_overdue.rs. Surface bounded, permissioned exception rows with opaque references and receipt status, support acknowledgement and case linkage, and use the existing internal reconciliation path for Game evidence without manually declaring an outcome.

<a id="admin-52"></a>
### ADMIN-52 · Staff wallet corrections lack source-bound maturity rules

**Evidence.** `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:16`, `portal-rs/crates/admin/src/commerce/mod.rs:87`, `portal-rs/crates/admin/src/commerce/effects.rs:114`, `portal-rs/crates/wallet/src/ledger.rs:345`, `portal-rs/crates/wallet/src/ledger.rs:374`.

The accepted maturity amendment calls for explicit reversal or refund rules for administrative removals and corrective credits under the wallet lock. The staff form submits an arbitrary nonzero amount and reason. The domain adapter uses a generic signed adjustment, where a normal staff debit allocates as OwnUse and a positive adjustment credits without restoring a named operation's lots. Existing independent approval and wallet locking do not identify the source allocation.

Own portal-rs/crates/admin/src/commerce/ and portal-rs/crates/wallet/src/ledger.rs. Define separately typed refund-of-operation, reversal and discretionary-credit commands, bind previews to the original operation and lot dispositions, enforce rules under the wallet lock, and prove mixed maturity, exhaustion, refusal and exact replay.

<a id="admin-53"></a>
### ADMIN-53 · Rollout runbook still describes v2 coin wire as unimplemented

**Evidence.** `portal-rs/docs/ops/COIN_MATURITY_ROLLOUT.md:71`, `portal-rs/crates/wallet/src/ledger.rs:2622`, `portal-rs/crates/wallet/src/ledger.rs:2792`.

The runbook deliberately cites an older base and warns the flag has no reader. The audited candidate has a configured v2 router and literal flag parser. This leaves an operator without an up-to-date route and rollback inventory for the current candidate. Parser presence alone does not qualify mixed-version recovery or a Game rollout.

Own portal-rs/docs/ops/COIN_MATURITY_ROLLOUT.md and the deployment qualification evidence. Update exact flag, peer, route and fallback behavior after reviewing the current compose paths, record original-version reconciliation and cross-peer proof separately, and refresh the baseline against the candidate on which the operator will act.

<a id="admin-54"></a>
### ADMIN-54 · Finance operations lack provider dispute lifecycle evidence

**Evidence.** `docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:72`, `portal-rs/crates/admin/src/commerce/qualification.rs:70`, `portal-rs/crates/payments/src/provider_webhook.rs:375`, `portal-rs/migrations/20261105153000_t31_payments.sql:2`.

The maturity contract requires authenticated provider facts for method, payment authentication result, capture time and the full dispute lifecycle before live activation. Checkout evidence currently joins intent and signed delivery facts; persisted provider references, amount and outcome do not establish those normalized facts. Staff cannot distinguish an open dispute or an amount-limited resolution for eligibility and reconciliation.

Own portal-rs/crates/payments/, portal-rs/crates/admin/src/commerce/qualification.rs and additive migrations. Project authenticated provider facts with restricted retention, make open disputes visible to authorized finance staff and fenced in the eligibility decision, and prove authenticated receipt replay, unavailable provider and malformed/disputed evidence.
