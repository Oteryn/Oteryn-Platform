# Feature flag boundary

The portal follows the zero-target rule from 2026-11-18. With a feature off,
its routes must be absent or return their documented disabled response, its
work must stay unclaimed, and its tables must receive no feature writes.
The retention and finalization exceptions below continue to enforce their existing duties.
Signed-in owners can withdraw weekly report email consent while reports or delivery
are disabled. The off-profile POST probe submits an opt-in and expects 503.

HTTP observability remains active in every profile. Its error recording may
insert and update `portal_errors` and `portal_error_rate` when a route returns 5xx.

With the staff panel enabled, its moderation queue can serve forum reports while
`OTERYN_REPORTS_ENABLED` is off. Legacy reports remain gated by that flag.

The boundary test reads explicit method and path registrations from the portal's
production routers. The inventory supplies expected disabled responses and
concrete values for path parameters. Methods use G for GET, H for HEAD, P for
POST, U for PUT, D for DELETE, and S for a method fallback. An S fallback is exercised
with PATCH. A leading `~` marks a separate fallback probe. A numeric suffix records the exact
disabled response. Unmarked routes must return 404.
`{lang}` expands to `en` and `pl`.
`{prefix}` also covers the unlocalized path. The `@listener` suffix identifies
the mount. Browser routes have public and native TLS copies. The general
mTLS listener rejects browser paths before dispatch. The dedicated league,
bazaar and account closure listeners must stay closed in the all-off profile.
The [always-on inventory](FLAG_BOUNDARY_ALWAYS_ON.txt) enumerates each
always-on registration. Every method and path on every listener needs a
contract, including registrations common to enabled and disabled profiles. The test uses a current browser session with a
matching CSRF token and checks database operation counts across the entire
schema, including shared tables. Legacy aliases with 301 must redirect to
their fixed Polish paths. The Bazaar sell fallback accepts only GET. Its
POST returns 405. Native ticket issuance returns its 401 protocol refusal. Native character
lookup returns 503. Internal 503 responses are the disabled guard response.
Browser and API 503 entries cover explicitly unavailable feature surfaces.

