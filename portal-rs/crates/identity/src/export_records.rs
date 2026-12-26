//! Explicit owner projections for the ordinary account download.
//! Keep these allowlists in sync with the inventory in docs/gaps/identity.md.

macro_rules! rows {
    ($table:literal, $fields:literal) => {
        rows!($table, $fields, "account_id=$1")
    };
    ($table:literal, $fields:literal, $scope:literal) => {
        (
            $table,
            concat!(
                "SELECT to_jsonb(r) FROM (SELECT ",
                $fields,
                " FROM ",
                $table,
                " WHERE ",
                $scope,
                ") AS r"
            ),
        )
    };
}

pub(super) const RECORDS: &[(&str, &str)] = &[
    // Identity and access
    rows!(
        "account_backup_emails",
        "email, verified_at, created_at, updated_at"
    ),
    rows!(
        "account_badge_selections",
        "badge_keys, achievement_keys, created_at, updated_at"
    ),
    rows!(
        "account_email_changes",
        "id, kind, old_email, new_email, immediate, confirmed_at, apply_after, expires_at, revert_until, applied_at, cancelled_at, reverted_at, created_at, updated_at, next_attempt_at, previous_backup_email, previous_backup_verified_at, recovery_retries, initiated_by_staff, owner_approved_at"
    ),
    rows!(
        "account_email_tokens",
        "purpose, expires_at, used_at, created_at"
    ),
    rows!("account_mfa_tokens", "purpose, expires_at, created_at, label"),
    rows!("account_mfa_totp", "confirmed, created_at, updated_at"),
    rows!("account_passkeys", "id, created_at, updated_at, label"),
    rows!(
        "account_password_resets",
        "expires_at, used_at, last_reset_at, recovery_email, backup_verified_at, delivery_retried, key_reissue_email, key_reissue_backup_verified_at, created_at, updated_at"
    ),
    rows!("account_privacy_events", "revision, event_type, created_at"),
    rows!("account_recovery_codes", "created_at"),
    rows!("account_recovery_key_events", "id, kind, created_at"),
    rows!(
        "account_recovery_keys",
        "confirmed_at, used_at, revoked_at, created_at, updated_at"
    ),
    rows!("account_roles", "role_id, created_at, updated_at"),
    rows!(
        "account_terminations",
        "id, scheduled_for, cancelled_at, finalized_at, created_at, updated_at"
    ),
    rows!(
        "credential_security_events",
        "id, kind, created_at, updated_at"
    ),
    rows!(
        "device_sessions",
        "id, client_id, persistence_class, absolute_expires_at, idle_expires_at, revoked_at, created_at, updated_at"
    ),
    rows!(
        "game_login_tickets",
        "audience, expires_at, used_at, created_at"
    ),
    rows!(
        "identity_effective_suspensions",
        "sanction_id, effective_at, needs_publication"
    ),
    rows!(
        "identity_security_revocations",
        "position, revocation_id, native_security_generation, cause, effective_at_ms, created_at"
    ),
    rows!("journal_export_requests", "limited_from"),
    rows!(
        "native_admissions",
        "attempt_ref, expires_at_ms, created_at"
    ),
    rows!(
        "native_login_challenges",
        "id, client_id, reason, expires_at, completed_at, consumed_at, created_at"
    ),
    rows!("native_play_generations", "generation, updated_at"),
    rows!(
        "native_recoveries",
        "attempt_ref, expires_at_ms, created_at"
    ),
    rows!(
        "native_recovery_handles",
        "character_id, world_id, channel_id, issued_at, expires_at, revoked_at, created_at"
    ),
    rows!(
        "oauth_authorization_codes",
        "client_id, redirect_uri, scope, expires_at, used_at, revoked_at, created_at"
    ),
    rows!("oauth_security_events", "id, event, created_at"),
    rows!(
        "oauth_token_families",
        "id, client_id, scope, expires_at, revoked_at, created_at"
    ),
    rows!("passkey_ceremonies", "purpose, expires_at, created_at"),
    rows!(
        "security_events",
        "id, kind, device, ip, created_at, updated_at"
    ),
    rows!("web_known_devices", "created_at, updated_at"),
    // Support and communications
    // Subjects and bodies can carry credentials, regardless of mail category.
    rows!(
        "email_outbox",
        "id, category, recipient, delivered_at, template_kind, bazaar_payment_listing, created_at"
    ),
    rows!("newsletter_campaign_recipients", "campaign_id"),
    rows!(
        "operational_mail_recipients",
        "campaign_id, locale, verified_at, consent_at, skipped_at"
    ),
    rows!(
        "player_mfa_reset_requests",
        "id, expires_at, created_at, updated_at"
    ),
    rows!("player_notes", "id, created_at, updated_at"),
    rows!(
        "player_report_submission_limits",
        "window_started_at, attempts, created_at, updated_at"
    ),
    rows!(
        "sanctions",
        "id, category, status, public_reason, effective_at, expires_at, acknowledged_at, created_at, updated_at"
    ),
    rows!(
        "support_enforcement_decisions",
        "id, character_id, profile, revision, command_revision, local_only, revoked, effective_at_ms, expires_at_ms, policy_revision, reason_code, public_reason, created_at"
    ),
    rows!(
        "support_mfa_reset_evidence",
        "id, ticket_id, created_at, expires_at, consumed_at"
    ),
    rows!(
        "support_sanction_export_revisions",
        "position, sanction_stream_id, decision_revision, character_id, kind, reason_code, reason_text, starts_at_ms, ends_at_ms, revoked, created_at"
    ),
    rows!(
        "tickets",
        "id, category, subject, status, priority, staff_wait_since, lock_version, unread_reply, last_message_at, closed_at, created_at, updated_at"
    ),
    // Community and player settings
    rows!(
        "atlas_map_reports",
        "id, x, y, floor, description, status, created_at, updated_at, lock_version, public_outcome, processed_at, moderation_phase, world_version_id"
    ),
    rows!(
        "atlas_private_markers",
        "id, x, y, floor, label, created_at, updated_at, world_version_id"
    ),
    rows!(
        "character_create_web_limits",
        "surface, window_start, requests"
    ),
    rows!("character_profile_events", "id, event_type, created_at"),
    rows!(
        "character_profiles",
        "id, character_id, show_guild, is_main_character, created_at, updated_at, comment, hidden, show_account, show_status, show_house, show_skills, show_deaths, show_kills, show_online_time"
    ),
    rows!(
        "collection_battles",
        "id, character_id, deck_id, created_at, updated_at"
    ),
    rows!(
        "collection_decks",
        "id, character_id, name, cards, created_at, updated_at"
    ),
    rows!(
        "collection_pvp_entries",
        "tournament_id, deck, created_at, updated_at"
    ),
    rows!("collection_pvp_owned_decks", "id, name, cards"),
    rows!(
        "collection_pvp_purchases",
        "id, set_id, version, price, cards, created_at, updated_at"
    ),
    rows!(
        "collection_pvp_set_grants",
        "purchase_id, card_id, quantity"
    ),
    rows!(
        "forum_mail_batches",
        "thread_id, window_starts, email_id, visibility"
    ),
    rows!("forum_mutation_limits", "window_starts, attempts"),
    rows!("forum_profiles", "public_handle"),
    rows!("forum_read_markers", "thread_id, position"),
    rows!("forum_subscriptions", "thread_id, subscribed_at"),
    rows!(
        "hireling_commands",
        "id, expedition_id, kind, created_at, updated_at"
    ),
    rows!(
        "hireling_expeditions",
        "id, hireling_id, destination, reward_table, duration_hours, state, receipt_id, started_at, ends_at, created_at, updated_at"
    ),
    rows!(
        "hireling_weekly_limits",
        "week, reserved, created_at, updated_at"
    ),
    rows!(
        "hirelings",
        "id, house_id, entitlement_id, profession, level, slot, created_at, updated_at"
    ),
    rows!(
        "league_predictions",
        "authority, world_id, event_id, choice, expires_at"
    ),
    rows!(
        "loyalty_state",
        "loyalty_points, loyalty_revision, computed_at, created_at, updated_at"
    ),
    rows!(
        "loyalty_stream_events",
        "position, spent_premium_days, loyalty_points, platform_revision, created_at"
    ),
    rows!(
        "loyalty_stream_state",
        "spent_premium_days, loyalty_points, platform_revision, created_at, updated_at"
    ),
    rows!("pass_challenge_progress", "season_id, challenge_id, amount"),
    rows!(
        "pass_claims",
        "id, season_id, reward_id, delivery_id, created_at, updated_at"
    ),
    rows!(
        "pass_events",
        "season_id, challenge_id, event_id, amount, occurred_at, created_at"
    ),
    rows!(
        "pass_progress",
        "season_id, xp, paid, created_at, updated_at"
    ),
    rows!(
        "pd_journal_goals",
        "id, kind, title, remind_on, completed_at, created_at"
    ),
    rows!(
        "pd_journal_push_subscriptions",
        "id, expires_at_ms, consented_at"
    ),
    rows!(
        "pd_journal_reminder_preferences",
        "kind, channel, enabled, consent_revision, updated_at"
    ),
    rows!(
        "pd_party_posts",
        "id, character_id, character_name, world_id, purpose, min_level, max_level, profession, note, starts_at, expires_at, status, created_at, updated_at"
    ),
    rows!(
        "pd_party_reports",
        "id, post_id, reason, status, created_at, updated_at"
    ),
    rows!(
        "pd_places_preferences",
        "participating, privacy_revision, created_at, updated_at"
    ),
    rows!(
        "pd_price_overrides",
        "world_id, item_key, item_revision, purpose, selection, created_at, updated_at"
    ),
    rows!(
        "pd_progress_goals",
        "id, character_id, ownership_cut, kind, entity_key, target, created_at, updated_at"
    ),
    rows!(
        "pd_reminders",
        "id, character_id, kind, entity_key, channel, due_at_ms, state, created_at, updated_at"
    ),
    rows!("pd_report_deliveries", "week_start, created_at"),
    rows!(
        "pd_report_notes",
        "target_kind, target_id, body, created_at, updated_at",
        "account_id=$1
         AND NOT EXISTS (
             SELECT 1 FROM pd_expired_report_session_notes(floor(extract(epoch FROM transaction_timestamp()))::bigint) expired
             WHERE expired.account_id=$1 AND expired.target_id=pd_report_notes.target_id
               AND pd_report_notes.target_kind='session'
         )"
    ),
    rows!(
        "pd_report_preferences",
        "email_enabled, created_at, updated_at"
    ),
    rows!(
        "pd_scoped_reminders",
        "id, character_id, kind, entity_key, channel, due_at_ms, state, created_at, updated_at"
    ),
    rows!("pd_weekly_notes", "id, week_start, body"),
    rows!(
        "profile_b_authority",
        "authority_revision, last_issued_at, created_at, updated_at"
    ),
    rows!(
        "profile_b_changes",
        "position, product_id, product_version, lifecycle_revision, created_at"
    ),
    rows!(
        "puzzles_answers",
        "id, puzzle_id, choice, correct, created_at, updated_at"
    ),
    rows!(
        "puzzles_streaks",
        "last_completed, current_streak, best_streak, created_at, updated_at"
    ),
    rows!("referral_activity", "last_activity, created_at, updated_at"),
    rows!(
        "referral_campaign_rewards",
        "id, kind, amount, character_id, expires_at, applied_at, created_at, updated_at"
    ),
    rows!("referral_links", "created_at, updated_at"),
    rows!("referral_loyalty_credits", "points, created_at, updated_at"),
    rows!(
        "stats_g4_opt_ins",
        "character_id, opted_in_at, last_authority, last_epoch, last_revision, last_character_revision, last_observed, last_level, last_ownership_epoch, last_privacy_revision, last_privacy_at"
    ),
    rows!(
        "stats_watch_budgets",
        "window_start, requests, created_at, updated_at"
    ),
    rows!("stats_watch_deliveries", "event_id, created_at"),
    rows!(
        "stats_watches",
        "target_kind, target_id, event_kind, created_at, updated_at"
    ),
    // Payments, wallet and marketplace
    rows!("bazaar_coin_holds", "id, amount, settlement_id, completed"),
    rows!("bazaar_live_funding", "listing_id, purchase_id"),
    rows!(
        "bazaar_notification_outbox",
        "id, listing_id, kind, state, created_at, updated_at",
        "recipient_id=$1"
    ),
    rows!(
        "character_namelock_status",
        "character_id, decision_revision, state, reason_code, expires_at, claimed",
        "character_id IN (SELECT character_id FROM account_characters WHERE account_id=$1)"
    ),
    rows!(
        "character_placement_requests",
        "operation_id, request_id, character_id, source_world_id, destination_world_id, requested_sex, expected_character_revision, policy_revision, expires_at, created_at"
    ),
    rows!(
        "character_placement_orders",
        "operation_id, character_id, amount, state, character_revision, refusal_code",
        "operation_id IN (SELECT operation_id FROM character_placement_requests WHERE account_id=$1)"
    ),
    rows!(
        "character_service_orders",
        "operation_id, character_id, product_id, product_version, amount, financial_state, namelock_revision, namelock_claim, created_at, updated_at"
    ),
    rows!(
        "code_redemptions",
        "id, code_id, character_ref, created_at, updated_at"
    ),
    rows!(
        "coin_debt_settlements",
        "id, reversal_id, credit_operation_id, settlement_operation_id, coins, owed_before, created_at"
    ),
    rows!(
        "coin_outstanding_debts",
        "reversal_id, order_id, created_at, owed"
    ),
    rows!(
        "coin_purchase_hold_releases",
        "id, order_id, reason, held_at, released_at, debt_coins"
    ),
    rows!(
        "coin_purchase_holds",
        "order_id, reason, created_at, hold_id"
    ),
    rows!(
        "commerce_refunds",
        "operation_id, intent_id, amount, currency, provider, provider_reference, created_at, updated_at"
    ),
    rows!(
        "invoices",
        "id, intent_id, amount, currency, created_at, updated_at"
    ),
    rows!(
        "payment_intents",
        "id, provider, provider_reference, amount, currency, state, created_at, updated_at"
    ),
    rows!("premium_audit", "request_id, event_name, created_at"),
    rows!(
        "premium_authority",
        "authority_revision, last_issued_at, created_at, updated_at"
    ),
    rows!(
        "premium_ledger",
        "request_id, event_type, duration_days, entitlement_id, lifecycle_revision, delta_seconds, effective_from, effective_until, created_at"
    ),
    rows!(
        "store_fulfilment_units",
        "entitlement_id, line_id, unit_index, product_id, product_version, unit_kind, grant_key, grant_revision, quantity, state, refund_owed, created_at, updated_at"
    ),
    rows!(
        "store_orders",
        "order_id, purchase_request_id, character_id, world_id, currency, total_price, created_at, updated_at"
    ),
    rows!(
        "store_purchase_requests",
        "purchase_request_id, result, decided_at, created_at, updated_at"
    ),
    rows!(
        "store_web_topups",
        "operation_id, package_key, coins, minor_units, currency, payment_intent_id, created_at, updated_at, intended_payment_intent_id"
    ),
    rows!("wallet_accounts", "created_at, updated_at"),
    rows!("wallet_adjustments", "id, amount, created_at, updated_at"),
    rows!(
        "wallet_bazaar_reserve_sources",
        "operation_id, reservation, funding_order"
    ),
    rows!(
        "wallet_coin_wire_intents",
        "operation_id, route, expires_at, consumed_at, maturity_transferable, maturity_eligible_at"
    ),
    rows!("wallet_credential_changes", "changed_at"),
    rows!(
        "wallet_entries",
        "id, operation_id, available_delta, reserved_delta, created_at, updated_at, entry_sequence, coin_class"
    ),
    rows!("wallet_incoming_capacity", "id, amount"),
    rows!("wallet_lifted_credential_events", "event_key"),
    rows!(
        "wallet_maturity_receipts",
        "operation_id, as_of, available, pending, reserved"
    ),
    rows!(
        "wallet_outgoing_guards",
        "frozen_at, freeze_reason_code, unfrozen_at"
    ),
    rows!(
        "wallet_purchase_lots",
        "purchase_id, credit_operation_id, provider, capture_id, method_code, sandbox, purchased_at, matures_at, hold_days, policy_revision, credited, remaining"
    ),
    rows!(
        "wallet_reservations",
        "id, amount, status, created_at, updated_at, consumed"
    ),
    // Staff accounts retain their own involvement without exposing case payloads.
    rows!(
        "admin_control_step_up_attempts",
        "window_start, attempts, created_at, updated_at"
    ),
    rows!(
        "admin_control_approvals",
        "id, preview_id, step_up_at, approved_at, created_at",
        "admin_id=$1"
    ),
    rows!(
        "admin_control_previews",
        "id, operation, created_at, updated_at",
        "requester=$1"
    ),
    rows!(
        "admin_control_requests",
        "request_id, operation, dry_run, status, created_at, updated_at",
        "actor=$1"
    ),
    rows!(
        "admin_sanction_review_targets",
        "id, world_id, character_id",
        "account_id=$1 AND id IN (SELECT target_id FROM admin_sanction_reviews WHERE apply_approved_at IS NOT NULL)"
    ),
    rows!("admin_sanction_review_grants", "target_id", "staff_id=$1"),
    rows!(
        "announcements",
        "id, publication_state, updated_at",
        "created_by=$1 OR updated_by=$1"
    ),
    rows!(
        "character_bootstrap_intents",
        "operation_id, target_world_id, requested_name, requested_sex, requested_vocation, created_at, updated_at",
        "account_id=$1::uuid::text"
    ),
    rows!(
        "character_commands",
        "id, command, state, created_at, updated_at",
        "account_id=$1 OR target_account_id=$1"
    ),
    rows!(
        "character_restore_queue",
        "id, operation_id, created_at, resolved_at"
    ),
    rows!(
        "code_batches",
        "id, kind, amount, created_at, updated_at",
        "created_by=$1"
    ),
    rows!(
        "editorial_revisions",
        "id, kind, object_key, locale, saved_at",
        "actor=$1"
    ),
    rows!(
        "events",
        "id, status, starts_at, ends_at, created_at, updated_at",
        "created_by=$1 OR updated_by=$1 OR published_by=$1"
    ),
    rows!(
        "hireling_command_intents",
        "operation_id, hireling_id, created_at, updated_at"
    ),
    rows!(
        "newsletter_campaigns",
        "id, audience_locale, created_at, started_at, queued_at",
        "created_by=$1"
    ),
    rows!(
        "newsletter_campaign_tests",
        "campaign_id, locale",
        "actor=$1"
    ),
    rows!(
        "operational_mail_campaigns",
        "id, audience, decision, created_at, expires_at, reviewed_at",
        "author=$1 OR reviewer=$1"
    ),
    rows!(
        "privileged_role_grants",
        "id, role_key, expires_at",
        "target=$1 OR requester=$1 OR approved_by=$1"
    ),
    rows!(
        "support_sanction_identities",
        "sanction_id, kind, character_id"
    ),
    rows!(
        "support_sanction_revisions",
        "sanction_id, revision, active, decision_at, expires_at"
    ),
    rows!(
        "support_enforcement_commands",
        "position, operation_id, sanction_stream_id, decision_revision, intent, profile, character_id, created_at"
    ),
    rows!(
        "wiki_reviews",
        "id, guide_id, revision_version, action, created_at, updated_at",
        "actor=$1"
    ),
    rows!(
        "world_operation_planning_grants",
        "world_id, action, can_review"
    ),
    rows!(
        "world_operation_plans",
        "id, world_id, action, starts, ends, approved, reviewed_at",
        "requester=$1 OR reviewer=$1 OR target=$1"
    ),
    // Foreign-key joins, staff-only content filters and multi-account rows.
    rows!(
        "account_email_change_mail",
        "id, change_id, recipient, subject, delivered_at, created_at, updated_at",
        "change_id IN (SELECT id FROM account_email_changes WHERE account_id=$1)"
    ),
    rows!(
        "account_termination_events",
        "id, termination_id, kind, created_at",
        "termination_id IN (SELECT id FROM account_terminations WHERE account_id=$1)"
    ),
    rows!(
        "audit_log",
        "id, action, created_at, outcome, ip, user_agent",
        "actor=$1"
    ),
    (
        "account_audit_subject",
        "SELECT jsonb_build_object('id', id, 'action', action, 'created_at', created_at,
                                  'outcome', outcome)
         FROM audit_log WHERE target=$1::uuid::text AND actor IS DISTINCT FROM $1",
    ),
    rows!(
        "bazaar_authority_bid_requests",
        "request_id, listing_id, character_id, maximum",
        "buyer=$1"
    ),
    rows!(
        "bazaar_authority_browser_requests",
        "request_id, listing_id, action, created_at, payment_price, payment_deadline",
        "actor=$1"
    ),
    rows!(
        "bazaar_authority_destinations",
        "listing_id, character_id",
        "buyer=$1"
    ),
    rows!(
        "bazaar_authority_gold_bids",
        "request_id, listing_id, character_id, maximum, phase",
        "buyer=$1"
    ),
    rows!(
        "bazaar_authority_gold_sales",
        "id, listing_id, gross_amount, fee_amount, seller_amount, completed_at",
        "buyer=$1 OR seller=$1"
    ),
    rows!(
        "bazaar_bids",
        "id, listing_id, maximum, price, ends_at, created_at, updated_at",
        "account=$1"
    ),
    rows!(
        "bazaar_character_intents",
        "listing_id, character_id, currency, starting_bid, duration_days, publication_consent, created_at",
        "owner=$1"
    ),
    rows!("bazaar_history_dismissals", "sale", "account=$1"),
    rows!("bazaar_history_preferences", "alerts_since", "account=$1"),
    rows!(
        "bazaar_history_searches",
        "name, criteria, saved_at",
        "account=$1"
    ),
    rows!(
        "bazaar_history_settled",
        "id, kind, form, currency, amount, completed_at",
        "buyer=$1 OR seller=$1"
    ),
    rows!("bazaar_history_watches", "sale", "account=$1"),
    rows!(
        "bazaar_item_details",
        "id, definition_key, world_id, seller_character_id, quantity, requested_price, buy_now_price, message, created_at, updated_at",
        "id IN (SELECT id FROM bazaar_listings WHERE owner=$1)"
    ),
    rows!(
        "bazaar_item_requests",
        "request_id, listing_id, created_at, updated_at",
        "actor=$1"
    ),
    rows!(
        "bazaar_item_sales",
        "id, listing_id, gross_amount, fee_amount, created_at, updated_at",
        "buyer=$1 OR seller=$1"
    ),
    rows!(
        "bazaar_listings",
        "id, kind, form, currency, price, accept_offers, state, ends_at, created_at, updated_at",
        "owner=$1 OR leader=$1"
    ),
    rows!(
        "bazaar_offers",
        "id, listing_id, amount, state, created_at, updated_at",
        "account=$1"
    ),
    rows!(
        "bazaar_promotions",
        "id, listing_id, amount, created_at",
        "owner=$1"
    ),
    rows!(
        "bazaar_reports",
        "id, listing_id, category, detail, state, created_at, updated_at",
        "reporter=$1"
    ),
    rows!(
        "bazaar_saved_searches",
        "name, query, created_at, updated_at",
        "account=$1"
    ),
    rows!(
        "bazaar_settlements",
        "id, listing_id, currency, amount, commission, seller_net, completed_at, created_at",
        "buyer=$1 OR seller=$1"
    ),
    rows!(
        "bazaar_watches",
        "listing_id, created_at, updated_at",
        "account=$1"
    ),
    rows!(
        "coin_purchase_orders",
        "id, quote_id, package_id, character_id, coins, minor_units, currency, exponent, environment, payment_intent_id, state, receipt_id, code, created_at, updated_at",
        "payer_account_id=$1"
    ),
    rows!(
        "coin_purchase_quotes",
        "id, character_id, package_id, coins, minor_units, currency, exponent, environment, expires_at, consumed_at, created_at, updated_at",
        "payer_account_id=$1"
    ),
    rows!(
        "coin_purchase_reversals",
        "id, order_id, kind, provider, coins, debited, outcome, created_at, bazaar_allocated",
        "payer_account_id=$1"
    ),
    rows!(
        "commerce_operations",
        "id, requires_approval, created_at, updated_at",
        "target_id=$1 OR actor_id=$1 OR approved_by=$1"
    ),
    rows!(
        "device_session_credentials",
        "family_id, sequence, consumed_at, created_at, updated_at",
        "family_id IN (SELECT id FROM device_sessions WHERE account_id=$1)"
    ),
    rows!(
        "forum_posts",
        "id, thread_id, position, body, quote_id, created_at, edited_at, deleted_at, version",
        "author_id=$1"
    ),
    rows!(
        "forum_threads",
        "id, board_id, title, created_at, activity_at, locked, pinned, deleted_at, version",
        "author_id=$1"
    ),
    rows!(
        "news_discussion_replies",
        "id, news_id, body, status, revision, created_at",
        "author_id=$1"
    ),
    rows!(
        "oauth_tokens",
        "id, family_id, access_expires_at, used_at, created_at, updated_at",
        "family_id IN (SELECT id FROM oauth_token_families WHERE account_id=$1)"
    ),
    rows!(
        "payment_events",
        "id, provider, provider_event_id, intent_id, state, created_at, updated_at",
        "intent_id IN (SELECT id FROM payment_intents WHERE account_id=$1)"
    ),
    rows!(
        "payment_provider_webhook_events",
        "event_type, outcome, received_at",
        "order_reference IN (SELECT provider_reference FROM payment_intents WHERE account_id=$1)"
    ),
    rows!(
        "player_reports",
        "id, report_type, category, target_reference, evidence_summary, status, public_outcome, processed_at, rejected_at, created_at, updated_at",
        "reporter_account_id=$1"
    ),
    rows!(
        "referral_campaign_invitations",
        "id, kind, first_paid_at, premium_points, created_at, updated_at",
        "inviter_id=$1 OR invitee_id=$1"
    ),
    rows!(
        "referral_email_attempts",
        "id, invitation_id, delivered_at, created_at, updated_at, delivery_attempts",
        "inviter_id=$1"
    ),
    rows!(
        "referral_email_refusals",
        "id, kind, created_at",
        "inviter_id=$1"
    ),
    rows!(
        "referral_invitations",
        "id, kind, expires_at, reward_amount, claimed_at, created_at, updated_at",
        "inviter_id=$1 OR invitee_id=$1"
    ),
    rows!(
        "staff_character_cases",
        "id, ticket_id, world_id, operation, decision, created_at, decided_at",
        "account_id=$1"
    ),
    rows!(
        "store_operations",
        "operation_id, operation_kind, entitlement_id, state, created_at, updated_at",
        "entitlement_id IN (SELECT entitlement_id FROM store_fulfilment_units WHERE account_id=$1)"
    ),
    rows!(
        "store_order_lines",
        "line_id, order_id, catalog_revision, offer_key, quantity, unit_price, created_at, updated_at",
        "order_id IN (SELECT order_id FROM store_orders WHERE account_id=$1)"
    ),
    rows!(
        "store_receipts",
        "receipt_id, operation_id, operation_kind, outcome, result_code, created_at, updated_at",
        "operation_id IN (SELECT operation_id FROM store_operations WHERE entitlement_id IN (SELECT entitlement_id FROM store_fulfilment_units WHERE account_id=$1))"
    ),
    rows!(
        "stripe_checkouts",
        "order_id, captured_at",
        "order_id IN (SELECT id FROM coin_purchase_orders WHERE payer_account_id=$1)"
    ),
    rows!(
        "support_appeal_workflows",
        "sanction_id, acknowledged_at, acknowledged, status, message, outcome, version, created_at, updated_at",
        "owner_id=$1"
    ),
    rows!(
        "support_sanction_export_reasons",
        "sanction_id, reason_code, reason_text, created_at, updated_at",
        "sanction_id IN (SELECT sanction_id FROM support_sanction_identities WHERE account_id=$1)"
    ),
    rows!(
        "ticket_messages",
        "id, ticket_id, author_kind, body, created_at, updated_at",
        "NOT internal AND (author_account_id=$1 OR (author_kind='staff' AND ticket_id IN (SELECT id FROM tickets WHERE account_id=$1)))"
    ),
    rows!(
        "ticket_screenshots",
        "id, ticket_id, mime_type, content, message_id",
        "uploader_id=$1 AND ticket_id IN (SELECT id FROM tickets WHERE account_id=$1) AND NOT EXISTS (SELECT 1 FROM ticket_messages WHERE id=message_id AND internal)"
    ),
    rows!(
        "wallet_op_authorizations",
        "operation_id, effect, amount, factor, expires_at, verified_at, consumed_at",
        "sender_id=$1"
    ),
    rows!(
        "wallet_operations",
        "id, kind, amount, reference_id, created_at, updated_at",
        "account_id=$1 OR counterparty_id=$1"
    ),
    rows!(
        "wallet_transfer_reversals",
        "id, transfer_id, debited, created_at",
        "transfer_id IN (SELECT id FROM wallet_transfers WHERE sender_id=$1 OR recipient_id=$1)"
    ),
    rows!(
        "wallet_transfers",
        "id, amount, created_at, updated_at",
        "sender_id=$1 OR recipient_id=$1"
    ),
    // Only explicit account attribution counts, never a match on the current address.
    rows!(
        "referral_email_invitations",
        "id, kind, created_at, updated_at",
        "inviter_id=$1 OR (recipient_account_id=$1 AND NOT referral_email_is_shared(id,kind,$1))"
    ),
    // The acceptance audit is written in the same transaction as the role grant
    // and records the accepting account and the exact invitation ID.
    rows!(
        "staff_invitations",
        "id, role_id, locale, created_at, expires_at, accepted_at, revoked_at",
        "inviter=$1 OR (accepted_at IS NULL AND recipient_account_id=$1) OR (accepted_at IS NOT NULL AND id::text IN
            (SELECT target FROM audit_log WHERE actor=$1 AND action='rbac.invitation.accepted'))"
    ),
    rows!(
        "staff_invites",
        "id, role_ids, locale, created_at, expires_at, accepted_at, revoked_at",
        "invited_by=$1 OR accepted_by=$1 OR approved_by=$1 OR (accepted_by IS NULL AND recipient_at_issuance=$1)"
    ),
    rows!("identity_security_revocation_suspensions", "sanction_id, created_at", "sanction_id IN (SELECT id FROM sanctions WHERE account_id=$1)"),
    (
        "player_reports_about_account",
        "SELECT jsonb_build_object('public_outcome', public_outcome, 'processed_at', processed_at)
         FROM player_reports WHERE verified_target_account_id=$1 AND public_outcome IS NOT NULL",
    ),
    // Private request history excludes fingerprints, bearer values and private case text.
    rows!("account_recovery_key_candidates", "created_at, expires_at"),
    rows!("atlas_removed_marker_receipts", "operation_id, marker_id"),
    rows!("editorial_media_upload_receipts", "upload_key"),
    rows!("pd_journal_goal_requests", "id"),
    rows!("pd_journal_push_queue", "attempts, retry_at", "subscription_id IN (SELECT id FROM pd_journal_push_subscriptions WHERE account_id=$1)"),
    rows!("support_sanction_counters", "revision"),
    rows!("wallet_credential_holds", "changed_at, hold_until"),
    rows!("wallet_native_intent_limits", "window_at, attempts"),
    rows!("collection_pvp_battles", "id, status, revision, tournament_id, CASE WHEN left_account=$1 THEN left_deck ELSE right_deck END AS deck, winner=$1 AS won, created_at, updated_at", "left_account=$1 OR right_account=$1"),
    rows!("collection_pvp_tournaments", "id, capacity, status, created_at, updated_at", "organizer=$1"),
    // Work the account did as staff. A player export must not reveal that the player is
    // flagged, under investigation or about to be removed from the Game.
    rows!("admin_approvals", "approval_id, request_id, approved_at, decision", "approver=$1"),
    rows!("admin_control_command_intents", "id, operation, created_at", "requester=$1 OR approved_by=$1"),
    rows!("admin_control_recovery_authorizations", "request_id, created_at, expires_at, consumed_at", "admin_id=$1"),
    rows!("admin_control_results", "request_id, status, received_at", "request_id IN (SELECT request_id FROM admin_control_requests WHERE actor=$1)"),
    rows!("admin_control_stream_chunks", "request_id, chunk_index, created_at", "request_id IN (SELECT request_id FROM admin_control_requests WHERE actor=$1)"),
    rows!("admin_host_lifecycle_commands", "verb, state, requested_at", "requester=$1"),
    rows!("admin_host_lifecycle_receipts", "status, state, received_at", "command_id IN (SELECT command_id FROM admin_host_lifecycle_commands WHERE requester=$1)"),
    rows!("admin_incident_cases", "created_at, assignment_revision", "investigator=$1"),
    rows!("admin_integrity_account_flags", "flagged_at, cleared_at", "cleared_by=$1"),
    rows!("admin_integrity_cases", "id, opened_at, closed_at", "assignee=$1"),
    rows!("admin_integrity_case_entries", "kind, created_at", "actor=$1"),
    rows!("admin_integrity_mutation_receipts", "submission", "actor=$1"),
    rows!("admin_sanction_reviews", "kind, created_at, expires_at, apply_approved_at, lift_approved_at", "requested_by=$1 OR apply_approved_by=$1 OR lift_requested_by=$1 OR lift_approved_by=$1"),
    rows!("admin_sanction_review_expired_lifts", "revision, requested_at", "requested_by=$1"),
    rows!("client_releases", "id, version_display, created_at", "published_by=$1"),
    rows!("payment_reconciliation_discrepancies", "kind, resolved_at", "resolved_by=$1"),
    rows!("puzzle_browser_publication_receipts", "puzzle_id", "actor=$1"),
    rows!("staff_create_receipts", "operation", "actor=$1"),
    rows!("staff_invite_requests", "request_key", "invited_by=$1"),
    rows!("staff_kick_requests", "generation", "actor_id=$1"),
    rows!("status_publications", "result_id, published_at", "actor_id=$1"),
    rows!("store_active_catalog", "catalog_revision, updated_at", "activated_by=$1"),
    rows!("store_catalog_activation_requests", "id, catalog_revision, created_at", "requested_by=$1 OR approved_by=$1"),
    rows!("store_catalog_activations", "activation_id, catalog_revision, created_at", "actor_id=$1"),
    rows!("store_catalog_browser_activation_requests", "catalog_revision, generation", "requested_by=$1"),
    rows!("store_price_list_imports", "catalog_revision, created_at", "imported_by=$1"),
    rows!("support_enforcement_lineage", "intent, decision_revision", "operation_id IN (SELECT operation_id FROM support_enforcement_commands WHERE account_id=$1)"),
    rows!("support_enforcement_results", "state, terminal, received_at", "operation_id IN (SELECT operation_id FROM support_enforcement_commands WHERE account_id=$1)"),
    rows!("wiki_revisions", "id, guide_id, version, locale, title, created_at", "editor=$1"),
    rows!("world_catalog_authority_recoveries", "recovery_id, recovered_at", "actor=$1"),
    // Auction and payment history, scoped by the role that owns each amount.
    rows!("bazaar_auction_payment_windows", "listing_id, price, original_reserve, deadline", "buyer=$1"),
    rows!("bazaar_open_payment_windows", "listing_id, price, original_reserve, deadline, ends_at", "buyer=$1"),
    rows!("bazaar_auction_annulments", "listing_id, disposition, forfeited, created_at", "listing_id IN (SELECT listing_id FROM bazaar_auction_payment_windows WHERE buyer=$1)"),
    rows!("bazaar_auction_funding_failures", "listing_id, reason, deadline, created_at", "buyer=$1"),
    rows!("bazaar_capture_reversal_allocations", "id, gross, net, commission, debited, created_at", "seller=$1"),
    rows!("bazaar_chargeback_allocations", "id, gross, net, commission, debited, created_at", "seller=$1"),
    rows!("bazaar_fee_revisions", "id, coin_bps, gold_bps, listing_fee, promotion_price, created_at", "actor=$1"),
    rows!("bazaar_game_outbox", "listing_id, command, state, created_at, updated_at", "actor_id=$1"),
    rows!("bazaar_invalidation_requests", "id, listing_id, state, created_at, updated_at", "requested_by=$1 OR approved_by=$1"),
    rows!("bazaar_item_restrictions", "id, minimum_value, denied, created_at", "actor=$1"),
    rows!("bazaar_moderation_holds", "listing_id, revision, created_at, updated_at", "actor=$1"),
    rows!("bazaar_suspension_requests", "id, listing_id", "actor=$1"),
    rows!("browser_topup_reversals", "id, intent_id, coins, debited, created_at", "payer=$1"),
    rows!("coin_capture_reversals", "id, order_id, phase, minor_units, coins, allocated, debited, created_at", "payer=$1"),
    rows!("coin_reversal_compensations", "reversal_id, gross, waived", "reversal_id IN (SELECT id FROM coin_purchase_reversals WHERE payer_account_id=$1)"),
    rows!("stripe_dispute_revisions", "order_id, status, minor_units, currency, provider_time", "payer=$1"),
    rows!("stripe_events", "outcome, pending_loss_amount", "pending_loss_order IN (SELECT id FROM coin_purchase_orders WHERE payer_account_id=$1)"),
    rows!("bazaar_authority_assets", "listing_id, seller_character_id, quantity, publication_consent, cancel_requested, close_reason, created_at", "listing_id IN (SELECT id FROM bazaar_listings WHERE owner=$1)"),
    rows!("bazaar_character_sale_facts", "listing_id, world_id, vocation, level, recorded_at", "listing_id IN (SELECT id FROM bazaar_listings WHERE owner=$1)"),
    rows!("bazaar_character_publications", "listing_id, created_at", "listing_id IN (SELECT id FROM bazaar_listings WHERE owner=$1)"),
    rows!("bazaar_deposit_refunds", "listing_id, operation_id", "listing_id IN (SELECT id FROM bazaar_listings WHERE owner=$1)"),
    rows!("bazaar_item_outbox", "listing_id, step, dispatch_state, created_at, updated_at", "listing_id IN (SELECT id FROM bazaar_listings WHERE owner=$1)"),
    rows!("bazaar_moderation_outbox", "listing_id, kind, created_at", "listing_id IN (SELECT id FROM bazaar_listings WHERE owner=$1)"),
    rows!("bazaar_authority_compensations", "listing_id, created_at", "listing_id IN (SELECT id FROM bazaar_listings WHERE owner=$1)"),
    rows!("bazaar_all_transfers", "listing_id, purpose, source_revision", "listing_id IN (SELECT id FROM bazaar_listings WHERE owner=$1)"),
    rows!("bazaar_current_transfers", "listing_id, purpose, source_revision", "listing_id IN (SELECT id FROM bazaar_listings WHERE owner=$1)"),
    rows!("bazaar_reversal_waits", "order_id, created_at", "order_id IN (SELECT id FROM coin_purchase_orders WHERE payer_account_id=$1)"),
    rows!("bazaar_closed_reversal_waits", "order_id, created_at", "order_id IN (SELECT id FROM coin_purchase_orders WHERE payer_account_id=$1)"),
    rows!("bazaar_funding_reversals", "listing_id, order_id", "order_id IN (SELECT id FROM coin_purchase_orders WHERE payer_account_id=$1)"),
    rows!("stripe_capture_evidence", "order_id, captured_at, method, minor_units, currency", "order_id IN (SELECT id FROM coin_purchase_orders WHERE payer_account_id=$1)"),
    rows!("stripe_checkout_requests", "order_id, minor_units, currency, created_at, status", "order_id IN (SELECT id FROM coin_purchase_orders WHERE payer_account_id=$1)"),
    rows!("stripe_dispute_credit_compensations", "order_id, coins", "order_id IN (SELECT id FROM coin_purchase_orders WHERE payer_account_id=$1)"),
    rows!("stripe_dispute_reinstatements", "order_id", "order_id IN (SELECT id FROM coin_purchase_orders WHERE payer_account_id=$1)"),
    rows!("stripe_pre_credit_refunds", "order_id, outcome", "order_id IN (SELECT id FROM coin_purchase_orders WHERE payer_account_id=$1)"),
    rows!("wallet_bazaar_sale_allocations", "sale_id, gross, net, commission", "sale_id IN (SELECT id FROM bazaar_settlements WHERE buyer=$1 OR seller=$1)"),
    rows!("wallet_coin_wire_operations", "operation_id, version, route", "operation_id IN (SELECT id FROM wallet_operations WHERE account_id=$1)"),
    rows!("wallet_coin_wire_v1_operations", "operation_id, version, route", "operation_id IN (SELECT id FROM wallet_operations WHERE account_id=$1)"),
    rows!("wallet_coin_legacy_unavailable", "operation_id", "operation_id IN (SELECT id FROM wallet_operations WHERE account_id=$1)"),
    rows!("wallet_lot_allocations", "operation_id, position, coins, was_pending", "operation_id IN (SELECT id FROM wallet_operations WHERE account_id=$1)"),
    rows!("wallet_market_fences", "generation"),
    rows!("wallet_market_inventory", "operation_id, coins, seller=$1 AS selling", "seller=$1 OR buyer=$1"),
    rows!("wallet_market_take_admissions", "offer_id, coins, price, seller=$1 AS selling", "seller=$1 OR buyer=$1"),
    rows!("wallet_market_commits", "operation_id", "operation_id IN (SELECT operation_id FROM wallet_market_inventory WHERE buyer=$1 OR seller=$1)"),
    rows!("wallet_market_dispositions", "operation_id, kind", "operation_id IN (SELECT operation_id FROM wallet_market_inventory WHERE buyer=$1 OR seller=$1)"),
    rows!("wallet_market_gold_evidence", "operation_id, kind", "operation_id IN (SELECT operation_id FROM wallet_market_inventory WHERE buyer=$1 OR seller=$1)"),
    rows!("wallet_market_historical_receipts", "operation_id", "operation_id IN (SELECT operation_id FROM wallet_market_inventory WHERE buyer=$1 OR seller=$1)"),
    // Closure evidence metadata only. Signed records remain with their authority.
    rows!("plat3_closure_lifecycle", "generation"),
    rows!("plat3_closure_projection_evidence", "epoch, revision"),
    rows!("plat3_closure_snapshots", "epoch, revision, invalid"),
    rows!("plat3_closure_work", "termination_id, generation, resolution"),
    rows!("plat3_closure_commands", "termination_id, command, created_at", "termination_id IN (SELECT id FROM account_terminations WHERE account_id=$1)"),
    rows!("plat3_closure_terminal_projections", "termination_id, epoch", "termination_id IN (SELECT id FROM account_terminations WHERE account_id=$1)"),
    rows!("plat3_closure_receipts", "received_at", "operation_id IN (SELECT operation_id FROM plat3_closure_commands JOIN plat3_closure_work USING(termination_id) WHERE account_id=$1)"),
    rows!("plat3_closure_restore_receipts", "received_at", "operation_id IN (SELECT operation_id FROM plat3_closure_commands JOIN plat3_closure_work USING(termination_id) WHERE account_id=$1)"),
    rows!("plat3_closure_audit_outbox", "event_type, expires_at", "operation_id IN (SELECT operation_id FROM plat3_closure_commands JOIN plat3_closure_work USING(termination_id) WHERE account_id=$1)"),
    rows!("plat3_closure_restore_audit_outbox", "event_type, expires_at", "operation_id IN (SELECT operation_id FROM plat3_closure_commands JOIN plat3_closure_work USING(termination_id) WHERE account_id=$1)"),
    // Only account-level metadata here. Journal content and character history
    // still require qualified ownership and the separate opt-in snapshot.
    rows!("account_character_snapshots", "created_at, updated_at"),
    rows!("account_characters", "character_id, world_id, name, availability, created_at, updated_at"),
    rows!("character_service_states", "created_at, updated_at"),
    rows!("native_recovery_locators", "updated_at"),
    rows!("pd_erasure_jobs", "created_at", "account_id=$1::uuid::text"),
    rows!("pd_g9_commands", "replay_queued, reconciled_at"),
    rows!("pd_g9_streams", "count(*) AS streams"),
    rows!("pd_g9_records", "count(*) AS records"),
    rows!("pd_drop_sessions", "count(*) AS sessions"),
    rows!("pd_game_logins", "count(*) AS logins"),
    rows!("pd_hunt_sessions", "count(*) AS sessions"),
    rows!("pd_hunt_access", "count(*) AS records"),
    rows!("pd_ownership_baselines", "count(*) AS records"),
    rows!("pd_places_sessions", "count(*) AS sessions"),
    rows!("pd_progress_records", "count(*) AS records"),
    rows!("pd_progress_streams", "count(*) AS streams"),
    rows!("pd_t76_streams", "count(*) AS streams"),
    rows!("pd_t78_records", "count(*) AS records"),
    rows!("pd_t78_streams", "count(*) AS streams"),
    rows!("pd_streams", "count(*) AS streams", "account_id=$1::uuid::text"),
    rows!("pd_records", "count(*) AS records", "stream_key IN (SELECT stream_key FROM pd_streams WHERE account_id=$1::uuid::text)"),
    rows!("pd_item_heads", "count(*) AS records", "stream_key IN (SELECT stream_key FROM pd_streams WHERE account_id=$1::uuid::text)"),
    rows!("pd_t76_events", "count(*) AS events", "stream_key IN (SELECT stream_key FROM pd_t76_streams WHERE account_id=$1)"),
    rows!("pd_t76_records", "count(*) AS records", "stream_key IN (SELECT stream_key FROM pd_t76_streams WHERE account_id=$1)"),
    rows!("wallet_market_checkpoints", "generation, restored_generation", "$1=ANY(accounts)"),
    rows!("plat3_closure_receipt_conflicts", "count(*) AS conflicts", "operation_id IN (SELECT operation_id FROM plat3_closure_commands JOIN plat3_closure_work USING(termination_id) WHERE account_id=$1)"),
    rows!("audit_evidence_records", "id, day", "id IN (SELECT id FROM audit_log WHERE actor=$1 OR target=$1::uuid::text)"),
    rows!("audit_evidence_seals", "day, sealed_at", "day IN (SELECT day FROM audit_evidence_records JOIN audit_log USING(id) WHERE actor=$1 OR target=$1::uuid::text)"),
    rows!("status_maintenance", "id, starts_at, ends_at, revision, cancelled, previous_starts, previous_ends", "id IN (SELECT result_id FROM status_publications WHERE actor_id=$1)"),
    rows!("web_session_cookie_history", "expires_at", "successor_id IN (SELECT session_id FROM web_sessions WHERE account_id=$1)"),
    ("bazaar_history_shares", "SELECT jsonb_build_object('listing', listing, 'shared_at',
        CASE WHEN seller=$1 THEN seller_at ELSE buyer_at END)
        FROM bazaar_history_shares JOIN bazaar_history_settled ON id=listing
        WHERE (seller=$1 AND seller_at IS NOT NULL) OR (buyer=$1 AND buyer_at IS NOT NULL)"),
    // Secondary records use the parent operation's owner, never an address or a name.
    rows!("stats_watch_access", "expires_at", "session_id IN (SELECT session_id FROM web_sessions WHERE account_id=$1)"),
    rows!("web_retired_session_tokens", "count(*) AS retired", "session_id IN (SELECT session_id FROM web_sessions WHERE account_id=$1)"),
    rows!("code_game_commands", "redemption_id, amount, status, created_at, updated_at", "redemption_id IN (SELECT id FROM code_redemptions WHERE account_id=$1)"),
    rows!("store_reconcile_state", "operation_id, created_at, updated_at", "operation_id IN (SELECT operation_id FROM store_operations WHERE entitlement_id IN (SELECT entitlement_id FROM store_fulfilment_units WHERE account_id=$1))"),
    rows!("character_restore_receipts", "operation_id, created_at, superseded_at", "operation_id IN (SELECT id FROM character_commands WHERE account_id=$1 OR target_account_id=$1)"),
    rows!("character_restore_reopens", "operation_id, created_at", "operation_id IN (SELECT id FROM character_commands WHERE account_id=$1 OR target_account_id=$1)"),
    rows!("character_restore_dispositions", "queue_id, decision", "queue_id IN (SELECT id FROM character_restore_queue WHERE account_id=$1)"),
    rows!("admin_control_scheduled_commands", "due_at, state", "intent_id IN (SELECT id FROM admin_control_command_intents WHERE requester=$1 OR approved_by=$1)"),
    rows!("admin_control_deliveries", "logical_request_id, mode, outcome", "logical_request_id IN (SELECT request_id FROM admin_control_requests WHERE actor=$1)"),
    rows!("admin_control_legacy_mappings", "original_request_id, recorded_at", "original_request_id IN (SELECT request_id FROM admin_control_requests WHERE actor=$1)"),
    rows!("admin_control_replay_evidence", "original_request_id, recorded_at", "original_request_id IN (SELECT request_id FROM admin_control_requests WHERE actor=$1)"),
    rows!("support_character_enforcement_decisions", "sanction_id, profile, intent, decided_at_ms, expires_at_ms", "sanction_id IN (SELECT id FROM sanctions WHERE account_id=$1)"),
    rows!("support_sanction_export_expiry_candidates", "position, expires_at", "position IN (SELECT position FROM support_sanction_export_revisions WHERE account_id=$1)"),
    rows!("support_enforcement_expiry_candidates", "position, profile, expires_at_ms", "position IN (SELECT position FROM support_enforcement_commands WHERE account_id=$1)"),
    rows!("support_enforcement_result_candidates", "operation_id, published_at", "operation_id IN (SELECT operation_id FROM support_enforcement_commands WHERE account_id=$1)"),
    rows!("support_enforcement_reopens", "operation_id, new_generation", "operation_id IN (SELECT operation_id FROM support_enforcement_commands WHERE account_id=$1)"),
    rows!("support_enforcement_restore_reopens", "operation_id, resolved_receipt_revision", "operation_id IN (SELECT operation_id FROM support_enforcement_commands WHERE account_id=$1)"),
    rows!("support_enforcement_replacement_results", "operation_id, state, terminal, received_at", "operation_id IN (SELECT operation_id FROM support_enforcement_commands WHERE account_id=$1)"),
    rows!("bazaar_cleanup_attempts", "listing_id, command", "listing_id IN (SELECT id FROM bazaar_listings WHERE owner=$1)"),
    rows!("bazaar_notice_subscriptions", "listing_id, kind, occurred_at", "listing_id IN (SELECT id FROM bazaar_listings WHERE owner=$1)"),
    rows!("bazaar_coin_dispositions", "settlement_id, completed", "settlement_id IN (SELECT id FROM bazaar_settlements WHERE buyer=$1 OR seller=$1)"),
    rows!("bazaar_authority_dispatch", "operation_id, created_at", "operation_id IN (SELECT operation_id FROM bazaar_game_outbox WHERE actor_id=$1)"),
    rows!("bazaar_authority_receipts", "operation_id, outcome, created_at", "operation_id IN (SELECT operation_id FROM bazaar_game_outbox WHERE actor_id=$1)"),
    rows!("bazaar_command_receipt_heads", "operation_id, receipt_generation", "operation_id IN (SELECT operation_id FROM bazaar_game_outbox WHERE actor_id=$1)"),
    rows!("bazaar_disposition_fences", "listing_id, command, terminal_committed", "operation_id IN (SELECT operation_id FROM bazaar_game_outbox WHERE actor_id=$1)"),
    rows!("pd_bank_continuations", "count(*) AS records", "stream_key IN (SELECT stream_key FROM pd_streams WHERE account_id=$1::uuid::text)"),
    rows!("stats_g4_daily", "day, level, experience", "character_id IN (SELECT character_id FROM stats_g4_opt_ins WHERE account_id=$1)"),
    rows!("stats_g4_watch_events", "observed", "character_id IN (SELECT character_id FROM stats_g4_opt_ins WHERE account_id=$1)"),
];

