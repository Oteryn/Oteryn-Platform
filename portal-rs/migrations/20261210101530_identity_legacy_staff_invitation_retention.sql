-- Legacy invitation mail stores only an invitation ID. Keep the outbox record
-- for operational history and coordinate with delivery before erasing its address.
CREATE FUNCTION platform_legacy_staff_invitation_has_live_lease(invite_id uuid) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    live_lease boolean;
BEGIN
    SELECT o.state = 'running' AND o.leased_until > statement_timestamp()
    INTO live_lease
    FROM outbox o
    WHERE o.kind = 'email.staff_invitation' AND o.idempotency_key = invite_id::text
    FOR UPDATE NOWAIT;
    RETURN coalesce(live_lease, false);
END;
$$;

-- The marker is outside the valid address space and preserves invitation history.
CREATE INDEX staff_invitations_recipient_expiry_idx ON staff_invitations (expires_at, id)
    WHERE email <> '[redacted]';

CREATE FUNCTION platform_redact_expired_legacy_staff_invitation_recipients(batch_size bigint)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    invite_id uuid;
BEGIN
    IF batch_size IS NULL OR batch_size NOT BETWEEN 1 AND 1000 THEN
        RAISE EXCEPTION 'invalid legacy staff invitation retention batch size' USING ERRCODE = '22023';
    END IF;

    -- Keep the same five weeks of post-expiry history as the current flow.
    -- This also covers old rows and closures disposed before this migration.
    FOR invite_id IN
        SELECT i.id FROM staff_invitations i
        WHERE i.email <> '[redacted]'
          AND i.expires_at <= statement_timestamp() - interval '840 hours'
          AND NOT EXISTS (
              SELECT FROM outbox o
              WHERE o.kind = 'email.staff_invitation' AND o.idempotency_key = i.id::text
                AND o.state = 'running' AND o.leased_until > statement_timestamp()
          )
        ORDER BY i.expires_at, i.id LIMIT batch_size FOR UPDATE OF i SKIP LOCKED
    LOOP
        BEGIN
            -- Recheck under the outbox lock in case delivery just claimed it.
            IF NOT platform_legacy_staff_invitation_has_live_lease(invite_id) THEN
                UPDATE staff_invitations SET email = '[redacted]' WHERE id = invite_id;
            END IF;
        EXCEPTION WHEN lock_not_available THEN
            -- Skip a concurrent claim or renewal and retry in a later sweep.
            NULL;
        END;
    END LOOP;
END;
$$;

-- Replace only the legacy invitation step inside the existing disposal transaction.
CREATE OR REPLACE FUNCTION platform_dispose_account_private_records(closure_id uuid) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    subject_id uuid;
    address_digests bytea[];
    closed_at timestamptz;
    disposed_at_time timestamptz := statement_timestamp();
    legacy_invite_id uuid;
    payment record;
    anonymous_id uuid;
    disposal_event_id uuid := uuidv7();