| Flag | Routes | Worker or cleanup | Database writes |
| --- | --- | --- | --- |
| `GAME_AUTH_CHARACTER_BOOTSTRAP_INTENT_ENABLED` | `P503@internal:/internal/v1/game-auth/character-bootstrap-intents/read` | — | Operator issuance only. character_bootstrap_intents, character_bootstrap_intent_authority, audit_log |
| `GAME_AUTH_NATIVE_EVIDENCE_ENABLED`, `GAME_AUTH_NATIVE_EVIDENCE_ACTIVATED`, `GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED`, `GAME_AUTH_NATIVE_EVENT_INSTANCES_ENABLED`, `GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_ENABLED` | `P503@internal:/internal/v1/game-auth/native-evidence` `P503@internal:/internal/v1/game-auth/native-runtime-status` `P503@internal:/internal/v1/game-auth/native-event-instances` `P503@internal:/internal/v1/game-auth/native-scope-assignments` `P503@internal:/internal/v1/game-auth/native-scope-revocations` `P503@internal:/internal/v1/game-auth/native-recovery-locators` | — | native_evidence, native_evidence_witness_stores, native_runtime_status_reports, native_event_instance_observations (requires runtime status as well), native_scope_assignments, native_recovery_locators |
| `OTERYN_ACCOUNT_BADGES_ENABLED`, `PORTAL_PUBLIC_RANKINGS_ENABLED` | `G:/{lang}/rankings/loyalty/{id}` | — | Read-only loyalty rankings require both flags. |
| `OTERYN_ACCOUNT_BADGES_ENABLED` | `GP:/{lang}/account/badges` `GP:/account/badges` | — | account_badge_selections |
| `OTERYN_ACCOUNT_BALANCE_ENABLED` | `G:/account` | — | Read-only balance section |
| `OTERYN_ACCOUNT_CONSENTS_ENABLED` | `GP:/{lang}/account/consents` | — | account_consents, web_rate_limits |
| `OTERYN_ACCOUNT_CREDENTIALS` | `GPU:/{prefix}/password/change` `G:/{prefix}/account/sudo` `P422:/{prefix}/account/sudo` `G:/{prefix}/account/security` | Sudo remains registered for closure. The probe omits the password field and receives a form refusal. | accounts, credential_security_events, web_sessions |
| `OTERYN_ACCOUNT_EMAIL_CHANGE` | `GP:/{prefix}/account/security/email` `P:/{prefix}/account/security/email/manage` `GP503:/{prefix}/email-change/confirm/{token}` `GP503:/{prefix}/email-change/revert/{token}` | identity.email-change | account_email_changes, account_backup_emails, account_email_change_mail, account_recovery_keys, accounts, web_sessions |
| `OTERYN_ACCOUNT_EMAIL_CHANGE` | `GP:/{prefix}/email-change/recover` | — | — |
| `OTERYN_ACCOUNT_EXPORT_ENABLED` | `GP:/{lang}/account/privacy/export` | — | web_rate_limits |
| `OTERYN_ACCOUNT_LOGIN` | `GP:/{lang}/login` `GP301:/login>/pl/login` | — | accounts, security_events, web_sessions, web_known_devices, web_rate_limits, outbox |
| Logout | `P403:/{prefix}/logout` | — | Logout remains available even when login is disabled. Requests without a valid CSRF token are refused without deleting the session. |
| `OTERYN_TURNSTILE_ENABLED` | — | — | No new routes. Enables Turnstile on browser login, signup and forgot-password forms. Default `false`. When `true`, requires `OTERYN_TURNSTILE_SITE_KEY` and `OTERYN_TURNSTILE_SECRET_KEY`. `OTERYN_TURNSTILE_VERIFY_URL` optionally overrides the Siteverify endpoint. The verifier adds no database writes. |
| `OTERYN_ACCOUNT_MFA` | `G:/{prefix}/mfa` `GP:/{prefix}/mfa/login` `GP:/{lang}/mfa/challenge` `GP301:/mfa/challenge>/pl/mfa/challenge` `P:/{prefix}/mfa/enroll` `P:/{prefix}/mfa/confirm` `P:/{prefix}/mfa/devices` `P:/{prefix}/mfa/devices/rename` `P:/{prefix}/mfa/manage` `P:/{prefix}/mfa/replace/confirm` `GP:/{prefix}/mfa/oauth` (also requires OAuth) | cleanup.mfa stays on | account_mfa_totp, account_mfa_tokens, account_recovery_codes, accounts, web_sessions, native_admissions, outbox |
| `OTERYN_ADMIN_PANEL`, `OTERYN_ACCOUNT_LOGIN`, `OTERYN_ACCOUNT_MFA` | `P405:/{lang}/support/appeals/{id}` | Appeal history stays available to eligible sessions | support_appeal_workflows, web_rate_limits, web_sessions, audit_log |
| `OTERYN_ACCOUNT_OVERVIEW_ENABLED` | `G:/account` | — | Read-only overview |
| `OTERYN_ACCOUNT_PASSKEYS` | `G:/{lang}/account/passkeys` `G:/{lang}/account/passkeys/manage` `P:/{lang}/account/passkeys/{id}/rename` `P:/{lang}/account/passkeys/register/start` `P:/{lang}/account/passkeys/register/finish` `P:/{lang}/account/passkeys/authenticate/start` `P:/{lang}/account/passkeys/authenticate/finish` `P:/{lang}/account/passkeys/{id}/remove` | cleanup.passkeys stays on | account_passkeys, passkey_ceremonies, accounts, web_sessions |
| `OTERYN_ACCOUNT_PASSWORD_RESET` | `GP:/{lang}/forgot-password` `GP301:/forgot-password>/pl/forgot-password` `GP:/{prefix}/reset-password` `G:/{lang}/reset-password/{token}` | Intake and email.password-reset require a configured SMTP sender and delivery key. | account_password_resets, accounts, audit_log, credential_security_events, web_sessions, outbox |
| `OTERYN_ACCOUNT_PASSWORD_RESET`, `OTERYN_ACCOUNT_RECOVERY_KEYS` | `P:/{lang}/reset-password/reissue/start` `P:/{lang}/reset-password/reissue/confirm` | — | Both flags are required. account_password_resets, account_recovery_keys, account_recovery_key_events, audit_log, web_sessions, web_rate_limits |
| `OTERYN_ACCOUNT_PRIVACY_ENABLED` | `GPU:/{lang}/account/privacy` | — | accounts, account_privacy_events, web_sessions |
| `OTERYN_ACCOUNT_RECOVERY_KEYS` | `GP:/{prefix}/recovery-key` `GPD:/{prefix}/account/recovery-key` `GP:/{prefix}/account/recovery-key/confirm` `P:/{prefix}/account/recovery-key/revoke` | — | account_recovery_keys, account_recovery_key_events, accounts, web_sessions, web_rate_limits, credential_security_events, account_passkeys, account_password_resets, account_recovery_codes, account_mfa_tokens, account_mfa_totp, passkey_ceremonies, device_sessions, oauth_authorization_codes, oauth_token_families |
| `OTERYN_ACCOUNT_RECOVERY_KEYS` (with account login and MFA) | `GP:/{prefix}/mfa/disable` | — | account_recovery_keys, account_recovery_key_events, accounts, web_sessions, web_rate_limits, account_password_resets, account_recovery_codes, account_mfa_tokens, account_mfa_totp, device_sessions, oauth_authorization_codes, oauth_token_families, native_admissions, native_recovery_handles, identity_security_revocation_counter, identity_security_revocations, audit_log |
| `OTERYN_ACCOUNT_SESSIONS` | `GD:/{prefix}/account/sessions` `P:/{prefix}/account/sessions/others` `P:/{prefix}/account/sessions/all` `PD:/{prefix}/account/sessions/{id}` `G:/{prefix}/account/devices` (also mounted by OTERYN_ACCOUNT_MFA or OTERYN_ACCOUNT_CREDENTIALS) | Security email delivery also requires mail configuration | web_sessions, security_events, web_known_devices, passkey_ceremonies, game_login_tickets, accounts, outbox |
| `OTERYN_ADMIN_ANALYTICS_INGEST` | `P503@internal:/internal/v1/admin-analytics/page` `P503@internal:/internal/v1/admin-analytics/commit` `P503@internal:/internal/v1/admin-analytics/watermark` | — | admin_analytics.* (staging, snapshots, watermark and budgets) |
| `OTERYN_ADMIN_ANALYTICS_PRESENT` | `G:/admin/analytics` `G:/admin/analytics/data` `G:/admin/analytics/{analytics}` `G:/admin/analytics/{analytics}/data` | — | audit_log, web_rate_limits |
| `OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED` | — | — | Read-only. Enables the extended datasets on the existing staff charts and exports. |
| `OTERYN_ADMIN_COMMERCE`, `OTERYN_PREMIUM_ENABLED`, `OTERYN_REFUNDS_ENABLED`, `OTERYN_PAYMENTS_ENABLED`, `OTERYN_WALLET_ENABLED` | `G:/admin/commerce` `G:/admin/commerce/wallet` `G:/admin/commerce/reconciliation` `G:/admin/commerce/operation-status` `GP:/admin/commerce/reconcile` `P:/admin/commerce/{commerce_action}` `P:/admin/commerce/approvals/{id}` `P:/admin/commerce/cancellations/{id}` `P:/admin/commerce/reconciliation/{id}/resolve` `P:/admin/commerce/reconciliation/{id}/retry-top-up` | commerce.refund requires admin commerce, refunds and configured payments. Store service refunds require admin commerce, payments, wallet and the Store delivery exchange: `PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED` in testing or preproduction, valid internal identities with a DNS name for the Store peer, and the internal TLS listener. Without it a waiting request can only be cancelled. Payment reconciliation routes require admin commerce and payments. Top-up retries also require wallet. wallet.top_up requires payments and wallet. referrals.process applies premium only when premium is on. | commerce_operations, commerce_refunds, admin_approvals, audit_log, outbox, premium_ledger, premium_audit, premium_authority, wallet_accounts, wallet_adjustments, wallet_entries, wallet_operations, wallet_incoming_capacity, wallet_purchase_lots, wallet_lot_allocations, wallet_maturity_receipts, coin_debt_settlements, store_operations, store_fulfilment_units, payment_intents, payment_events, payment_reconciliation_runs, payment_reconciliation_discrepancies |
| `OTERYN_ADMIN_HOST_LIFECYCLE_ENABLED` | `GP:/{lang}/admin/console/host` `P:/{lang}/admin/console/host/step-up` `P@internal:/internal/v1/host-commands/pending` `P@internal:/internal/v1/host-commands/receipts` | — | Testing and pre-production only. Also required together: `OTERYN_ADMIN_HOST_LIFECYCLE_HOST_ID`, `_NODE_ID`, `_RELAY_SAN`, `_OPS_KEY_FILE`, `_OPS_KEY_ID`, `_OPS_KEY_NOT_BEFORE`, `_OPS_KEY_NOT_AFTER`, `_RECEIPT_PUBLIC_KEY`, `_RECEIPT_KEY_ID`, `_RECEIPT_KEY_NOT_BEFORE`, `_RECEIPT_KEY_NOT_AFTER`. Staff pages also require the staff panel. admin_host_lifecycle_hosts, admin_host_lifecycle_commands, admin_host_lifecycle_receipts, audit_log, web_sessions |
| `OTERYN_ADMIN_HOST_LIFECYCLE_TRANSITIONS_ENABLED` | — | — | No new routes. Off by default; needs `OTERYN_ADMIN_HOST_LIFECYCLE_ENABLED`, so testing and pre-production only. Adds `stop` and `restart` to the host page and its relay: a dry-run preview from the host, a step-up, the approval of another administrator and a typed node identifier. The page shows both as unavailable until a contract brings the drain receipt of the game. admin_host_lifecycle_commands, admin_host_lifecycle_previews, audit_log |
| `OTERYN_ADMIN_CONSOLE` | `G:/console` `GP:/console/dashboard` `GP:/console/worlds` `GP:/console/nodes` `GP:/console/database` `GP:/admin/console/players` `P:/admin/console/players/retry` `G:/admin/console/audit` `G:/admin/console/access` `G:/admin/console/approvals` | Approvals require the R4 control store or enabled commands with a configured signer. | admin_approvals, audit_log, admin_control_* |
| `OTERYN_ADMIN_PANEL`, `OTERYN_ADMIN_CONSOLE` | `GP:/admin/console/sanctions/confirm` | — | Staff-host password confirmation for sanction reviews, including session rotation and credential security events. |
| `OTERYN_ADMIN_CONSOLE`, `PORTAL_ADMIN_CONTROL_ENABLED` | `GP:/console/commands` `G:/console/commands/history` `GP:/console/commands/typed` `GP:/console/commands/step-up` `GP:/console/commands/{id}` `P:/console/commands/{id}/sudo` `GP:/console/integrity/commands` `GP:/{lang}/admin/console/characters/world-a/42` | Scheduled command dispatch requires a configured signer. | admin_control_scheduled_commands, admin_control_command_intents, admin_control_requests, admin_control_results, admin_control_step_up_attempts, audit_log |
| `OTERYN_ADMIN_CONSOLE`, `PORTAL_ADMIN_CONTROL_ENABLED` | `G:/{lang}/admin/console/approvals` `G:/admin/console/capabilities` | — | Phase-2 command inbox and capability readout. Decisions use the existing command receipt POST. |
| `OTERYN_ADMIN_CONSOLE` and `PORTAL_ADMIN_CONTROL_ENABLED` | `GP:/{lang}/admin/console/worlds/{id}/ops` `G:/admin/console/world-ops.js` | Existing agent command delivery | admin_control_command_intents, admin_control_requests, audit_log |
| `OTERYN_ADMIN_CONSOLE` + `PORTAL_ADMIN_CONTROL_ENABLED` | `GP:/{lang}/admin/console/worlds` `P:/{lang}/admin/console/worlds/drain` | Node drain also requires `PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS` and a live agent capability. | admin_control_*, audit_log |
| `OTERYN_ADMIN_CONSOLE`, `PORTAL_ADMIN_CONTROL_ENABLED` | `GP:/console/integrity` `GP:/console/integrity/cases/{id}` `G:/console/integrity/accounts/{id}` `GP:/console/integrity/watchlist` `P:/console/integrity/watchlist/{id}` | — | admin_integrity_cases, admin_integrity_case_entries, admin_integrity_watchlist, admin_integrity_mutation_receipts, audit_log |
| `OTERYN_ADMIN_CONSOLE`, `PORTAL_ADMIN_CONTROL_ENABLED` | `G:/console/integrity/alerts` `P:/console/integrity/alerts/{id}` `GP:/console/integrity/rules` `GP:/console/integrity/rules/{id}` `P:/console/integrity/rules/{id}/promote` `P:/console/integrity/rules/{id}/archive` | integrity.evaluate | admin_integrity_rules, admin_integrity_rule_versions, admin_integrity_evaluations, audit_log |
| `OTERYN_ADMIN_CONSOLE`, `PORTAL_ADMIN_CONTROL_ENABLED`, `OTERYN_ADMIN_INTEGRITY_FLAGS` | `G:/console/integrity/flags` `P:/console/integrity/flags/{id}` `P:/console/integrity/rules/{id}/demote` | integrity.evaluate records account flags only for active account rules with this flag on. | admin_integrity_account_flags, admin_integrity_mutation_receipts, admin_integrity_rule_versions, audit_log |
| `OTERYN_ADMIN_CONSOLE` | `GP:/console/reports/metrics` `GP:/console/reports/alerts` `GP:/console/reports/logs` `GP:/console/reports/gold_supply` `GP:/console/reports/gold_sources_sinks` `GP:/console/reports/item_supply_by_type` `GP:/console/reports/market_price_series` `GP:/console/reports/market_volume` `GP:/console/reports/npc_trade_flow` `GP:/console/reports/top_wealth` | Query dispatch also requires `PORTAL_ADMIN_CONTROL_ENABLED`, the operation allowlist, and a current agent. | admin_control_requests, audit_log |
| `OTERYN_ADMIN_CONSOLE` | `GP:/console/analytics/query-charts` `GP:/console/monitoring/alerts` `P:/console/monitoring/alerts/ack` `GP:/console/monitoring/logs` `G:/console/monitoring/logs.js` `GP:/console/monitoring/nodes` `G:/console/worlds/daily` `G:/console/worlds/events` | Active events stay unavailable until `GAME_AUTH_NATIVE_EVENT_INSTANCES_ENABLED` is on. Query dispatch also requires `PORTAL_ADMIN_CONTROL_ENABLED`, the operation allowlist, and a current agent. Alert acknowledgment uses the existing command workflow. | admin_control_requests, admin_control_command_intents, audit_log |
| `OTERYN_ADMIN_CONSOLE`, `PORTAL_ADMIN_ANALYTICS_OVERVIEW_ENABLED` | `GP:/console/analytics/overview` `G:/console/analytics/overview.css` | analytics.history keeps verified answers of open refreshes and applies retention. It never issues a query. A staff refresh also requires `PORTAL_ADMIN_CONTROL_ENABLED`, `analytics.query` in `PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS`, and a current agent. With the flag off, version 2 of `analytics.query` is refused and stored rows stay until the flag is on again. | admin_control_analytics_buckets, admin_control_analytics_refreshes, admin_control_analytics_refresh_items, admin_control_requests, audit_log |
| `OTERYN_ADMIN_CONTROL` | `GP:/admin/control/step-up` `~GP:/admin/control/approvals/{id}` | — | The portal serves step-up. Generic approvals require a router with target-specific authority and return 404 on the portal. admin_control_approvals, admin_control_previews, admin_control_requests, admin_control_step_up_attempts, audit_log |
| `OTERYN_ADMIN_DATA_BROWSER` | `GP:/admin/data` `G:/admin/data/{table}` `GP:/admin/data/{table}/row` `GP:/admin/data/{table}/insert` | — | Takes a mode. `read` serves the pages and refuses every POST and the insert form with 403. `write` also accepts changes to the tables that `crates/admin/src/data_browser/columns.txt` lists without the `[read-only]` mark. These hold content, forum and status texts, player lists, decks and private notes, and limits per account; tables for accounts, consent, tickets, reports, records, workflows and game projections carry the mark. Any other value, including `true`, is off. Password confirmation writes web_sessions, credential_security_events and web_rate_limits. A row change writes the chosen table, web_rate_limits and audit_log. Deleting a news item, event or announcement also removes its editorial_discovery row and event_translations; deleting a news item or a collection deck clears the reference in news_discussion_replies or collection_battles. Columns not listed in that file are masked and read-only. A table that is unlisted or marked `[read-only]` takes no edit, insert or delete in any mode; a `[read-only]` table still shows its listed columns. |
| `OTERYN_ADMIN_PRIVILEGED_GRANTS` | — | — | Off by default. Enables privileged role requests and independent approval in the staff panel, and one-time approval of the initial `security_admin` through `first-admin --approve-grant`. Requires `OTERYN_ADMIN_PANEL`. privileged_role_grants, account_roles, audit_log, web_sessions, account_mfa_tokens |
| `OTERYN_ADMIN_PANEL` | `G:/admin` `GP:/admin/roles` `G:/admin/pages` `GP:/admin/pages/rules/{lang}` `GP:/admin/news` `G:/admin/news/create` `G:/admin/news/{id}/edit` `PUD:/admin/news/{id}` `P:/admin/news/{id}/delete` `GP:/admin/events` `G:/admin/events/create` `G:/admin/events/{id}/edit` `PU:/admin/events/{id}` `PU:/admin/events/{id}/status` `GP:/admin/announcements` `G:/admin/announcements/create` `GP:/admin/announcements/{id}/edit` `GP:/admin/media` `G:/admin/media/{id}/content` `G:/admin/media/{id}/thumbnail` `PD:/admin/media/{id}` `P:/admin/media/{id}/delete` `G:/admin/wiki` `G:/admin/wiki/articles/create` `GP:/admin/wiki/articles` `G:/admin/wiki/articles/{id}/edit` `P:/admin/wiki/articles/{id}` `G:/admin/wiki/articles/{id}/revisions` `G:/admin/wiki/articles/{id}/preview/{lang}` `P:/admin/wiki/articles/{id}/revisions/{id}/restore` `P:/admin/wiki/articles/{id}/publish` `G:/admin/moderation/enforcement` `GP:/admin/moderation/enforcement/{id}` `P:/admin/moderation/enforcement/{id}/step-up` `G:/admin/moderation/enforcement/create` `G:/admin/moderation/enforcement/appeals` | — | account_roles, audit_log, pages, editorial_pages, editorial_page_revisions, news, events, announcements, media, media_references, wiki_* and support moderation records |
| `OTERYN_ADMIN_PANEL` | — | — | The one-time `first-admin` console command writes account_roles and audit_log and revokes browser credentials in web_sessions and account_mfa_tokens. |
| `OTERYN_ADMIN_PLAYERS`, `OTERYN_ADMIN_PLAYER_CHARACTERS` | `G:/admin/players` `GP:/admin/players/{id}` | — | accounts, player_notes, player_mfa_reset_requests, support_mfa_reset_evidence, audit_log, character_commands |
| `OTERYN_ATLAS_BESTIARY_ENABLED` | `G:/{lang}/atlas/bestiary/{id}` | — | Read-only bestiary |
| `OTERYN_ATLAS_DELIVERY_ENABLED`, `PORTAL_ATLAS_DELIVERY_ENABLED` | `G:/{lang}/atlas/delivery` `G:/atlas/delivery.css` | — | Read-only delivery map |
| `OTERYN_ATLAS_ENABLED`, `OTERYN_WORLD_ENABLED`, `PORTAL_WORLD_ENABLED` | `G:/{lang}/atlas` `G:/{lang}/atlas/7/0/0` `G:/atlas/tiles/{id}/0/0/0/0` | — | Read-only map and world data |
| `OTERYN_ATLAS_SPAWNS_ENABLED` | `G:/atlas/spawns-text/{lang}` `G:/atlas/spawns` `GP:/atlas/private-markers` `D:/atlas/private-markers/{id}` `P:/atlas/map-reports` | — | atlas_private_markers, atlas_map_reports |
| `OTERYN_BAZAAR_ENABLED` | `G503:/{lang}/bazaar` `G503:/{lang}/bazaar/{id}` `G:/{lang}/bazaar/stats` `G:/{lang}/bazaar/stats/compare` `G:/{lang}/bazaar/stats/estimate` `G:/{lang}/bazaar/discovery` `P405:/{lang}/bazaar/discovery` `G503:/{lang}/account/bazaar` `G503:/{lang}/account/bazaar/sell` `P405:/{lang}/account/bazaar/sell` `G:/{lang}/account/bazaar/payout.js` `P:/{lang}/account/bazaar/{id}/bids` `P:/{lang}/account/bazaar/{id}/control` `GP503:/{lang}/bazaar/items` `G503:/{lang}/bazaar/items/new` `G503:/{lang}/bazaar/items/{id}` `P503:/{lang}/bazaar/items/{id}/{bazaar_action}` `P503@internal:/internal/v1/bazaar/{bazaar_wire}` `P@bazaar:/internal/v1/bazaar/{bazaar_wire}` `~P@internal:/internal/v1/game-events` `P@bazaar:/internal/v1/game-events` | When disabled, bazaar.authority stops and the shared private listener returns an empty 503 on the six Bazaar routes. | bazaar_*, character_commands, character_restore_locks, wallet_accounts, wallet_entries, wallet_incoming_capacity, wallet_operations |
| `OTERYN_BAZAAR_LISTING_DEPOSIT_TC`, `OTERYN_BAZAAR_FREE_FIRST_LISTING` | — | — | Coin listing deposit defaults to 50. The first listing is free by default. bazaar_*, wallet_entries, wallet_operations |
| `OTERYN_BAZAAR_MODERATION`, `OTERYN_BAZAAR_PROFILES`, `OTERYN_BAZAAR_PROMOTIONS` | `G:/{lang}/bazaar/sellers/{id}` `GP:/{lang}/account/bazaar/{id}/report` `GP:/{lang}/account/bazaar/{id}/promote` `GP:/admin/{lang}/bazaar` | All routes require the Bazaar runtime and moderation. Seller profiles also require the profiles flag, and answer not found unless character profiles and their projection are enabled and every public fact is current. Promotion routes require the promotions flag; checkout is refused unless the Wallet is enabled. | bazaar_reports, bazaar_promotions, bazaar_fee_revisions, bazaar_invalidation_requests, bazaar_item_restrictions, bazaar_moderation_holds, bazaar_moderation_outbox, wallet_accounts, wallet_operations, wallet_entries, audit_log |
| `OTERYN_BAZAAR_TIBIA_FUNDING`, `OTERYN_BAZAAR_PAYMENT_WINDOW_HOURS` | — | The Bazaar worker preserves the funding rule and stored deadlines for already marked auctions. | Funding is off by default and requires `OTERYN_BAZAAR_ENABLED`. The payment window defaults to 72 elapsed hours from the marked auction’s end. bazaar_*, wallet_bazaar_reserve_sources, wallet_bazaar_sale_allocations, wallet_entries |
| `OTERYN_CHARACTER_CREATE_WEB_ENABLED`, `OTERYN_CHARACTER_COMMANDS_ENABLED`, `OTERYN_CHARACTER_COMMAND_CREATE_ENABLED`, `OTERYN_CHARACTER_CREATE_VOCATIONLESS_ENABLED` | `GP:/{lang}/account/characters/new` `G:/{lang}/account/characters/requests/{id}` `G:/{lang}/account/characters/suggest` | — | character_commands, character_create_web_limits, character_creation_policies |
| `OTERYN_CHARACTER_PROFILES_ENABLED` | `GPU:/{lang}/account/characters/{name}/profile` `GPU:/account/characters/{name}/profile` | — | character_profiles, character_profile_events, accounts |
| `OTERYN_CHARACTER_NAMELOCK_RENAME_ENABLED` | Existing owner rename form, after verified result replay and a Game baseline | — | character_namelocks, character_service_orders |
| `OTERYN_CHARACTER_SERVICES_ENABLED`, `OTERYN_CHARACTER_SERVICES_SCHEDULE_ENABLED`, `OTERYN_CHARACTER_SERVICES_CANCEL_ENABLED`, `OTERYN_CHARACTER_SERVICES_RENAME_ENABLED`, `OTERYN_CHARACTER_SERVICES_PROJECTION_ENABLED`, `OTERYN_CHARACTER_SERVICES_EXCHANGE_ENABLED`, `OTERYN_CHARACTER_SERVICES_SEX_CHANGE_ENABLED`, `OTERYN_CHARACTER_SERVICES_WORLD_TRANSFER_ENABLED` | `GP:/{lang}/account/characters/{id}/services` | — | character_commands, character_restore_queue, character_placement_requests, character_placement_orders, character_service_orders, character_service_states, wallet_reservations |
| `OTERYN_COIN_MATURITY_ENABLED`, `OTERYN_COIN_MATURITY_METHOD_HOLDS`, `OTERYN_COIN_MATURITY_TRUST_AGE_DAYS`, `OTERYN_COIN_MATURITY_TRUST_PURCHASES` | — | — | Off by default. Maturity records purchase lots and enforces source eligibility in Wallet debits and reserves. The method map defaults to empty, with trust thresholds of 90 days and 3 purchases. wallet_purchase_lots, wallet_lot_allocations, wallet_maturity_receipts |
| `OTERYN_COIN_OP_AUTH_ENABLED`, `OTERYN_COIN_OP_AUTH_THRESHOLD` | `P:/{lang}/shop/authorize-auction/{id}` | — | Off by default. Binds one-use authorization to eligible outgoing browser transfers, Bazaar bids and payments, and Store grants. The step-up amount threshold defaults to 100 coins. Turning the flag off preserves existing operation bindings, scoped bids and scoped winner payment windows. Store still serves confirmation for these windows. Automatic additional funding requires consistent winning evidence and a current generation for scoped bids. wallet_op_authorizations, outbox |
| `OTERYN_COINS_V2_WIRE` | `P503@internal:/internal/v2/coins/transfers` `P503@internal:/internal/v2/coins/market/offers` `P503@internal:/internal/v2/coins/market/settlements` `P503@internal:/internal/v2/coins/market/cancellations` `G503@internal:/internal/v2/coins/operations/{id}` `G503@internal:/internal/v2/coins/accounts/{id}/balance` `G503@internal:/internal/v2/coins/accounts/{id}/history` `P503@internal:/internal/v2/coins/intents` `G503@internal:/internal/v2/coins/market/inventory` `P503@internal:/internal/v2/coins/market/inventory/gold-intent` `P503@internal:/internal/v2/coins/market/inventory/reserve-take` `P503@internal:/internal/v2/coins/market/inventory/gold-outcome` `P503@internal:/internal/v2/coins/market/inventory/fence` `P503@internal:/internal/v2/coins/market/inventory/reopen` `P503@internal:/internal/v2/coins/market/inventory/no-settlement` `P503@internal:/internal/v2/coins/market/inventory/reverse` | — | Off by default. Selects the maturity-aware coin protocol in the v2 router, including native OAuth intent issuance and market recovery for the provisioned publisher. Requires a valid `PORTAL_GAME_COINS_IDENTITIES` mTLS peer map. Also fences new legacy outgoing coin operations while enabled. wallet_coin_wire_intents, wallet_coin_wire_operations, wallet_operations, wallet_purchase_lots, wallet_lot_allocations, wallet_market_inventory, wallet_market_take_admissions, wallet_market_gold_evidence, wallet_market_checkpoints, wallet_market_fences, wallet_market_scopes, wallet_market_commits, wallet_market_dispositions |
| `OTERYN_COLLECTION_ENABLED`, `OTERYN_COLLECTION_JOURNAL_READ_ENABLED` | `G:/{lang}/collection` `G:/{lang}/collection/{id}` `P:/{lang}/collection/{id}/decks` `G:/{lang}/collection/{id}/cards/{id}/image` `P:/{lang}/collection/decks/{id}/battle` `GP:/{lang}/collection/battles/{id}` `P:/{lang}/collection/battles/{id}/forfeit` `P:/{lang}/collection/decks/{id}/delete` | — | collection_battles, collection_cards, collection_decks |
| `OTERYN_COLLECTION_PVP_ENABLED`, `OTERYN_COLLECTION_SETS_ENABLED` | `GP:/{lang}/collection-pvp` | — | collection_pvp_battles, collection_pvp_entries, collection_pvp_purchases, collection_pvp_tournaments |
| `OTERYN_COLLECTION_SETS_ENABLED`, `OTERYN_ADMIN_PANEL` | `P:/admin/collection/fixed-sets` | — | Requires world data. collection_pvp_sets, audit_log |
| `OTERYN_DAILY_PUZZLES_ENABLED` | `P:/admin/puzzles/publish` | — | Requires world data and staff authorization. puzzles_daily, audit_log |
| `OTERYN_DAILY_PUZZLES_ENABLED` | `G:/{lang}/puzzles` `P:/{lang}/puzzles/{id}/answer` `G:/{lang}/puzzles/{id}/image` | — | puzzles_daily, puzzles_answers, puzzles_streaks |
| `OTERYN_DAILY_PUZZLES_ENABLED`, `OTERYN_ADMIN_PANEL`, `OTERYN_WORLD_ENABLED`, `PORTAL_WORLD_ENABLED` | `P:/admin/puzzles/publish` | — | puzzles_daily, audit_log |
| `OTERYN_DOWNLOADS_ENABLED` | `G:/{lang}/download/stable` `G:/{lang}/download/beta` `G:/{lang}/download/linux` `G:/{lang}/download/macos` `G:/{lang}/download/windows` `G:/updates/stable/metadata/root.json` `G:/updates/stable/policy-v1.json` `G:/updates/stable/targets/client.zip` | — | CLI and staff publication write client_channels and client_releases. |
| `OTERYN_ADMIN_PANEL` | `GP:/admin/downloads` | — | Staff history and publication. POST counts against web_rate_limits. See [download publication](#download-publication). |
| `OTERYN_IP_BANS_ENABLED` | `GP:/{lang}/admin/console/ip-bans` `P:/{lang}/admin/console/ip-bans/step-up` `P503@internal:/internal/v2/support/enforcement-commands/stream/read` `P503@internal:/internal/v2/support/enforcement-commands/commands/read` `P503@internal:/internal/v2/support/enforcement-commands/reconcile/read` `P503@internal:/internal/v2/support/enforcement-commands/results` | support.ip-bans.expire | Off by default. Staff pages also require `OTERYN_ADMIN_PANEL` and `OTERYN_ADMIN_CONSOLE`; the internal routes also require `OTERYN_IP_BANS_READER_IDENTITY` and `OTERYN_IP_BANS_RESULTS_IDENTITY`. Records decisions only: a ban has no effect until the game confirms it. ip_bans, ip_ban_commands, ip_ban_results, ip_ban_counter, audit_log, web_sessions |
| `OTERYN_JOURNAL_REPORTS_ENABLED` | `G503:/{lang}/account/journal/reports` `GP503:/{lang}/account/journal/reports/notes` `G503:/{lang}/account/journal/reports/notes/export` `P503:/{lang}/account/journal/reports/email` | — | pd_report_notes, pd_report_preferences, pd_report_deliveries |
| `OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY` | — | Registers journal.weekly-email.schedule and journal.weekly-email.deliver only with mode `smtp`, journal reports enabled and mail configured. | Off by default. The opt-in form and new opt-ins also need a worker running both jobs against the same portal database; reports and authenticated opt-outs remain available. The worker advertises readiness on a dedicated PostgreSQL session, which expires after two minutes of inactivity. Sends opted-in accounts their weekly journal report. pd_report_preferences, pd_report_deliveries, outbox |
| `OTERYN_LCFA_ENABLED` | `~P@internal:/internal/v1/game-auth/native-account-characters` `P@closure:/internal/v1/game-auth/native-account-characters` `~P@internal:/internal/v1/game-auth/native-account-characters/watermark` `P@closure:/internal/v1/game-auth/native-account-characters/watermark` | — | account_character_feed, account_character_publisher_limits, account_character_snapshots, account_characters |
| `OTERYN_LEAGUE_ENABLED` | `G:/{lang}/league` `~P@internal:/internal/v1/game-public/world-event-outcome` `P@league:/internal/v1/game-public/world-event-outcome` `~P@internal:/internal/v1/game-public/guild-season` `P@league:/internal/v1/game-public/guild-season` `~P@internal:/internal/v1/game-public/league-watermark` `P@league:/internal/v1/game-public/league-watermark` | league.ingest and the dedicated TLS listener stop when disabled. league.retention stays on. | league_audit, league_event_questions, league_feed_inbox, league_feed_requests, league_feed_state, league_feed_withdrawals, league_occurrences, league_receipts, league_subjects |
| `OTERYN_NAME_LOCK_STREAM_ENABLED` | `GP:/{lang}/admin/console/name-locks` `P:/{lang}/admin/console/name-locks/step-up` `P503@internal:/internal/v1/support/character-name-locks/stream/read` | — | Off by default. Staff pages also require `OTERYN_ADMIN_PANEL` and `OTERYN_ADMIN_CONSOLE`; the internal route also requires `OTERYN_NAME_LOCK_STREAM_IDENTITY`. Records decisions for the game to read. A committed rename lifts existing locks whether the flag is on or off. character_namelocks, character_name_lock_revisions, audit_log, web_sessions |
| `OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED` | `P503:/api/v1/game-auth/device-sessions` `P503:/api/v1/game-auth/device-sessions/native-characters` `P503:/api/v1/game-auth/device-sessions/tickets` `P503:/api/v1/game-auth/device-sessions/revoke` | — | device_sessions, device_session_credentials, device_session_source_limits, oauth_token_families, game_login_tickets |
| `OTERYN_NOTIFY_MONEY_EVENTS` | — | notify.money-events queues Wallet, Bazaar and sandbox payment notices only when enabled. Off by default. | notifications, email_outbox, outbox |
| `OTERYN_NOTIFY_UNSUBSCRIBE_KEY` | `GPO:/{lang}/unsubscribe` | notify.email requires shared mail configuration | account_notification_prefs |
| Account notification preferences | `G200:/{lang}/account/notifications` `P403:/{lang}/account/notifications` (missing CSRF) | — | The preferences remain available independently of mail delivery. A CSRF refusal writes nothing. |
| `OTERYN_PENDING_SIGNUP_EMAIL_CORRECTION_ENABLED` | `G:/{prefix}/verify-email/correct` `P503:/{prefix}/verify-email/correct` | Correction submissions return 503 when delivery is unavailable. | accounts, account_email_tokens, account_password_resets, web_rate_limits, outbox |
| `OTERYN_PLAYERDATA_JOURNAL_EXPORT_ENABLED` | — | — | Adds read-only journal sections to the existing account export when `OTERYN_ACCOUNT_EXPORT_ENABLED` is on. |
| `OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED`, `OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED` | `G503:/{prefix}/account/game-logins` | cleanup.game-logins stays on | Read-only browser surface. The worker purges pd_game_logins. |
| `OTERYN_PLAYERDATA_HUNTS_READ` | `G503:/{lang}/account/hunts` `G503:/{lang}/account/hunts/compare` `G503:/{lang}/account/hunts/journal/{id}` `G503:/{lang}/account/hunts/{id}` `GP503:/{lang}/account/hunts/{id}/share` `G:/static/playerdata/hunts.css` | — | pd_hunt_access, pd_hunt_sessions |
| `OTERYN_PLAYERDATA_PLACES_AGGREGATE` | `G503:/{lang}/atlas/places` `GP503:/{lang}/atlas/places/participation` | cleanup.hunting-places stays on | pd_places_preferences, pd_places_sessions, pd_places_replay_fences |
| `OTERYN_PREMIUM_SCROLL_GRANTS_ENABLED` | `P503@internal:/internal/v1/products-entitlements/premium-scroll-grants` | — | Off by default. Also requires `OTERYN_PREMIUM_ENABLED=true` and `OTERYN_PREMIUM_SCROLL_GRANTS_IDENTITY`. Stores one final decision for each used scroll and grants its days in the same transaction. premium_scroll_grants, premium_authority, premium_ledger, premium_audit |
| `OTERYN_REPORTS_ENABLED` | `GP:/{lang}/support/reports` `G:/{lang}/support/reports/create` `G:/{lang}/support/reports/{id}` `GP:/admin/moderation/reports/{id}` `G:/admin/moderation/reports` | — | player_reports, player_report_submission_limits, web_sessions, audit_log |
| `OTERYN_RETENTION_ARCHIVE_ENABLED` | — | identity.retention-archive runs hourly only when enabled. Without a valid `OTERYN_RETENTION_ARCHIVE_KEY` it purges expired copies and removes no source data. | Off by default. retention_archive, account_email_change_mail, account_email_changes, player_reports |
| `OTERYN_SEASON_PASS_ENABLED` | `G:/{lang}/pass` `P:/{lang}/pass/{id}/buy` `P:/{lang}/pass/{id}/claim` | — | pass_challenge_progress, pass_challenges, pass_claims, pass_events, pass_progress, pass_rewards, pass_seasons |
| `OTERYN_SEASON_PASS_ENABLED`, `OTERYN_ADMIN_PANEL` | `GP:/{lang}/admin/pass/operator` | — | Staff publication requires both flags, staff-host access, MFA and events.publish. A season with Premium rewards also requires products.premium.manage. pass_seasons, pass_challenges, pass_rewards, audit_log |
| `OTERYN_SEASON_PASS_REWARDS_ENABLED` | — | — | Premium-day reward claims, and with them season publication and paid-track sales, also require `OTERYN_SEASON_PASS_ENABLED=true`, `OTERYN_PREMIUM_ENABLED=true` and `OTERYN_ENV=testing`. pass_claims, premium_authority, premium_ledger, premium_audit |
| `OTERYN_SEASON_PASS_WALLET_ENABLED` | — | — | The pass buy action also requires `OTERYN_SEASON_PASS_ENABLED=true`, `OTERYN_SEASON_PASS_REWARDS_ENABLED=true` and `OTERYN_ENV=testing`. pass_progress, wallet_operations, wallet_entries, wallet_adjustments, audit_log |
| `OTERYN_SECURITY_WIZARD_ENABLED` | `G:/{lang}/account/security/wizard` | — | Read-only wizard |
| `OTERYN_SHOP_ENABLED`, `OTERYN_SHOP_TOP_UPS_ENABLED`, `OTERYN_SHOP_TRANSFERS_ENABLED`, `OTERYN_WALLET_ENABLED` | `GP:/{lang}/shop` `GP:/{lang}/shop/coins` `G:/{lang}/shop/history` `GP:/{lang}/shop/transfer` | wallet.top_up requires payments and wallet | store_orders, store_order_lines, store_operations, store_fulfilment_units, store_purchase_requests, store_wire_limits, wallet_accounts, wallet_entries, wallet_operations, wallet_transfers, payment_intents, outbox |
| `OTERYN_SHOP_TEST_PAYMENTS_ENABLED`, `OTERYN_PAYMENTS_ENABLED` | `GP:/{lang}/shop/test-checkout/{id}` `P:/__test/payments/webhook` | — | store_web_topups, payment_intents, payment_events, invoices, wallet_accounts, outbox |
| `OTERYN_STORE_CODES_ENABLED` | `GP:/{lang}/admin/store/codes` `P:/{lang}/shop/codes/redeem` | — | code_batches, code_game_commands, code_redemptions, gift_codes, wallet_entries, audit_log |
| `OTERYN_STORE_CODES_ENABLED` | `GP:/{lang}/shop/codes` | — | web_sessions, web_rate_limits, code_redemptions, wallet_entries, premium_ledger, audit_log |
| `OTERYN_SUPPORT_TICKETS` | `GP:/{lang}/support/tickets` `G:/{lang}/support/tickets/create` `G:/{lang}/support/tickets/{id}` `P:/{lang}/support/tickets/{id}/read` `P:/{lang}/support/tickets/{id}/reply` `PU:/{lang}/support/tickets/{id}/status` `G:/admin/support/tickets` `GP:/admin/support/tickets/{id}` `G:/{lang}/admin/support/tickets` `G:/{lang}/admin/support/tickets/{id}` `P:/{lang}/admin/support/tickets/{id}/reply` `PU:/{lang}/admin/support/tickets/{id}/status` | cleanup.support-tickets stays on | tickets, ticket_messages, notifications, web_sessions, audit_log, outbox |
| `OTERYN_WALLET_SENSITIVE_HOLD_HOURS` | — | Also used by notify.money-events. | The outgoing-wallet hold following sensitive credential changes defaults to 24 hours. Set to 0 to disable the timed hold. |
| `OTERYN_WORLD_ADMIN` | `GP:/admin/world` | — | world_active_version, world_admin_names, world_visibility, audit_log |
| `OTERYN_WORLD_CATALOG_PUBLICATION_ENABLED` | `G:/{lang}/wiki/items` `G:/{lang}/wiki/items/{name}` | — | world_catalog_publication, world_catalog_retired_epochs, world_catalog_retired_snapshots, world_entities, world_versions. A separately configured source can stage inactive candidates. |
| `OTERYN_WORLD_CATALOG_PUSH_ENABLED` | `P@internal:/internal/v1/world-catalog/publications` | — | world_content_deployments, world_catalog_candidates, world_catalog_records, world_catalog_review_coverage, world_catalog_publication, world_catalog_retired_epochs, world_catalog_retired_snapshots, world_catalog_versions, world_entities, world_versions, audit_log. Testing and pre-production only. |
| `PANEL_PREMIUM_PAYMENTS` | `G:/{lang}/panel/premium` `G:/{lang}/panel/payments` `G:/{lang}/panel/payments/statement` `G:/{lang}/panel/payments/receipts/{id}` | — | Read-only payment and premium views, sandbox receipt download and owner-scoped ticket prefill with `OTERYN_SUPPORT_TICKETS` |
| `PLAYERDATA_G10_ITEMS_ENABLED`, `PLAYERDATA_G10_HISTORY_ENABLED` | `G:/{lang}/panel/items/test/{name}` `G:/{lang}/panel/history/test/bank` `G:/{lang}/panel/history/test/items/{name}` | — | Read-only journal panels |
| `PORTAL_ACCOUNT_CLOSURE_ENABLED`, `PORTAL_ACCOUNT_TERMINATION_ENABLED` | `G:/{lang}/account/privacy/delete` `P405:/{lang}/account/privacy/delete` `P:/{lang}/account/privacy/delete/cancel` `~P@internal:/internal/v1/game-auth/account-closure/lifecycle/read` `P@closure:/internal/v1/game-auth/account-closure/lifecycle/read` `~P@internal:/internal/v1/game-auth/account-closure` `P@closure:/internal/v1/game-auth/account-closure` `~P@internal:/internal/v1/game-auth/account-closure/watermark` `P@closure:/internal/v1/game-auth/account-closure/watermark` | identity.finalize-terminations and identity.account-closure-audit stay on. The dedicated closure listener requires closure. | account_terminations, account_termination_events, accounts, tickets, web_sessions, account credential tables, plat3_closure_* |
| `PORTAL_ADMIN_CONTROL_ENABLED` | `P@internal:/internal/v1/admin-control/{agent_op}` | admin.control.expire also compacts delivery evidence while dispositions are off. | admin_control_*, analytics_cache, audit_log |
| `PORTAL_ADMIN_CONTROL_ENABLED`, `PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED` | `P@internal:/internal/v1/admin-control/delivery-dispositions` `P@internal:/internal/v1/admin-control/delivery-evidence` | — | admin_control_*, audit_log |
| `OTERYN_ADMIN_CONSOLE`, `PORTAL_ADMIN_CONTROL_ENABLED`, `PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED` | `P:/console/commands/{id}/authorize-recovery` `P:/console/commands/{id}/authorize-replay` | — | admin_control_*, web_sessions, audit_log |
| `PORTAL_CALCULATORS_ENABLED` | `G:/{lang}/wiki/calculators` | — | Read-only calculators |
| `PORTAL_CHARACTER_COMMANDS_ENABLED`, `PORTAL_GAME_RESTORE_NOTICE_ENABLED` | `P503@internal:/internal/v1/game-auth/character-commands/{character_op}` `P503@internal:/internal/v1/game-auth/character-commands/world-policy` `P@closure:/internal/v1/game-auth/character-commands/{character_op}` `P@bazaar:/internal/v1/game-auth/character-commands/receipt` `P503@internal:/internal/v1/game-auth/game-restore/notice` | — | character_commands, character_creation_policies, character_restore_notices, character_restore_queue, character_restore_reopens |
| `PORTAL_CHARACTER_SERVICES_EXCHANGE_ENABLED`, `PORTAL_CHARACTER_SERVICES_PROJECTION_ENABLED` | `P503@internal:/internal/v2/game-auth/character-commands/{character_op}` `P503@internal:/internal/v2/game-auth/character-services/state` `P503@internal:/internal/v2/game-auth/character-services/watermark` | — | account_character_feed, character_commands, character_restore_queue, character_service_feed, character_placement_requests, character_placement_orders, character_service_orders, character_service_states, wallet_reservations |
| `PORTAL_CHARACTER_STATS_ENABLED`, `PORTAL_GROWTH_RANKINGS_ENABLED`, `PORTAL_GUILD_STATS_ENABLED`, `PORTAL_WORLD_STATS_ENABLED` | `G:/{lang}/stats/characters/{id}/{stats_tab}` `G:/{lang}/stats/compare` `G:/{lang}/stats/rankings/level` `G:/{prefix}/stats/guilds` `G:/{prefix}/stats/world` | — | Read-only statistics pages |
| `PORTAL_COIN_MARKET_ENABLED`, `PORTAL_COIN_TRANSFERS_ENABLED` | `P503@internal:/internal/v1/coins/transfers` `P503@internal:/internal/v1/coins/market/offers` `P503@internal:/internal/v1/coins/market/settlements` `P503@internal:/internal/v1/coins/market/cancellations` `G503@internal:/internal/v1/coins/operations/{id}` `G503@internal:/internal/v1/coins/accounts/{id}/balance` `G503@internal:/internal/v1/coins/accounts/{id}/history` | — | wallet_accounts, wallet_entries, wallet_incoming_capacity, wallet_operations, wallet_reservations, wallet_transfers |
| `PORTAL_COIN_PURCHASES_ENABLED` | `G503:/api/v1/native-account/coin-purchases/catalogue` `H405:/api/v1/native-account/coin-purchases/catalogue` `G503:/api/v1/native-account/coin-purchases/balance` `GP503:/api/v1/native-account/coin-purchases/orders` `G503:/api/v1/native-account/coin-purchases/requests/{id}` `GPS503:/native-account/coin-checkout/{id}` | — | coin_purchase_orders, coin_purchase_quotes, coin_purchase_holds, coin_purchase_hold_releases, coin_purchase_reversals, payment_intents, payment_events, invoices, wallet_accounts, audit_log |
| `PORTAL_COIN_PURCHASES_ENABLED` | `P503:/api/v1/native-account/coin-purchases/requests/{id}/reconcile` | — | coin_purchase_orders, payment_intents, payment_events, invoices, wallet_accounts, audit_log |
| `PORTAL_DEATHS_ENABLED`, `PORTAL_DEATHS_V2_INGEST_ENABLED` | `G:/{prefix}/deaths` `G:/{prefix}/characters/{name}/deaths` `P503@internal:/internal/v2/game-public/character-deaths` `P503@internal:/internal/v2/game-public/watermark` | cleanup.deaths stays on | public_deaths_v2, public_deaths_v2_occurrences, public_deaths_v2_watermark, public_projection_state |
| `PORTAL_G4_ACHIEVEMENTS_INGEST_ENABLED`, `PORTAL_G4_EQUIPMENT_INGEST_ENABLED`, `PORTAL_G4_OUTFIT_INGEST_ENABLED`, `PORTAL_G4_SKILLS_INGEST_ENABLED` | `P503@internal:/internal/v2/game-public/{g4_family}` `P503@internal:/internal/v2/game-public/watermark` | — | public_character_families_v2, public_character_families_v2_watermarks, public_projection_state |
| `PORTAL_G4_ACHIEVEMENTS_SERVING_ENABLED`, `PORTAL_G4_EQUIPMENT_SERVING_ENABLED`, `PORTAL_G4_OUTFIT_SERVING_ENABLED`, `PORTAL_G4_SKILLS_SERVING_ENABLED` | `G:/{prefix}/characters/{name}/skills` `G:/{prefix}/account/characters/{name}/{g4_tab}` `~G:/{prefix}/account/characters/{name}/skills` | — | Read-only character views |
| `PORTAL_G4_PUBLIC_SERVING_QUALIFIED` | — | — | Off by default. Opts qualified G-4 projection families into public presentation with their existing projection and family flags. Disposable testing sample data uses its own opt-in. |
| `PORTAL_GAME_ENFORCEMENT_ENABLED` | `P503@internal:/internal/v1/support/enforcement-commands/stream/read` `P503@internal:/internal/v1/support/enforcement-commands/commands/read` `P503@internal:/internal/v1/support/enforcement-commands/reconcile/read` `P503@internal:/internal/v1/support/enforcement-commands/results` | — | support_enforcement_commands, support_enforcement_counter, support_enforcement_results |
| `PORTAL_GAME_TICKETS_ENABLED` | `G:/v1/client/directory` `P401:/api/v1/game-auth/tickets` `G503:/api/v1/game-auth/native-characters` | cleanup.game-ticket-budgets stays on | game_login_tickets, game_ticket_budgets |
| `PORTAL_GUILDS_ENABLED`, `PORTAL_GUILDS_INGEST_ENABLED` | `G:/{prefix}/guilds` `G:/{prefix}/guilds/{name}` `P503@internal:/internal/v2/game-public/guild` `P503@internal:/internal/v2/game-public/watermark` | — | public_snapshots, public_projection_state |
| `PORTAL_HIRELINGS_ENABLED` | `G:/{lang}/panel/hirelings` | — | Read-only hireling panel |
| `PORTAL_HOUSES_INGEST_ENABLED`, `PORTAL_HOUSES_SERVING_ENABLED` | `G:/{prefix}/houses` `G:/{prefix}/houses/{name}` `P503@internal:/internal/v2/game-public/house` `P503@internal:/internal/v2/game-public/watermark` | — | public_houses_v2, public_houses_v2_watermark, public_projection_state |
| `PORTAL_NATIVE_ADMISSIONS_ENABLED`, `PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED`, `PORTAL_NATIVE_PROTOCOL3_ENABLED`, `PORTAL_NATIVE_RECOVERY_ENABLED` | `P503@admission:/internal/v1/game-auth/native-admissions` `P503@admission:/internal/v1/game-auth/native-recoveries` `P503@admission:/internal/v1/game-auth/native-recoveries/revoke` | — | game_login_tickets, native_admission_budgets, native_admissions, native_play_generations, native_recoveries, native_recovery_handles |
| `PORTAL_NATIVE_LOGIN_CHALLENGE` | `GP:/oauth/challenge` | cleanup.native-login-challenge stays on. JSON policy: only an absent value is off; malformed JSON is on and refusing. Also needs `PORTAL_OAUTH_CONFIG`. | native_login_challenge_counters, native_login_challenges, oauth_security_events, oauth_authorization_codes, oauth_token_families, oauth_tokens |
| `PORTAL_OAUTH_CONFIG` | `GP:/oauth/authorize` `P:/oauth/token` | — | oauth_authorization_codes, oauth_security_events, oauth_token_families, oauth_tokens, web_sessions |
| `PORTAL_ONLINE_ENABLED`, `PORTAL_WORLDS_ENABLED` | `G:/{prefix}/online` `G:/{prefix}/worlds` `G:/api/v1/worlds` | — | Read-only world and online views |
| `PORTAL_PARTY_ENABLED` | `GP:/{lang}/party` `P:/{lang}/party/{id}/report` `P:/{lang}/party/{id}/remove` `G:/admin/{lang}/party` `P:/admin/{lang}/party/{id}/moderate` | — | pd_party_posts, pd_party_reports |
| `OTERYN_STRIPE_DISPUTE_REINSTATEMENT_ENABLED` | — | Default off. Verified wins are recorded; retiring a matching pre-credit loss or compensating an eligible clawback requires this flag. | stripe_dispute_reinstatements, stripe_dispute_credit_compensations, coin_reversal_compensations, wallet_accounts, wallet_entries, wallet_operations, wallet_purchase_lots, wallet_maturity_receipts, coin_purchase_orders, payment_intents, audit_log |
| `OTERYN_STRIPE_ENABLED` | `G503:/api/v1/native-account/coin-purchases/catalogue` `H405:/api/v1/native-account/coin-purchases/catalogue` `G503:/api/v1/native-account/coin-purchases/balance` `GP503:/api/v1/native-account/coin-purchases/orders` `G503:/api/v1/native-account/coin-purchases/requests/{id}` `P503:/api/v1/native-account/coin-purchases/requests/{id}/reconcile` `GPS503:/native-account/coin-checkout/{id}` `P503:/api/v1/payments/provider-webhook` | — | stripe_checkouts, stripe_events, coin_purchase_orders, coin_purchase_quotes, coin_purchase_holds, coin_purchase_reversals, payment_intents, payment_events, invoices, wallet_accounts, wallet_purchase_lots, audit_log |
| `PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED` | `P503:/api/v1/payments/provider-webhook` | — | Sandbox requires coin purchases and a current signing secret, with optional previous secret during rotation (32–1024 bytes each). payment_provider_webhook_events, payment_events, payment_intents, invoices, wallet_accounts, audit_log, outbox |
| `PORTAL_PLAYERDATA_G10_INGEST_ENABLED`, `PORTAL_PLAYERDATA_G9_INGEST_ENABLED`, `PORTAL_PLAYERDATA_G9_REPLAY_COMMANDS_ENABLED`, `PORTAL_PLAYERDATA_PROGRESS_INGEST_ENABLED` | `P503@internal:/internal/v1/playerdata/journal/records` `P503@internal:/internal/v1/playerdata/journal/cursor` `P503@internal:/internal/v1/playerdata/progress/record` `P503@internal:/internal/v1/playerdata/progress/watermark` `P503@internal:/internal/v1/playerdata/journal/commands/{character_op}` | cleanup.journal-payloads stays on | pd_records, pd_streams, pd_conflicts, pd_g9_*, pd_t76_*, pd_t78_*, pd_bank_continuations, pd_item_heads, audit_log |
| `PORTAL_PUBLIC_PROFILE_DETAILS_ENABLED` | — | — | Read-only details on existing public profiles, subject to the projection and privacy gates. |
| `PORTAL_PUBLIC_PROFILES_ENABLED`, `PORTAL_PUBLIC_RANKINGS_ENABLED` | `G:/{lang}/characters` `G:/{lang}/characters/{name}` `G:/{lang}/rankings/{ranking}` | — | Read-only profile and ranking views |
| `PORTAL_PUBLIC_PROJECTIONS_ENABLED` | `P503@internal:/internal/v1/game-public/{projection}` `P503@internal:/internal/v2/game-public/watermark` | — | public_snapshots, public_projection_state, public_projection_conflicts, community_ingest_budgets |
| `PORTAL_REFERRALS_ENABLED` | `GP:/{lang}/account/referrals` `GP:/{lang}/referrals/{id}` | referrals.process | referral_activity, referral_links, referral_invitations, referral_campaign_invitations, referral_campaign_rewards, referral_email_invitations, referral_email_attempts, premium_ledger, web_sessions |
| `PORTAL_SANCTION_EXPORT_ENABLED`, `PORTAL_SECURITY_REVOCATION_EXPORT_ENABLED` | `P503@internal:/internal/v1/support/sanctions/stream/read` `P503@internal:/internal/v1/identity/security-revocations/stream/read` | — | Read-only streams |
| `PORTAL_STATS_ENABLED` | — | stats.poll requires statistics. stats.death-retention and stats.world-sample-retention stay on. | stats_character_daily, stats_character_events, stats_world_samples, stats_world_daily, stats_projection_cursors |
| `PORTAL_STAFF_CHARACTER_ENFORCEMENT_ENABLED` | — | — | Enables character sanction actions on the existing staff enforcement routes and uses their write path. |
| `PORTAL_STATS_ONLINE_INTERVALS_ENABLED`, `PORTAL_STATS_WORLD_TOTALS_ENABLED` | `P503@internal:/internal/v2/game-public/character-online-session` `P503@internal:/internal/v2/game-public/world-daily-kills` `P503@internal:/internal/v2/game-public/watermark` | stats.v2-retention and cleanup.world-kills stay on | stats_v2_subjects, stats_v2_watermarks, stats_world_kills_v2 |
| `PORTAL_STATS_WATCHES_ENABLED` | `GPD:/api/v1/stats/watches` | — | stats_watches, stats_watch_budgets, stats_watch_deliveries |
| `PORTAL_STATS_WATCHES_G4_QUALIFIED` | — | Allows stats.watches to consume qualified death observations when the watch, G-4 and ownership sources are enabled and configured. | Off by default. stats_watch_death_cursors, stats_watch_deliveries |
| `PORTAL_WIKI_ENTITIES_ENABLED`, `PORTAL_WIKI_PLACES_ENABLED` | `G:/{prefix}/wiki/{kind}` `G:/{prefix}/wiki/{kind}/{name}` `G:/wiki/achievements` `G:/wiki/areas` `G:/wiki/loot` `G:/wiki/npcs` `G:/wiki/quests` `G:/wiki/spells` `G503:/{lang}/wiki/places` | — | Read-only wiki entities and places |
| `PORTAL_WORLD_DAILY_INGEST_ENABLED`, `PORTAL_WORLD_DAILY_PUBLIC_ENABLED` | `P503@internal:/internal/v2/game-public/world-daily` `P503@internal:/internal/v2/game-public/watermark` `G503:/{prefix}/today/data` `G503:/{prefix}/today/widget` | community.today.retention stays on | today_snapshots, today_watermarks, public_projection_state |
| `PRODUCTS_ENTITLEMENTS_GENERIC_LEDGER_ENABLED` | `G:/admin/entitlements` `G:/{lang}/shop/entitlements` | — | Staff entitlement inspection also requires the admin panel and records account lookups in the audit log. The shop entitlements page is owner-only reads of entitlement history and current rights. Store fixture issuance is compiled into Store tests. |
| `PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_ENABLED`, `PRODUCTS_ENTITLEMENTS_LOYALTY_SNAPSHOT_ENABLED`, `PRODUCTS_ENTITLEMENTS_LOYALTY_STREAM_ENABLED`, `PRODUCTS_ENTITLEMENTS_PROFILE_B_AUTHORITY_ENABLED`, `PRODUCTS_ENTITLEMENTS_PROFILE_B_CHANGES_ENABLED` | `P503@internal:/internal/v1/products-entitlements/premium-snapshots/read` `P503@internal:/internal/v1/products-entitlements/loyalty-snapshots/read` `P503@internal:/internal/v1/products-entitlements/loyalty-snapshots/stream` `P503@internal:/internal/v1/products-entitlements/profile-b/authority/read` `P503@internal:/internal/v1/products-entitlements/profile-b/changes/read` | — | premium_authority, loyalty_state, loyalty_stream_head, loyalty_stream_state, loyalty_stream_events, profile_b_authority |
| `PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED`, `PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED` | `P503@internal:/internal/v1/products-entitlements/store/balance/read` `P503@internal:/internal/v1/products-entitlements/store/history/read` `P503@internal:/internal/v1/products-entitlements/store/purchases` `P503@internal:/internal/v1/products-entitlements/store/operations/{store_op}` `P503@internal:/internal/v2/products-entitlements/store/intents` `P503@internal:/internal/v2/products-entitlements/store/purchases` `P503@internal:/internal/v2/products-entitlements/store/operations/{store_op}` | — | New v2 work requires the selected Store capability. Exact decision replay and delivery use the original catalog header for the configured world. v2 issuance and purchase also require `OTERYN_COINS_V2_WIRE`. Unit kind `SERVICE` is sold only when `PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS` lists it; its refunds and receipts keep working after it is removed. store_purchase_requests, store_orders, store_order_lines, store_operations, store_fulfilment_units, store_receipts, store_reconcile_state, store_delivery_fence, store_wire_limits, wallet_entries, premium_ledger |
| `GATEWAY_NATIVE_LOGIN_ENABLED`, `GATEWAY_NATIVE_PROTOCOL3_ENABLED` | Native gateway role and native protocol framing | No worker registration | Gateway forwards to the admission authority. Portal writes are covered by the admission and recovery probes above. |
| `OTERYN_ADMIN_PANEL` | `G:/admin/announcements/{id}/revisions` `P:/admin/announcements/{id}/revisions/{id}/restore` `G:/admin/news/{id}/revisions` `P:/admin/news/{id}/revisions/{id}/restore` `G:/admin/pages/rules/{lang}/revisions` `P:/admin/pages/rules/{lang}/revisions/{id}/restore` `G:/admin/mail-outbox` `P:/admin/mail-outbox/cancel` `P:/admin/mail-outbox/retry` `P:/admin/mail-outbox/retry-kind` | — | Editorial revisions, outbox and audit records |
| `OTERYN_SUPPORT_TICKETS` | `G:/static/css/support-tickets.css` `P:/{lang}/support/tickets/{id}/attachments` `G:/{lang}/support/tickets/{id}/attachments/{id}` | — | Ticket screenshots and audit records |
| `OTERYN_SUPPORT_TICKETS`, `OTERYN_ADMIN_PANEL` | `P:/{lang}/admin/support/tickets/{id}/attachments` `G:/{lang}/admin/support/tickets/{id}/attachments/{id}` | — | Ticket screenshots and audit records |
| `OTERYN_ACCOUNT_LOGIN` | `GP:/{lang}/account/profile` | — | accounts, audit_log, web_sessions |
| `OTERYN_ADMIN_PANEL`, `OTERYN_ACCOUNT_CREDENTIALS` | `GP:/{lang}/admin/roles/confirm` | — | web_sessions |
| `OTERYN_ADMIN_PANEL` | `GP:/admin/staff-invites` `P:/admin/staff-invites/{id}/revoke` `P:/admin/staff-invites/{id}/retry` `GP:/{lang}/staff-invite` | email.staff-invite requires a valid delivery key and SMTP | staff_invites, account_roles, audit_log, outbox |
| `OTERYN_ADMIN_PANEL` | `G:/admin/operations/statistics` `G:/admin/operations/rate-limits` `G:/admin/operations/rate-limits.csv` `G:/admin/operations/flags` `G:/admin/operations/health` | operations.refresh-statistics | operations_statistics_daily |
| `OTERYN_ADMIN_ACCOUNT_SECURITY_EDITS_ENABLED` | — | — | Gates the email and status actions on the existing guarded player detail route. |
| `OTERYN_PANEL_NATIVE_DEVICES_ENABLED` | `P:/{prefix}/mfa/native-devices` | — | Owner device revocation requires MFA and credentials. |
| `OTERYN_BAZAAR_ACTIVITY_ENABLED` | `G:/{lang}/account/bazaar/activity` | — | Read-only session-owned activity. |
| `OTERYN_PANEL_PAYMENTS_ENABLED` | `GP:/admin/payment-review` | — | payment exception queue, review and audit rows |
| `OTERYN_PANEL_STORE_CATALOG_ENABLED` | `GP:/admin/store-catalog` `GP:/admin/store-activation` | — | Catalog proposals, activation and audit rows |
| `OTERYN_PANEL_STORE_ORDERS_ENABLED` | `G:/{lang}/account/store-orders` `G:/{lang}/account/store-orders/{id}` | — | Read-only session-owned orders and receipts. |

The prerequisite sweep keeps the other gates on while disabling each gate
independently for MFA and login, the admin panel and its feature surfaces,
character creation, Atlas viewer and delivery surfaces, Game login history,
the native login challenge page, and test checkout. Pausing shop or top-up intake
keeps an existing test checkout readable by its owner and refuses payment
submissions with 503. Disabling test payments removes both checkout methods.
The sweep also checks that pausing termination intake keeps the
Game proof listener available. While intake is paused, the deletion page
remains available to authenticated holders of a pending request. They can
cancel with a valid session, CSRF token, recent sudo proof and password.
Account closure projections require live closure work under the account lock.
The world-backed Atlas reads return 503 when world data is off.

## Mixed deployment profiles

The gateway test enumerates the registered methods for each combination of
`GATEWAY_NATIVE_LOGIN_ENABLED` and `GATEWAY_NATIVE_PROTOCOL3_ENABLED`. An
enabled gateway requires its selected issuer probe to succeed. An issuer with
only protocol 2 cannot qualify protocol 3. The private release listener reports
`X-Native-Login: disabled` when intake is off and skips the issuer check.
Public `/ready` continues to reflect issuer HTTP liveness in every profile.

Keep `PORTAL_CHARACTER_SERVICES_EXCHANGE_ENABLED` and its command identity
configured to drain receipts when `OTERYN_CHARACTER_SERVICES_ENABLED` is off.
The isolated Serve test checks the registered browser and private methods,
including concurrent receipt replay. The worker test schedules statistics and
league work in separate processes, then runs two consumers with intake off.
It seeds every disabled job kind from the worker registry and checks that
each remains pending with zero attempts while the termination finalizer runs.

## Retention and finalization exceptions

| Job | Duty while intake or polling is off | Permitted writes |
| --- | --- | --- |
| `identity.finalize-terminations` | Drain due requests already accepted. Game proof, recovery fencing and all local blocker checks still apply. Keep the private Game closure listener available when `PORTAL_ACCOUNT_CLOSURE_ENABLED` is on. | Advance already-accepted closure work and audit records. On verified finalization, redact the account and revoke its access, close open tickets, and record finalization. Retry blocked requests. |
| `cleanup.support-tickets` | Delete up to 1,000 resolved or closed tickets that reached 180 days. | Delete those tickets and their messages by cascade. |
| `stats.world-sample-retention` | Roll up expired raw world samples after 90 days. | Insert or update the matching UTC daily totals in `stats_world_daily` and delete the raw inputs from `stats_world_samples` in the same transaction. |
| `stats.death-retention` | Delete copied death details after 30 days. | Delete only expired death events in `stats_character_events`. |
| `cleanup.native-login-challenge` | Expire native login challenge rows written while `PORTAL_NATIVE_LOGIN_CHALLENGE` was on, up to 1,000 rows of each table per run, on the configured windows and retention when their numbers are in range and on the defaults otherwise. | Delete counter buckets in `native_login_challenge_counters` that no window or the retention still reaches, and challenges in `native_login_challenges` past retention whose authorization code has expired. |

## Referral deployment and activity coverage

Referral triggers and callbacks require the exact PostgreSQL connection
setting `oteryn.referrals_enabled=true`. Portal pools set this from
`PORTAL_REFERRALS_ENABLED`. Provision the explicit setting for any enabled
pre-upgrade or rollback process before applying the migration. Configure its
connection URL or dedicated database writer role. Unconfigured connections
and every other setting value leave referral activity, invitations, rewards
and outbox deliveries untouched.

The deployment coverage marker starts empty. Before pausing or resuming,
fence and drain the old portal and Game account-activity writers, including
legacy connection pools. Keep traffic stopped while the deployment role calls
`SELECT referral_transition_coverage(false)` to pause or
`SELECT referral_transition_coverage(true)` to resume. On resume, put the
returned UUID in the PostgreSQL startup option `oteryn.referrals_generation`
for every enabled activity writer, then restore traffic. Each transition
rotates the generation. Old enabled pools cannot publish with a stale
generation once an operator has set one. Disabled sessions leave the
coverage marker untouched. Returning invitations require 12 months of
continuous recorded coverage and 12 months of inactivity.

## Flag-on checklist

- Complete one full zero-target review round for the feature before switching
  on its flag. Trace public and private routes, queued and scheduled work,
  startup tasks, and direct and cascading table writes.
- Check that every disabled route has a probe and that each disabled job stays
  unclaimed. Check the exact refusal status and verify the database boundary
  on PostgreSQL. For each retention exception, show what expires and confirm
  that writes stay within the documented exception.
- Record the reviewed commit, the flag and its prerequisites, the evidence
  from the round, and the resolution of every finding before enabling it.

Stripe is off unless `OTERYN_STRIPE_ENABLED=true` and both secret files, the
HTTPS origin, and the PLN package catalogue are valid. An enabled native
sandbox keeps precedence in testing and preprod. The Stripe webhook uses
`Stripe-Signature` on the same path as the sandbox webhook and has its own
flag and file-based signing secret. See [Stripe setup](payments-stripe.md).

The localized character actions route (`GP:/{lang}/admin/console/characters/{world_id}/{character_id}`) requires both `OTERYN_ADMIN_CONSOLE` and `PORTAL_ADMIN_CONTROL_ENABLED`. Kick, message and teleport also require their exact entry in `PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS`, a current world agent advertising the pinned operation, and staff authorization.

### Staff placement and deletion status

`character.deletion.status.get` and `character.transfer.placement` appear on
the same character page once `PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS` names
them. The list is empty by default. Production use of either operation needs
its own owner decision.

A placement moves one character to another World or Channel as a staff repair.
It needs a Game dry run and a second staff approver. Known limits:

- Only the `staff_repair` authorization is offered. `owner_consent` is not
  offered: Platform keeps no record of a player's consent to a move.
- The repair decision is an identifier that the operator types, with a
  mandatory ticket. The approver checks it. Platform cannot look it up.
- The deletion status form takes the case reference as typed text. Platform
  does not verify that the case exists.
- The move is sent once, under the transfer ID shown on the form. Until a
  signed success arrives, a queued, refused, failed or timed-out move blocks
  further staff placements of that character, and the page says so. It does not
  block the player's own transfer. No agreed route delivers Game's settlement
  or no-effect evidence yet, so nothing in Platform releases such a character.
- A placement that expired before any agent claimed it was never sent and does
  not block another one.
- A placement is refused while another staff correction of the character is
  open, and until the published character revision has reached the revision in
  every succeeded correction receipt. If Game is restored to a lower revision,
  placements stay refused until the published revision passes those receipts.
  Other corrections, renames included, are refused while a placement is open.
  A correction or a placement that Game accepted and never finished stays open:
  such a placement also blocks renames of the character.
- A sent correction that timed out may still have changed the character. It
  blocks a placement until the published character state is complete past the
  end of the correction's execution window.
- Platform checks the form of the recovery generation in a result. It cannot
  compare it with the current one in Game.

### ADM2 command approvals and scheduling

Run the normal SQLx migrator for the command-intent and scheduled-command
migrations. SQLx records the versions and skips them on later runs.

For an ADM2 rollback, disable `OTERYN_ADMIN_CONSOLE` to stop issuing browser
decisions and running the scheduler. Disable `PORTAL_ADMIN_CONTROL_ENABLED`
as well when rolling back the agent channel. Keep the intent, schedule,
request, receipt and audit rows for reconciliation. Before re-enabling the
scheduler, review pending schedules and start a new intent where the
authorization has expired. Confirm the outcome of any previously delivered
request from its receipt before submitting it again.

### ADM2 integrity cases

Both `PORTAL_ADMIN_CONTROL_ENABLED` and `OTERYN_ADMIN_CONSOLE` must be enabled.
`admin.integrity.manage` grants case and watchlist access.
`admin.integrity.sensitive` separately grants audited account login history.
IP and device values remain masked until an open case names that account.
The migration adds permission keys without granting either permission.

Integrity rules and their evaluator require both `OTERYN_ADMIN_CONSOLE=true`
and `PORTAL_ADMIN_CONTROL_ENABLED=true`. Reads require `game.analytics.player`.
Rule changes and alert acknowledgments additionally require `admin.roles.manage`.
The worker reads existing analytics receipts and Platform security events.
The evaluator groups observations into fixed UTC windows. Daily supply and
market prices use fully covered daily buckets. Wealth uses matching pseudonyms
and snapshots within one hour of a 24-hour separation, normalized to a daily
change. New rules can filter Game analytics by world. Existing versions that use
unsupported dimensions produce a no-data evaluation until edited.

To roll back the integrity rules surface and evaluator, disable either feature flag
and retain the rules, evaluations, and cases. Re-enable the flags after deploying
the corrected build. Reapply through the normal SQLx migrator, which tracks applied
versions. Direct execution of the migration SQL is intended for fresh schemas.

## Download publication

Both `downloads-publish --channel stable|beta --actor <UUIDv7> --dir <bundle>`
and the staff form use the same local verification and locked publication
transaction. Both require `OTERYN_DOWNLOADS_ENABLED=true`, an active actor
with `downloads.manage` and the selected channel's configured public Root
file (`OTERYN_DOWNLOADS_ROOT_STABLE` or `OTERYN_DOWNLOADS_ROOT_BETA`).
The command reads `policy-v1.json` and `metadata/` locally and runs independently
of the staff panel.

GET and POST `/admin/downloads` require `OTERYN_ADMIN_PANEL=true`, the configured
`OTERYN_ADMIN_HOST`, a current session for an active, email-verified staff
account with confirmed MFA, `admin.access` and `downloads.manage`. Browser
sign-in needs `OTERYN_ACCOUNT_LOGIN=true`, `OTERYN_ACCOUNT_MFA=true` and
a configured `OTERYN_MFA_KEY`. With the panel off both return 404 before session work.
With downloads off or a channel Root unavailable, staff can still read history.
That channel is absent from the form and a well-formed submission returns 503
without changing either release table. POST checks origin and CSRF, allows ten
attempts per account per minute, and rechecks staff authority under lock.

The browser sends JSON (12 MiB request limit) containing the channel and
base64-encoded policy and named metadata files. Both paths accept a policy up
to 256 KiB and 1–32 signed metadata files up to 1 MiB each and 8 MiB total.
Package bytes and signing keys stay outside the portal. The configured Root
anchors verification. A successful publication records actor, previous head
and immutable documents in `client_releases` and advances `client_channels`
atomically. Browser success returns 201 and replay of the same revision returns
409. See the [signed bundle profile](../crates/downloads/README.md#bounded-tuf-upload-profile).