// ENT-2 grants these views to the Portal runtime. Keep the JSON fields explicit
// so new view columns cannot expand the export.
pub(super) const ENTITLEMENTS: [(&str, &str); 2] = [
    (
        ",\"entitlements\":{\"account_history\":[",
        "SELECT to_jsonb(r) FROM (
             SELECT entitlement_id, product_id, product_version::text, entitlement_type,
                    state, effective_from, effective_until, decision_at, revision, event_kind
             FROM {ledger_schema}.account_history WHERE account_id = $1
         ) AS r ORDER BY r.entitlement_id, r.revision",
    ),
    (
        ",\"historical_character_issuance\":[",
        "SELECT to_jsonb(r) FROM (
             SELECT entitlement_id, product_id, product_version::text, entitlement_type,
                    state, effective_from, effective_until, decision_at
             FROM {ledger_schema}.historical_character_issuance WHERE account_id = $1
         ) AS r ORDER BY r.entitlement_id",
    ),
];

pub(super) async fn entitlement_schema(
    connection: &mut sqlx::PgConnection,
) -> Result<String, sqlx::Error> {
    // Use ENT-2's namespace rule. PostgreSQL quotes the identifier for substitution.
    sqlx::query_scalar(
        "SELECT pg_catalog.format('%I', CASE WHEN platform_schema = 'public' THEN 'entitlement'
             ELSE 'entitlement_' || pg_catalog.md5(platform_schema::text) END)
         FROM (SELECT pg_catalog.current_schema() AS platform_schema) AS platform",
    )
    .fetch_one(connection)
    .await
}
