-- A mailbox can be reassigned. Keep recipient evidence with the invitation
-- or delivery attempt that established it, never infer it from closure hashes.
ALTER TABLE referral_email_invitations
    ADD COLUMN recipient_account_id uuid,
    ADD COLUMN can_attribute_recipient boolean;
-- NULL means pre-migration, TRUE means tracked and FALSE means shared.
ALTER TABLE referral_email_invitations ALTER COLUMN can_attribute_recipient SET DEFAULT true;
ALTER TABLE referral_email_attempts ADD COLUMN recipient_account_id uuid;
ALTER TABLE staff_invitations ADD COLUMN issued_to_account_id uuid;

CREATE INDEX referral_email_invitation_recipient_account
    ON referral_email_invitations(recipient_account_id) WHERE recipient_account_id IS NOT NULL;
CREATE INDEX referral_email_attempt_recipient_account
    ON referral_email_attempts(recipient_account_id) WHERE recipient_account_id IS NOT NULL;
CREATE INDEX staff_invitation_issued_to_account
    ON staff_invitations(issued_to_account_id) WHERE issued_to_account_id IS NOT NULL;
CREATE INDEX staff_invitation_acceptance_actor
    ON audit_log(actor, target) WHERE action = 'rbac.invitation.accepted';

-- Capture a verified current owner at issuance. Acceptance is recorded in
-- the existing audit and can belong to a different account after reassignment.
CREATE FUNCTION staff_invitation_record_recipient() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    SELECT id INTO NEW.issued_to_account_id FROM accounts
    WHERE lower(email) = NEW.email AND email_verified_at IS NOT NULL;
    RETURN NEW;
END;
$$;
CREATE TRIGGER staff_invitation_record_recipient
    BEFORE INSERT ON staff_invitations FOR EACH ROW
    EXECUTE FUNCTION staff_invitation_record_recipient();

-- A resend can reach a different mailbox owner. Retain shared history
-- even when an older producer queues another attempt during deployment.
CREATE FUNCTION referral_email_mark_reissue() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE referral_email_invitations i
    SET can_attribute_recipient = false, recipient_account_id = NULL
    WHERE i.id = NEW.invitation_id AND i.kind = 'new' AND i.can_attribute_recipient
      AND EXISTS (SELECT FROM referral_email_attempts a WHERE a.invitation_id = i.id);
    RETURN NEW;
END;
$$;
CREATE TRIGGER referral_email_mark_reissue
    BEFORE INSERT ON referral_email_attempts FOR EACH ROW
    EXECUTE FUNCTION referral_email_mark_reissue();

-- A new signup or browser redemption proves which account used this exact
-- code. Legacy codes may already have been used by a different account.
-- If a tracked code ever acquires multiple owners, preserve shared history
-- until its inviter closes.
CREATE FUNCTION referral_email_record_recipient(code uuid, recipient_id uuid)
RETURNS void LANGUAGE sql AS $$
    UPDATE referral_email_invitations
    SET can_attribute_recipient = recipient_account_id IS NULL,
        recipient_account_id = CASE WHEN recipient_account_id IS NULL THEN recipient_id END
    WHERE id = code AND kind = 'new' AND can_attribute_recipient
      AND recipient_id IS NOT NULL AND recipient_account_id IS DISTINCT FROM recipient_id;
$$;

