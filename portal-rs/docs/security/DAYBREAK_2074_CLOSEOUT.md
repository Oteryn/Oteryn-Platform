# Daybreak #2074 close-out

Production references are relative to `portal-rs/` and use the pinned main
commit `cee4096be329634264af38a3d77d9094f24c5e9a`. Test references use this branch.

## Caller and write inventory

- **Admin-control stream.** The agent stream POST mounts the streaming
  receiver in `crates/admin/src/control/http.rs:277`. Peer authentication
  wraps admission, which checks transport limits and acquires per-connection
  and global permits before polling the body
  (`crates/admin/src/control/stream_body.rs:31`, `:56`, `:78`). The handler
  checks the agent assignment and epoch, locks the request row and writes
  scoped chunks (`crates/admin/src/control/http.rs:1152`, `:1245`, `:1295`).
- **Verification mail.** Signup and staff issuance queue a verification job
  (`crates/identity/src/register.rs:133`,
  `crates/identity/src/staff_account.rs:191`, `:227`).
  The resend routes call into the pending-account and token or delivery
  locks (`crates/web/src/routes/verify.rs:57`, `:444`,
  `crates/identity/src/verify.rs:87`, `:105`, `:120`). The worker
  finishes each lease through the outbox (`bin/oteryn-portal/src/worker.rs:407`,
  `:439`). Claim and lease exhaustion lock outbox rows with
  `FOR UPDATE SKIP LOCKED`. Completion updates only the matching live lease (`crates/db/src/outbox.rs:154`,
  `:243`). Admin cancellation locks eligible pending mail rows
  (`crates/admin/src/mail_ops/store.rs:209`). Database triggers cover
  terminal state writes and token deletion for `email.verify`.
- **MFA sudo.** The localized account and staff confirmation routes share
  the sudo handler (`crates/identity/src/credentials_http.rs:159`,
  `crates/identity/src/staff_confirmation_http.rs:8`, `:18`).
  Registration-policy and command-console staff adapters share the proof
  verifier (`crates/admin/src/registration_policy.rs:319`,
  `crates/admin/src/console/commands.rs:1327`). The account route charges
  the session mutation budget, locks the authority writer, account and
  session, and only records the event and rotates the session after proof
  (`crates/identity/src/credentials_http.rs:616`, `:633`, `:647`, `:677`,
  `:692`, `crates/identity/src/credentials.rs:233`, `crates/web/src/session.rs:852`).
- **Password work.** Browser login and MFA login reserve both the
  email/source and normalized-email budgets before password verification
  (`crates/identity/src/login_http.rs:335`,
  `crates/identity/src/mfa_http.rs:962`). The paired transaction charges in
  stable order at one database instant, upserts `web_rate_limits`, and
  releases only the email/source charge after valid password proof
  (`crates/web/src/ratelimit.rs:339`, `:370`, `:482`).
- **Backup-email recovery.** Reset reissue start and confirmation use the
  browser binding (`crates/identity/src/reset_http.rs:532`, `:583`). The
  start stores a short-lived candidate in the reset row. Confirmation checks
  current password and candidate proof, locks the email claim, authority
  writer and account, rechecks backup and MFA eligibility, then consumes the
  grant, confirms the key and revokes sessions in one transaction
  (`crates/identity/src/reset.rs:529`, `:564`, `:576`, `:587`, `:601`,
  `:616`).
- **Wallet reversal.** Commerce submit, approve and cancel route through
  permission-checked operations (`crates/admin/src/commerce/http.rs:569`,
  `:709`, `:954`). The proposal writes `commerce_operations` and waits
  for approval (`crates/admin/src/commerce/mod.rs:351`, `:373`). Approval
  locks that row, checks the independent actor and runs the reversal effect
  (`crates/admin/src/commerce/mod.rs:447`,
  `crates/admin/src/commerce/effects.rs:189`). The ledger locks both wallets
  in stable order (`crates/wallet/src/ledger.rs:2056`).
- **Native TLS.** The portal starts the native device listener
  (`bin/oteryn-portal/src/main.rs:923`). Each accepted connection holds one
  permit through handshake and HTTP serving. Its header deadline limits how
  long an incomplete request can hold the permit
  (`crates/gameauth/src/devices_tls.rs:57`, `:69`, `:99`).
  Admission and timeout have no database writes.

## Regression evidence