BEGIN
    -- Use the same lock order as closure. A queued, cancelled, reopened or
    -- already processed account never authorizes a disposal.
    SELECT a.id INTO subject_id
    FROM accounts a JOIN account_terminations t ON t.account_id = a.id
    WHERE t.id = closure_id AND a.status = 'closed'
      AND t.finalized_at <= disposed_at_time - interval '720 hours'
      AND t.cancelled_at IS NULL AND t.disposed_at IS NULL
    FOR UPDATE OF a SKIP LOCKED;
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    SELECT t.disposal_addresses, t.finalized_at INTO address_digests, closed_at
    FROM account_terminations t
    WHERE t.id = closure_id AND t.cancelled_at IS NULL AND t.disposed_at IS NULL
      AND t.finalized_at <= disposed_at_time - interval '720 hours'
    FOR UPDATE;
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    -- Acceptance is stronger evidence than a later holder's closing address.
    -- Handle the legacy rows before disposing the subject's other data.
    FOR legacy_invite_id IN
        SELECT i.id FROM staff_invitations i
        WHERE i.inviter = subject_id OR (i.created_at <= closed_at AND (
            (i.accepted_at IS NOT NULL AND i.id::text IN (
                SELECT target FROM audit_log
                WHERE actor = subject_id AND action = 'rbac.invitation.accepted'
            ))
            OR (i.accepted_at IS NULL AND i.email <> '[redacted]'
                AND sha256(convert_to(lower(i.email), 'UTF8')) = ANY(address_digests))
        ))
        ORDER BY i.id FOR UPDATE OF i NOWAIT
    LOOP
        IF platform_legacy_staff_invitation_has_live_lease(legacy_invite_id) THEN
            RAISE EXCEPTION 'Legacy staff invitation delivery is leased' USING ERRCODE = '55P03';
        END IF;
        DELETE FROM staff_invitations WHERE id = legacy_invite_id;
    END LOOP;

    -- Remove job payloads before removing the mail rows that identify them.
    DELETE FROM outbox
    WHERE (kind IN ('email.verify', 'email.password-reset') AND payload->>'account_id' = subject_id::text)
       OR (kind = 'notify.email' AND idempotency_key IN (
            SELECT id::text FROM email_outbox WHERE account_id = subject_id))
       OR id IN (SELECT job_id FROM operational_mail_recipients WHERE account_id = subject_id);
    DELETE FROM operational_mail_recipients WHERE account_id = subject_id OR mail_id IN (
        SELECT id FROM email_outbox WHERE account_id = subject_id);
    DELETE FROM email_outbox WHERE account_id = subject_id;
    DELETE FROM account_email_change_mail WHERE change_id IN (
        SELECT id FROM account_email_changes WHERE account_id = subject_id);
    DELETE FROM account_email_changes WHERE account_id = subject_id;
    DELETE FROM referral_email_attempts WHERE inviter_id = subject_id OR invitation_id IN (
        SELECT id FROM referral_email_invitations
        WHERE created_at <= closed_at AND sha256(convert_to(lower(recipient), 'UTF8')) = ANY(address_digests));
    DELETE FROM referral_email_invitations WHERE inviter_id = subject_id OR (
        created_at <= closed_at AND sha256(convert_to(lower(recipient), 'UTF8')) = ANY(address_digests));

    DELETE FROM oauth_tokens WHERE family_id IN (
        SELECT id FROM oauth_token_families WHERE account_id = subject_id);
    DELETE FROM game_login_tickets WHERE account_id = subject_id OR device_family_id IN (
        SELECT id FROM device_sessions WHERE account_id = subject_id);
    DELETE FROM device_session_credentials WHERE family_id IN (
        SELECT id FROM device_sessions WHERE account_id = subject_id);
    DELETE FROM native_recovery_handles WHERE account_id = subject_id;
    DELETE FROM device_sessions WHERE account_id = subject_id;
    DELETE FROM player_mfa_reset_requests WHERE account_id = subject_id;
    DELETE FROM support_mfa_reset_evidence WHERE account_id = subject_id;

    DELETE FROM tickets WHERE account_id = subject_id;
    UPDATE support_appeal_workflows SET message = '[removed]'
        WHERE owner_id = subject_id AND message IS NOT NULL;
    DELETE FROM ticket_screenshots WHERE uploader_id = subject_id;
    DELETE FROM ticket_messages WHERE author_account_id = subject_id AND author_kind = 'user';

    -- Retain references needed by other users' posts and moderation records.
    UPDATE forum_posts SET body = '[removed]', quote_id = NULL,
        deleted_at = coalesce(deleted_at, disposed_at_time) WHERE author_id = subject_id;
    UPDATE forum_threads SET title = '[removed]' WHERE author_id = subject_id;

    DELETE FROM pd_party_reports WHERE account_id = subject_id OR post_id IN (
        SELECT id FROM pd_party_posts WHERE account_id = subject_id);
    DELETE FROM pd_party_posts WHERE account_id = subject_id;
    DELETE FROM pd_journal_push_queue WHERE subscription_id IN (
        SELECT id FROM pd_journal_push_subscriptions WHERE account_id = subject_id);
    DELETE FROM hireling_commands WHERE account_id = subject_id;
    DELETE FROM hireling_expeditions WHERE account_id = subject_id;
    DELETE FROM hirelings WHERE account_id = subject_id;

    DELETE FROM account_backup_emails WHERE account_id = subject_id;
    DELETE FROM account_badge_selections WHERE account_id = subject_id;
    DELETE FROM account_consents WHERE account_id = subject_id;
    DELETE FROM account_email_tokens WHERE account_id = subject_id;
    DELETE FROM account_mfa_tokens WHERE account_id = subject_id;
    DELETE FROM account_mfa_totp WHERE account_id = subject_id;
    DELETE FROM account_notification_prefs WHERE account_id = subject_id;
    DELETE FROM account_passkeys WHERE account_id = subject_id;
    DELETE FROM account_password_resets WHERE account_id = subject_id;
    DELETE FROM account_privacy_events WHERE account_id = subject_id;
    DELETE FROM account_recovery_codes WHERE account_id = subject_id;
    DELETE FROM account_recovery_key_events WHERE account_id = subject_id;
    DELETE FROM account_recovery_keys WHERE account_id = subject_id;
    DELETE FROM account_roles WHERE account_id = subject_id;
    DELETE FROM credential_security_events WHERE account_id = subject_id;
    DELETE FROM admin_control_step_up_attempts WHERE account_id = subject_id;
    DELETE FROM world_operation_planning_grants WHERE account_id = subject_id;
    DELETE FROM security_events WHERE account_id = subject_id;
    DELETE FROM web_sessions WHERE account_id = subject_id;
    DELETE FROM web_known_devices WHERE account_id = subject_id;
    DELETE FROM native_admissions WHERE account_id = subject_id;
    DELETE FROM native_login_challenges WHERE account_id = subject_id;
    DELETE FROM native_recoveries WHERE account_id = subject_id;
    DELETE FROM oauth_authorization_codes WHERE account_id = subject_id;
    DELETE FROM oauth_security_events WHERE account_id = subject_id;
    DELETE FROM oauth_token_families WHERE account_id = subject_id;
    DELETE FROM notifications WHERE account_id = subject_id;
    DELETE FROM journal_export_requests WHERE account_id = subject_id;
    DELETE FROM newsletter_campaign_recipients WHERE account_id = subject_id;
    DELETE FROM player_notes WHERE account_id = subject_id;
    DELETE FROM player_report_submission_limits WHERE account_id = subject_id;
    UPDATE player_reports SET target_reference = '[removed]', evidence_summary = NULL,
        status = 'closed', public_outcome = '[removed]', moderator_notes = NULL,
        assigned_to = NULL, forum_post_id = NULL
        WHERE reporter_account_id = subject_id;
    DELETE FROM atlas_private_markers WHERE account_id = subject_id;
    DELETE FROM atlas_map_reports WHERE account_id = subject_id;
    DELETE FROM character_create_web_limits WHERE account_id = subject_id;
    DELETE FROM character_profile_events WHERE account_id = subject_id;
    DELETE FROM character_profiles WHERE account_id = subject_id;
    DELETE FROM collection_battles WHERE account_id = subject_id;
    DELETE FROM collection_decks WHERE account_id = subject_id;
    DELETE FROM collection_pvp_entries WHERE account_id = subject_id;
    DELETE FROM collection_pvp_owned_decks WHERE account_id = subject_id;
    DELETE FROM forum_mail_batches WHERE account_id = subject_id;
    DELETE FROM forum_mutation_limits WHERE account_id = subject_id;
    DELETE FROM forum_profiles WHERE account_id = subject_id;
    DELETE FROM forum_read_markers WHERE account_id = subject_id;
    DELETE FROM forum_subscriptions WHERE account_id = subject_id;
    DELETE FROM hireling_weekly_limits WHERE account_id = subject_id;
    DELETE FROM league_predictions WHERE account_id = subject_id;
    DELETE FROM loyalty_state WHERE account_id = subject_id;
    DELETE FROM pass_challenge_progress WHERE account_id = subject_id;
    DELETE FROM pass_events WHERE account_id = subject_id;
    DELETE FROM pd_journal_goals WHERE account_id = subject_id;
    DELETE FROM pd_journal_push_subscriptions WHERE account_id = subject_id;
    DELETE FROM pd_journal_reminder_preferences WHERE account_id = subject_id;
    DELETE FROM pd_places_preferences WHERE account_id = subject_id;
    DELETE FROM pd_price_overrides WHERE account_id = subject_id;
    DELETE FROM pd_progress_goals WHERE account_id = subject_id;
    DELETE FROM pd_reminders WHERE account_id = subject_id;
    DELETE FROM pd_report_deliveries WHERE account_id = subject_id;
    DELETE FROM pd_report_notes WHERE account_id = subject_id;
    DELETE FROM pd_report_preferences WHERE account_id = subject_id;
    DELETE FROM pd_scoped_reminders WHERE account_id = subject_id;
    DELETE FROM pd_weekly_notes WHERE account_id = subject_id;
    DELETE FROM puzzles_answers WHERE account_id = subject_id;
    DELETE FROM puzzles_streaks WHERE account_id = subject_id;
    DELETE FROM referral_activity WHERE account_id = subject_id;
    DELETE FROM referral_campaign_rewards WHERE account_id = subject_id;
    DELETE FROM referral_links WHERE account_id = subject_id;
    DELETE FROM referral_loyalty_credits WHERE account_id = subject_id;
    DELETE FROM stats_g4_opt_ins WHERE account_id = subject_id;
    DELETE FROM stats_watch_budgets WHERE account_id = subject_id;
    DELETE FROM stats_watch_deliveries WHERE account_id = subject_id;
    DELETE FROM stats_watches WHERE account_id = subject_id;
    DELETE FROM wallet_lifted_credential_events WHERE account_id = subject_id;
    DELETE FROM passkey_ceremonies WHERE account_id = subject_id;
    DELETE FROM bazaar_notification_outbox WHERE recipient_id = subject_id;
    DELETE FROM bazaar_history_dismissals WHERE account = subject_id;
    DELETE FROM bazaar_history_preferences WHERE account = subject_id;
    DELETE FROM bazaar_history_searches WHERE account = subject_id;
    DELETE FROM bazaar_history_watches WHERE account = subject_id;
    DELETE FROM bazaar_saved_searches WHERE account = subject_id;
    DELETE FROM bazaar_watches WHERE account = subject_id;
    DELETE FROM referral_email_refusals WHERE inviter_id = subject_id;
    DELETE FROM referral_campaign_invitations WHERE inviter_id = subject_id OR invitee_id = subject_id;
    DELETE FROM referral_invitations WHERE inviter_id = subject_id OR invitee_id = subject_id;
    DELETE FROM news_discussion_replies WHERE author_id = subject_id;

    UPDATE accounts SET display_name = '', locale = 'en', mail_locale = NULL,
        email_change_blocked_until = '-infinity'
        WHERE id = subject_id;

    -- Checkout URLs can carry bearer material. Keep linked accounting and
    -- disposition evidence usable for provider and ledger replay.
    UPDATE stripe_checkouts SET checkout_url = NULL WHERE order_id IN (
        SELECT id FROM coin_purchase_orders WHERE payer_account_id = subject_id);
    UPDATE coin_purchase_orders SET character_id = NULL WHERE payer_account_id = subject_id;
    UPDATE coin_purchase_quotes SET character_id = NULL WHERE payer_account_id = subject_id;

    FOR payment IN
        SELECT p.id, greatest(p.updated_at, p.created_at,
            (SELECT max(greatest(e.created_at, e.updated_at)) FROM payment_events e WHERE e.intent_id = p.id),
            (SELECT max(greatest(i.created_at, i.updated_at)) FROM invoices i WHERE i.intent_id = p.id))
            AS last_activity
        FROM payment_intents p
        WHERE p.account_id = subject_id AND p.tax_expires_at IS NULL
          AND p.state IN ('succeeded', 'failed', 'refunded', 'chargeback')
          AND NOT EXISTS (SELECT 1 FROM coin_purchase_orders o WHERE o.payment_intent_id = p.id)
          AND NOT EXISTS (SELECT 1 FROM store_web_topups t
                          WHERE p.id IN (t.payment_intent_id, t.intended_payment_intent_id))
          AND NOT EXISTS (SELECT 1 FROM commerce_refunds r WHERE r.intent_id = p.id)
          AND NOT EXISTS (SELECT 1 FROM wallet_operations o WHERE o.id = p.id)
          AND NOT EXISTS (
              SELECT 1 FROM outbox j WHERE j.kind = 'wallet.top_up'
                AND j.idempotency_key = p.id::text AND j.state IN ('pending', 'running')
          )
        FOR UPDATE OF p
    LOOP
        anonymous_id := gen_random_uuid();
        DELETE FROM outbox WHERE kind = 'wallet.top_up' AND idempotency_key = payment.id::text;
        UPDATE payment_events SET provider_event_id =
            'sha256:' || encode(sha256(convert_to(provider_event_id, 'UTF8')), 'hex')
            WHERE intent_id = payment.id;
        UPDATE invoices SET account_id = anonymous_id WHERE intent_id = payment.id;
        UPDATE payment_intents SET account_id = anonymous_id,
            provider_reference = 'sha256:' || encode(sha256(convert_to(provider_reference, 'UTF8')), 'hex'),
            tax_expires_at = (payment.last_activity AT TIME ZONE 'UTC' + interval '5 years') AT TIME ZONE 'UTC'
            WHERE id = payment.id;
    END LOOP;

    UPDATE account_terminations SET disposed_at = disposed_at_time,
        disposal_audit_id = disposal_event_id, disposal_addresses = NULL
        WHERE id = closure_id;
    -- The closure marker correlates an audit row without publishing a subject.
    INSERT INTO audit_log(id, action, target, before, after, request_id)
    VALUES (disposal_event_id, 'identity.account_disposed', 'platform-retention', '{}', '{}', uuidv7());
    RETURN true;
END;
$$;