CREATE OR REPLACE FUNCTION referral_campaign_signup(a uuid,code text) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE owner uuid; invitation_time timestamptz; recipient text; token uuid; phase integer; emailed boolean;
BEGIN
    IF NOT referral_deployment_enabled() THEN RETURN false; END IF;
    IF NOT EXISTS(SELECT 1 FROM referral_campaign_settings WHERE enabled) THEN RETURN false; END IF;
    BEGIN token := code::uuid;
    EXCEPTION WHEN invalid_text_representation THEN RETURN false; END;
    IF uuid_extract_version(token) IS DISTINCT FROM 7 OR uuid_extract_version(a) IS DISTINCT FROM 7 THEN RETURN false; END IF;
    SELECT account_id,created_at,NULL::text INTO owner,invitation_time,recipient
        FROM referral_links WHERE referral_links.code=token;
    IF NOT FOUND THEN
        SELECT inviter_id,created_at,referral_email_invitations.recipient INTO owner,invitation_time,recipient
            FROM referral_email_invitations WHERE id=token AND kind='new' AND referral_email_code_open(id,created_at);
    END IF;
    IF owner IS NULL OR owner=a THEN RETURN false; END IF;
    emailed := recipient IS NOT NULL;
    -- Validate before preparing locks, then revalidate under 5600. Invalid or
    -- already-bound session codes must not expand a transaction's account set.
    FOR phase IN 1..2 LOOP
        IF emailed AND NOT referral_email_code_open(token,invitation_time) THEN RETURN false; END IF;
        IF (SELECT count(*) FROM accounts WHERE id IN (a,owner) AND account_value_eligible(id))<>2 THEN RETURN false; END IF;
        IF EXISTS(SELECT 1 FROM referral_campaign_invitations WHERE invitee_id=a) THEN
            RETURN EXISTS(SELECT 1 FROM referral_campaign_invitations WHERE invitee_id=a AND inviter_id=owner AND kind='new');
        END IF;
        IF NOT EXISTS(SELECT 1 FROM accounts WHERE id=a AND created_at>=invitation_time
            AND created_at>clock_timestamp()-interval '7 days'
            AND (recipient IS NULL OR lower(email)=recipient))
            OR EXISTS(SELECT 1 FROM store_orders WHERE account_id=a) THEN RETURN false; END IF;
        IF community_referral_ancestry_denied(owner,a)
            OR EXISTS(SELECT 1 FROM referral_invitations WHERE invitee_id=a) THEN RETURN false; END IF;
        IF phase=1 THEN
            -- A verified login must bind or abort: deferring to the worker lets
            -- a first purchase commit before attribution and makes it ineligible.
            PERFORM referral_campaign_lock(ARRAY[a,owner]);
        END IF;
    END LOOP;
    INSERT INTO referral_campaign_invitations(inviter_id,invitee_id,kind) VALUES(owner,a,'new');
    IF emailed THEN PERFORM referral_email_record_recipient(token,a); END IF;
    PERFORM referral_campaign_reward('starter:'||i.id,a,'starter',3,NULL,b.created_at+interval '7 days')
        FROM referral_campaign_invitations i JOIN accounts b ON b.id=i.invitee_id WHERE i.invitee_id=a;
    RETURN true;
END $$;

CREATE OR REPLACE FUNCTION platform_dispose_account_private_records(closure_id uuid) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    subject_id uuid;
    referral_ids uuid[];
    disposed_at_time timestamptz := statement_timestamp();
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

    PERFORM 1
    FROM account_terminations t
    WHERE t.id = closure_id AND t.cancelled_at IS NULL AND t.disposed_at IS NULL
      AND t.finalized_at <= disposed_at_time - interval '720 hours'
    FOR UPDATE;
    IF NOT FOUND THEN
        RETURN false;
    END IF;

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
    -- Lock the exact parents before deleting attempts so new FK references
    -- cannot slip between the child and parent deletes. A mail worker holding
    -- an attempt lock finishes first, or the whole disposal is retried.
    SELECT ARRAY(
        SELECT i.id FROM referral_email_invitations i
        WHERE i.inviter_id = subject_id OR i.recipient_account_id = subject_id
           OR (i.kind = 'returning' AND i.can_attribute_recipient AND i.recipient_account_id IS NULL
               AND EXISTS (SELECT FROM referral_email_attempts a
                           WHERE a.invitation_id = i.id AND a.recipient_account_id = subject_id))
        ORDER BY i.id FOR UPDATE OF i NOWAIT
    ) INTO referral_ids;
    -- Recheck with the parents locked. A returning resend can share the
    -- original code while belonging to another account or to an unknown legacy
    -- recipient. Keep its code and erase only this subject's attributed attempts.
    SELECT ARRAY(
        SELECT i.id FROM referral_email_invitations i
        WHERE i.id = ANY(referral_ids) AND (i.inviter_id = subject_id OR NOT EXISTS (
            SELECT FROM referral_email_attempts a WHERE a.invitation_id = i.id
              AND i.kind = 'returning' AND a.recipient_account_id IS DISTINCT FROM subject_id
        ))
    ) INTO referral_ids;
    PERFORM 1 FROM referral_email_attempts
        WHERE inviter_id = subject_id OR recipient_account_id = subject_id
           OR invitation_id = ANY(referral_ids)
        ORDER BY id FOR UPDATE NOWAIT;
    DELETE FROM referral_email_attempts
        WHERE inviter_id = subject_id OR recipient_account_id = subject_id
           OR invitation_id = ANY(referral_ids);
    DELETE FROM referral_email_invitations WHERE id = ANY(referral_ids);
    -- A returning code can have delivery attempts for a later mailbox owner.
    UPDATE referral_email_invitations SET recipient_account_id = NULL
        WHERE recipient_account_id = subject_id;

    -- A staff-assisted address replacement can release a mailbox before the
    -- invitation expires. Serialize disposal of its two possible recipients
    -- so the second closure can erase the shared row.
    PERFORM 1 FROM staff_invitations i WHERE i.inviter = subject_id
        OR i.issued_to_account_id = subject_id
        OR (i.accepted_at IS NOT NULL AND EXISTS (
            SELECT FROM audit_log a WHERE a.action = 'rbac.invitation.accepted'
              AND a.actor = subject_id AND a.target = i.id::text
        ))
        ORDER BY i.id FOR UPDATE OF i NOWAIT;
    DELETE FROM staff_invitations i WHERE i.inviter = subject_id
        OR (i.accepted_at IS NULL AND i.issued_to_account_id = subject_id)
        OR (i.accepted_at IS NOT NULL AND EXISTS (
            SELECT FROM audit_log a WHERE a.action = 'rbac.invitation.accepted'
              AND a.target = i.id::text
              AND (
                  (a.actor = subject_id AND (i.issued_to_account_id IS NULL OR i.issued_to_account_id = subject_id))
                  OR (i.issued_to_account_id = subject_id AND EXISTS (
                      SELECT FROM account_terminations t WHERE t.account_id = a.actor AND t.disposed_at IS NOT NULL
                  ))
              )
        ));
    UPDATE staff_invitations SET issued_to_account_id = NULL WHERE issued_to_account_id = subject_id;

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