| Finding | Fix on pinned main | Regression test | Status |
| --- | --- | --- | --- |
| Medium · Admin-control stream buffering | `crates/admin/src/control/stream_body.rs:56`, `:78` | `crates/admin/src/control/stream_body.rs:304` `stream_body_parses_across_frames`, `:320` `stream_body_accepts_valid_payload`, `:329` `stream_body_refuses_connection_and_global_saturation`, `:357` `stream_body_checks_length_before_admission_and_caps_actual_bytes`, `:373` `stream_body_rejects_bad_input` | Existing |
| Medium · Plaintext verification bearer in outbox history | `migrations/20261207210100_identity_erase_verification_mail_tokens.sql:14`, `:29` | `crates/admin/src/mail_ops/tests.rs:493` `sent_verification_mail_resolves_recipient_without_bearer`, `crates/identity/tests/registration.rs:789` `resend_replaces_pending_delivery_and_reuses_its_link`, `:822` `resend_after_delivery_queues_fresh_link_and_preserves_the_original`, `:856` `verification_token_expiry_cleanup_erases_undelivered_bearer`, `crates/admin/src/mail_ops/tests.rs:723` `failed_verification_mail_erases_bearer_only_at_terminal_state` | Existing plus terminal failure coverage added |
| Medium · Password-only sudo for MFA accounts | `crates/identity/src/credentials.rs:190`, `crates/identity/src/credentials_http.rs:647` | `crates/identity/src/credentials_http_tests.rs:43` `postgres_sudo_requires_totp_for_enrolled_account`. The portal binary includes this test at `bin/oteryn-portal/src/main.rs:1386`. Assertions at lines 127–154 cover no grant or event for absent or incorrect TOTP and a persisted grant for valid TOTP. | Existing |
| Medium · Distributed sources bypass the per-identity password-work budget | `crates/web/src/ratelimit.rs:320`, `:370` | `crates/web/tests/ratelimit.rs:414` `verified_password_releases_only_its_email_source_charge`, `:451` `password_work_budget_is_shared_across_sources`, `crates/web/src/ratelimit.rs:759` `password_work_budget_key_refuses_missing_or_blank_identity` | Existing |
| Medium · Backup-email reset installs a persistent recovery credential | `crates/identity/src/reset.rs:550`, `:584`, `:590` | `crates/identity/src/recovery_key_tests.rs:973` `backup_reset_reissues_a_usable_key_once`, `crates/identity/src/reset_tests.rs:820` `backup_reissue_rejects_missing_or_oversized_password_before_db` | Existing |
| Medium · Wallet reversals bypass four-eyes approval | `crates/admin/src/commerce/mod.rs:85`, `:351`, `:454` | `crates/admin/src/commerce/tests.rs:320` `wallet_reversal_unit_requires_approval`, `:335` `wallet_reversal_unit_rejects_bad_input_before_storage`, `:5424` `wallet_actions_require_permission_and_csrf_and_write_audit` | Existing |
| Low · Native TLS slow-header slot exhaustion | `crates/gameauth/src/devices_tls.rs:99` | `crates/gameauth/src/devices_tls_tests.rs:174` `devices_m2_tls_listener_marks_verified`, `:208` `devices_m2_tls_listener_closes_incomplete_headers_at_deadline` | Existing |
| High · Staging runner credentials and secret scope | [`docs/security/CI_SECRET_SCOPE.md:3`](../../../docs/security/CI_SECRET_SCOPE.md#ci-credential-scope), [PR #2160](https://github.com/Oteryn/Oteryn-Platform/pull/2160) | Workflow mitigation landed in #2160. Credential rotation is deploy-time work outside this close-out. | NOT_APPLICABLE |

## Validation

Clippy passed for the changed crate with
`cargo clippy --locked -p oteryn-admin --tests -- -D warnings -D clippy::expect-used -D clippy::unwrap-used`.
Focused results on scratch PostgreSQL 18.6 and the native TLS test listener
were 24 passed, 0 failed, and 0 ignored. All PostgreSQL tests selected by the
focused filters ran. The suite included 11 admin, 5 identity, 5 web, 2 gameauth,
and 1 portal binary test.

[Daybreak issue #2074](https://github.com/Oteryn/Oteryn-Platform/issues/2074) ·
[Security fixes in PR #2118](https://github.com/Oteryn/Oteryn-Platform/pull/2118)
