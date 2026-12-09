// Ordinary download contract from docs/gaps/identity.md (IDENTITY-21).
export const exportSections = [
  // Identity and access
  `account_backup_emails account_badge_selections consents account_email_changes
    account_email_tokens account_mfa_tokens account_mfa_totp notification_preferences
    account_passkeys account_password_resets account_privacy_events account_recovery_codes
    account_recovery_key_events account_recovery_keys account_roles account_terminations account
    credential_security_events device_sessions game_login_tickets identity_effective_suspensions
    identity_security_revocations journal_export_requests native_admissions native_login_challenges
    native_play_generations native_recoveries native_recovery_handles notifications
    oauth_authorization_codes oauth_security_events oauth_token_families passkey_ceremonies
    security_events web_known_devices sessions`,
  // Support and communications
  `email_outbox newsletter_campaign_recipients operational_mail_recipients player_mfa_reset_requests
    player_notes player_report_submission_limits sanctions support_enforcement_decisions
    support_mfa_reset_evidence support_sanction_export_revisions tickets`,
  // Community and player settings
  `atlas_map_reports atlas_private_markers character_create_web_limits character_profile_events
    character_profiles collection_battles collection_decks collection_pvp_entries
    collection_pvp_owned_decks collection_pvp_purchases collection_pvp_set_grants forum_mail_batches
    forum_mutation_limits forum_profiles forum_read_markers forum_subscriptions hireling_commands
    hireling_expeditions hireling_weekly_limits hirelings league_predictions loyalty_state
    loyalty_stream_events loyalty_stream_state pass_challenge_progress pass_claims pass_events
    pass_progress pd_journal_goals pd_journal_push_subscriptions pd_journal_reminder_preferences
    pd_party_posts pd_party_reports pd_places_preferences pd_price_overrides pd_progress_goals
    pd_reminders pd_report_deliveries pd_report_notes pd_report_preferences pd_scoped_reminders
    pd_weekly_notes profile_b_authority profile_b_changes puzzles_answers puzzles_streaks
    referral_activity referral_campaign_rewards referral_links referral_loyalty_credits
    stats_g4_opt_ins stats_watch_budgets stats_watch_deliveries stats_watches`,
  // Payments, wallet and marketplace
  `bazaar_coin_holds bazaar_live_funding bazaar_notification_outbox character_placement_requests character_placement_orders character_service_orders
    code_redemptions coin_debt_settlements coin_outstanding_debts coin_purchase_hold_releases
    coin_purchase_holds commerce_refunds invoices payment_intents premium_audit premium_authority
    premium_ledger store_fulfilment_units store_orders store_purchase_requests store_web_topups
    wallet_accounts wallet_adjustments wallet_bazaar_reserve_sources wallet_coin_wire_intents
    wallet_credential_changes wallet_entries wallet_incoming_capacity
    wallet_lifted_credential_events wallet_maturity_receipts wallet_outgoing_guards
    wallet_purchase_lots wallet_reservations`,
  // Staff actions and Platform command metadata
  `admin_control_approvals admin_control_previews admin_control_requests
    admin_control_step_up_attempts admin_sanction_review_grants admin_sanction_review_targets
    announcements character_bootstrap_intents character_commands character_restore_queue
    code_batches editorial_revisions events hireling_command_intents newsletter_campaign_tests
    newsletter_campaigns operational_mail_campaigns privileged_role_grants
    support_enforcement_commands support_sanction_identities support_sanction_revisions wiki_reviews
    world_operation_planning_grants world_operation_plans`,
  // Related rows, shared records and secondary roles
  `account_email_change_mail account_termination_events account_audit_subject audit_log
    bazaar_authority_bid_requests bazaar_authority_browser_requests bazaar_authority_destinations
    bazaar_authority_gold_bids bazaar_authority_gold_sales bazaar_bids bazaar_character_intents
    bazaar_history_dismissals bazaar_history_preferences bazaar_history_searches
    bazaar_history_settled bazaar_history_watches bazaar_item_details bazaar_item_requests
    bazaar_item_sales bazaar_listings bazaar_offers bazaar_promotions bazaar_reports
    bazaar_saved_searches bazaar_settlements bazaar_watches coin_purchase_orders
    coin_purchase_quotes coin_purchase_reversals commerce_operations device_session_credentials
    forum_posts forum_threads news_discussion_replies oauth_tokens payment_events
    payment_provider_webhook_events player_reports referral_campaign_invitations
    referral_email_attempts referral_email_invitations referral_email_refusals referral_invitations
    staff_character_cases staff_invitations staff_invites store_operations store_order_lines store_receipts
    stripe_checkouts support_appeal_workflows support_sanction_export_reasons ticket_messages
    ticket_screenshots wallet_op_authorizations wallet_operations wallet_transfer_reversals
    wallet_transfers`,
].flatMap(group => group.split(/\s+/));

export function entitlementExportSection(records) {
  // The first ENTITLEMENTS prefix opens the top-level JSON object.
  const match = records.match(/pub\(super\) const ENTITLEMENTS:[^\n]+\n\s*\(\s*",\\"([a-z0-9_]+)\\":\{/u);
  if (!match) throw new Error('Missing ENTITLEMENTS section in export_records.rs');
  return match[1];
}