-- Older closures can still use independently verified invitation IDs.
CREATE OR REPLACE FUNCTION platform_erase_legacy_invitations(
    closure_id uuid, referral_targets uuid[], staff_targets uuid[]
) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE
    subject_id uuid;
    closed_at timestamptz;
    referral_ids uuid[];
    removed_referrals bigint;
    removed_staff bigint;
BEGIN
    IF referral_targets IS NULL OR staff_targets IS NULL
        OR cardinality(referral_targets) + cardinality(staff_targets) NOT BETWEEN 1 AND 100 THEN
        RAISE EXCEPTION 'Expected 1 to 100 verified invitation IDs' USING ERRCODE = '22023';
    END IF;

    SELECT a.id INTO subject_id FROM accounts a JOIN account_terminations t ON t.account_id = a.id
    WHERE t.id = closure_id AND a.status = 'closed' FOR UPDATE OF a;
    IF NOT FOUND THEN
        RETURN 0;
    END IF;

    SELECT t.finalized_at INTO closed_at FROM account_terminations t
    WHERE t.id = closure_id AND t.cancelled_at IS NULL AND t.disposal_addresses IS NULL
      AND t.finalized_at <= statement_timestamp() - interval '720 hours'
    FOR UPDATE;
    IF NOT FOUND THEN
        RETURN 0;
    END IF;

    -- Lock invitation rows before removing their attempts. The attempt's
    -- foreign key prevents new references until erasure commits.
    SELECT ARRAY(
        SELECT id FROM referral_email_invitations
        WHERE id = ANY(referral_targets) AND created_at <= closed_at
        ORDER BY id FOR UPDATE
    ) INTO referral_ids;
    -- Explicit operator evidence can resolve untracked rows. It cannot
    -- override an account attribution already present in the database.
    SELECT ARRAY(
        SELECT i.id FROM referral_email_invitations i
        WHERE i.id = ANY(referral_ids) AND (
            i.inviter_id = subject_id OR (
                i.can_attribute_recipient IS DISTINCT FROM false
                AND (i.recipient_account_id IS NULL OR i.recipient_account_id = subject_id)
                AND NOT EXISTS (
                    SELECT FROM referral_email_attempts a WHERE a.invitation_id = i.id
                      AND a.recipient_account_id <> subject_id
                )
            )
        )
    ) INTO referral_ids;
    PERFORM 1 FROM referral_email_attempts WHERE invitation_id = ANY(referral_ids)
        ORDER BY id FOR UPDATE NOWAIT;
    DELETE FROM referral_email_attempts WHERE invitation_id = ANY(referral_ids);
    DELETE FROM referral_email_invitations WHERE id = ANY(referral_ids);
    GET DIAGNOSTICS removed_referrals = ROW_COUNT;

    -- Take a fresh statement snapshot after locking: an acceptance that
    -- committed while acquiring these locks also committed its audit evidence.
    PERFORM 1 FROM staff_invitations WHERE id = ANY(staff_targets) ORDER BY id FOR UPDATE NOWAIT;
    DELETE FROM staff_invitations i WHERE i.id = ANY(staff_targets) AND i.created_at <= closed_at
      AND (i.inviter = subject_id OR (
          (i.accepted_at IS NOT NULL
           AND (i.issued_to_account_id IS NULL OR i.issued_to_account_id = subject_id)
           AND NOT EXISTS (
              SELECT FROM audit_log a WHERE a.action = 'rbac.invitation.accepted'
                AND a.target = i.id::text AND a.actor <> subject_id
          ))
          OR (i.accepted_at IS NULL AND (i.issued_to_account_id IS NULL OR i.issued_to_account_id = subject_id))
      ));
    GET DIAGNOSTICS removed_staff = ROW_COUNT;

    RETURN removed_referrals + removed_staff;
END;
$$;
