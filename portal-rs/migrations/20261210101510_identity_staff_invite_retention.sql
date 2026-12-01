-- Retain a keyed request proof when an invite is redacted or erased.
-- A null proof reserves older keys whose original request cannot be recovered.
ALTER TABLE staff_invites ADD COLUMN request_proof bytea
    CHECK (octet_length(request_proof) = 32);
CREATE INDEX staff_invites_missing_request_proof ON staff_invites (id)
    WHERE request_key IS NOT NULL AND request_proof IS NULL AND email <> '[redacted]';

CREATE TABLE staff_invite_erased_requests (
    invited_by uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    request_key uuid NOT NULL,
    invite_id uuid NOT NULL,
    request_proof bytea CHECK (octet_length(request_proof) = 32),
    PRIMARY KEY (invited_by, request_key)
);

CREATE FUNCTION platform_keep_staff_invite_request() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.request_key IS NOT NULL THEN
        INSERT INTO staff_invite_erased_requests(invited_by, request_key, invite_id, request_proof)
        SELECT OLD.invited_by, OLD.request_key, OLD.id, OLD.request_proof
        FROM accounts a WHERE a.id = OLD.invited_by AND a.status <> 'closed'
        ON CONFLICT (invited_by, request_key) DO NOTHING;
    END IF;
    RETURN OLD;
END;
$$;

CREATE TRIGGER staff_invite_keep_request
AFTER DELETE ON staff_invites
FOR EACH ROW EXECUTE FUNCTION platform_keep_staff_invite_request();

-- A previous writer restored during rollback still cannot reissue an erased key.
CREATE FUNCTION platform_reject_erased_staff_invite_request() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (
        SELECT FROM staff_invite_erased_requests r
        WHERE r.invited_by = NEW.invited_by AND r.request_key = NEW.request_key
    ) THEN
        RAISE EXCEPTION 'Staff invitation request already issued' USING ERRCODE = '23505';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER staff_invite_reject_erased_request
BEFORE INSERT ON staff_invites
FOR EACH ROW WHEN (NEW.request_key IS NOT NULL)
EXECUTE FUNCTION platform_reject_erased_staff_invite_request();

CREATE INDEX staff_invites_acceptor ON staff_invites (accepted_by)
    WHERE accepted_by IS NOT NULL;
CREATE INDEX staff_invites_issuance_recipient ON staff_invites (recipient_at_issuance)
    WHERE recipient_at_issuance IS NOT NULL AND email <> '[redacted]';

CREATE INDEX audit_log_staff_invitation_acceptance ON audit_log (target, actor)
    WHERE action = 'rbac.invitation.accepted';

-- Staff invitation rows and their jobs are handled by the lease-aware outer function.
CREATE OR REPLACE FUNCTION platform_dispose_account_private_records(closure_id uuid) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    subject_id uuid;
    address_digests bytea[];
    closed_at timestamptz;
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

    SELECT t.disposal_addresses, t.finalized_at INTO address_digests, closed_at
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

CREATE OR REPLACE FUNCTION platform_erase_legacy_invitations(
    closure_id uuid, referral_targets uuid[], staff_targets uuid[]
) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE
    subject_id uuid;
    closed_at timestamptz;
    invite_id uuid;
    job_id uuid;
    live_lease boolean;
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
    DELETE FROM referral_email_attempts WHERE invitation_id = ANY(referral_ids);
    DELETE FROM referral_email_invitations WHERE id = ANY(referral_ids);
    GET DIAGNOSTICS removed_referrals = ROW_COUNT;

    removed_staff := 0;
    FOR invite_id IN
        SELECT i.id FROM staff_invitations i
        WHERE i.id = ANY(staff_targets) AND i.created_at <= closed_at
          AND (i.inviter = subject_id OR i.accepted_at IS NULL OR EXISTS (
              SELECT FROM audit_log al WHERE al.action = 'rbac.invitation.accepted'
                AND al.target = i.id::text AND al.actor = subject_id
          ))
        ORDER BY i.id FOR UPDATE OF i SKIP LOCKED
    LOOP
        BEGIN
            SELECT o.id, o.state = 'running' AND o.leased_until > clock_timestamp()
            INTO job_id, live_lease FROM outbox o
            WHERE o.kind = 'email.staff_invitation' AND o.idempotency_key = invite_id::text
            FOR UPDATE NOWAIT;
            IF live_lease THEN
                CONTINUE;
            END IF;
            DELETE FROM outbox WHERE id = job_id;
            DELETE FROM staff_invitations WHERE id = invite_id;
            removed_staff := removed_staff + 1;
        EXCEPTION WHEN lock_not_available THEN
            NULL;
        END;
    END LOOP;

    RETURN removed_referrals + removed_staff;
END;
$$;

CREATE FUNCTION platform_dispose_account_with_staff_invites(
    closure_id uuid, verified_invite_ids uuid[], preserve_retry boolean
) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    subject_id uuid;
    already_disposed boolean;
    address_digests bytea[];
    closed_at timestamptz;
    invite_ids uuid[] := '{}';
    invite_keys text[] := '{}';
    legacy_ids uuid[] := '{}';
    job record;
    locked_jobs uuid[] := '{}';
    defer_disposal boolean := false;
BEGIN
    IF verified_invite_ids IS NOT NULL AND (
        cardinality(verified_invite_ids) NOT BETWEEN 1 AND 100
        OR EXISTS (SELECT 1 FROM unnest(verified_invite_ids) AS target(id) WHERE target.id IS NULL)
    ) THEN
        RAISE EXCEPTION 'Expected 1 to 100 verified staff invitation IDs' USING ERRCODE = '22023';
    END IF;

    SELECT a.id INTO subject_id
    FROM accounts a JOIN account_terminations t ON t.account_id = a.id
    WHERE t.id = closure_id AND a.status = 'closed'
      AND t.finalized_at <= statement_timestamp() - interval '720 hours'
      AND t.cancelled_at IS NULL
    FOR UPDATE OF a SKIP LOCKED;
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    SELECT t.disposed_at IS NOT NULL, t.disposal_addresses, t.finalized_at
    INTO already_disposed, address_digests, closed_at
    FROM account_terminations t
    WHERE t.id = closure_id AND t.cancelled_at IS NULL
      AND t.finalized_at <= statement_timestamp() - interval '720 hours'
    FOR UPDATE;
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    IF verified_invite_ids IS NOT NULL AND (NOT already_disposed OR address_digests IS NOT NULL) THEN
        RETURN false;
    END IF;

    -- A worker claims, renews and finishes by updating the same outbox row.
    -- If a worker owns a row lock or a live lease, leave every payload intact.
    -- Otherwise the locks keep SKIP LOCKED claimers out through deletion.
    BEGIN
        IF verified_invite_ids IS NOT NULL THEN
            SELECT ARRAY(
                SELECT i.id FROM staff_invites i
                WHERE i.id = ANY(verified_invite_ids) AND i.created_at <= closed_at
                  AND i.recipient_at_issuance IS NULL
                  AND (i.accepted_by IS NULL OR i.accepted_by = subject_id OR i.invited_by = subject_id)
                ORDER BY i.id FOR UPDATE NOWAIT
            ) INTO invite_ids;
        ELSIF NOT already_disposed THEN
            SELECT ARRAY(
                SELECT i.id FROM staff_invites i
                WHERE i.invited_by = subject_id OR i.accepted_by = subject_id
                   OR (i.created_at <= closed_at AND i.recipient_at_issuance = subject_id
                       AND i.email <> '[redacted]')
                ORDER BY i.id FOR UPDATE NOWAIT
            ) INTO invite_ids;

            SELECT ARRAY(
                SELECT i.id FROM staff_invitations i
                WHERE i.inviter = subject_id
                   OR (i.accepted_at IS NOT NULL AND EXISTS (
                       SELECT FROM audit_log al WHERE al.action = 'rbac.invitation.accepted'
                         AND al.target = i.id::text AND al.actor = subject_id
                   ))
                   OR (i.accepted_at IS NULL AND i.created_at <= closed_at
                       AND sha256(convert_to(lower(i.email), 'UTF8')) = ANY(address_digests))
                ORDER BY i.id FOR UPDATE NOWAIT
            ) INTO legacy_ids;
        END IF;
        invite_keys := invite_ids::text[];

        IF preserve_retry AND EXISTS (
            SELECT FROM staff_invites i JOIN accounts issuer ON issuer.id = i.invited_by
            WHERE i.id = ANY(invite_ids) AND issuer.status <> 'closed'
              AND i.invited_by <> subject_id AND i.request_key IS NOT NULL
              AND i.email <> '[redacted]' AND i.request_proof IS NULL
        ) THEN
            UPDATE account_terminations SET disposal_attempted_at = clock_timestamp()
            WHERE id = closure_id AND NOT already_disposed;
            RETURN false;
        END IF;

        FOR job IN
            SELECT o.id, o.state, o.leased_until
            FROM outbox o
            WHERE (o.kind = 'email.staff-invite' AND o.idempotency_key = ANY(invite_keys))
               OR (o.kind = 'email.staff_invitation' AND o.idempotency_key = ANY(legacy_ids::text[]))
               OR (verified_invite_ids IS NULL AND (
                    (o.kind IN ('email.verify', 'email.password-reset', 'email.account_exists')
                     AND o.payload->>'account_id' = subject_id::text)
                    OR (o.kind = 'notify.email' AND EXISTS (
                        SELECT FROM email_outbox e WHERE e.account_id = subject_id
                          AND (e.id::text = o.idempotency_key OR e.id::text = o.payload #>> '{}')))
                    OR EXISTS (
                        SELECT FROM operational_mail_recipients r
                        WHERE r.job_id = o.id AND (r.account_id = subject_id OR r.mail_id IN (
                            SELECT id FROM email_outbox WHERE account_id = subject_id)))
               ))
            ORDER BY o.id FOR UPDATE OF o NOWAIT
        LOOP
            IF job.state = 'running' AND job.leased_until > clock_timestamp() THEN
                defer_disposal := true;
                EXIT;
            END IF;
            locked_jobs := array_append(locked_jobs, job.id);
        END LOOP;
    EXCEPTION WHEN lock_not_available THEN
        defer_disposal := true;
    END;

    IF defer_disposal THEN
        -- Rotate past deferred closures in the existing bounded worker sweep.
        UPDATE account_terminations SET disposal_attempted_at = clock_timestamp()
        WHERE id = closure_id AND NOT already_disposed;
        RETURN false;
    END IF;

    DELETE FROM outbox WHERE id = ANY(locked_jobs);
    IF verified_invite_ids IS NOT NULL THEN
        DELETE FROM staff_invites WHERE id = ANY(invite_ids);
        RETURN FOUND;
    END IF;

    -- Explicit cleanup of a closure disposed by the old function only removes
    -- the residual mail. Retain the prior closure marker and audit event.
    IF already_disposed THEN
        RETURN FOUND;
    END IF;
    -- The recorded acceptor keeps their grant history. The address belongs
    -- to the issuance record being disposed; the acceptance evidence is unchanged.
    UPDATE staff_invites SET email = '[redacted]'
    WHERE id = ANY(invite_ids) AND invited_by <> subject_id
      AND accepted_by IS NOT NULL AND accepted_by <> subject_id;
    DELETE FROM staff_invites
    WHERE id = ANY(invite_ids) AND (invited_by = subject_id OR accepted_by = subject_id OR accepted_by IS NULL);
    DELETE FROM staff_invitations WHERE id = ANY(legacy_ids);
    IF NOT platform_dispose_account_records(closure_id) THEN
        RAISE EXCEPTION 'Account disposal lost the locked closure';
    END IF;
    RETURN true;
END;
$$;

CREATE OR REPLACE FUNCTION platform_dispose_account_with_staff_invites(closure_id uuid, verified_invite_ids uuid[])
RETURNS boolean LANGUAGE sql AS $$
    SELECT platform_dispose_account_with_staff_invites(closure_id, verified_invite_ids, false);
$$;

CREATE FUNCTION platform_redact_expired_staff_invite_recipients(batch_size bigint, preserve_retry boolean) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE
    invite record;
    job_id uuid;
    live_lease boolean;
BEGIN
    IF batch_size IS NULL OR batch_size NOT BETWEEN 1 AND 1000 THEN
        RAISE EXCEPTION 'invalid staff invitation retention batch size' USING ERRCODE = '22023';
    END IF;

    FOR invite IN
        WITH disposed AS NOT MATERIALIZED (
            SELECT t.account_id, t.finalized_at FROM account_terminations t
            WHERE t.disposed_at IS NOT NULL AND t.cancelled_at IS NULL
        ), candidates AS (
            SELECT i.id FROM staff_invites i
            WHERE i.accepted_by IS NULL AND i.recipient_at_issuance IS NULL
              AND i.email <> '[redacted]'
              AND i.expires_at <= statement_timestamp() - interval '840 hours'
            UNION
            SELECT i.id FROM disposed t JOIN staff_invites i ON i.accepted_by = t.account_id
            UNION
            SELECT i.id FROM disposed t JOIN staff_invites i ON i.invited_by = t.account_id
            UNION
            SELECT i.id FROM disposed t JOIN staff_invites i ON i.recipient_at_issuance = t.account_id
            WHERE i.email <> '[redacted]' AND (i.created_at <= t.finalized_at
                   OR i.expires_at <= statement_timestamp() - interval '840 hours')
        )
        SELECT i.id FROM candidates c JOIN staff_invites i ON i.id = c.id
        JOIN accounts issuer ON issuer.id = i.invited_by
        WHERE (NOT preserve_retry OR issuer.status = 'closed' OR i.request_key IS NULL
               OR i.request_proof IS NOT NULL OR i.email = '[redacted]')
          AND NOT EXISTS (
              SELECT FROM outbox o
              WHERE o.kind = 'email.staff-invite' AND o.idempotency_key = i.id::text
                AND o.state = 'running' AND o.leased_until > statement_timestamp()
          )
        ORDER BY i.expires_at, i.id LIMIT batch_size FOR UPDATE OF i SKIP LOCKED
    LOOP
        BEGIN
            -- Match the disposal lock order. Recheck after locking because
            -- delivery may have claimed or renewed since candidate selection.
            SELECT o.id, o.state = 'running' AND o.leased_until > clock_timestamp()
            INTO job_id, live_lease
            FROM outbox o
            WHERE o.kind = 'email.staff-invite' AND o.idempotency_key = invite.id::text
            FOR UPDATE NOWAIT;
            IF live_lease THEN
                CONTINUE;
            END IF;
            DELETE FROM outbox WHERE id = job_id;
            -- Recheck the acceptor after acquiring the row lock. A redemption
            -- committing during candidate selection owns the surviving evidence.
            DELETE FROM staff_invites i WHERE i.id = invite.id AND EXISTS (
                SELECT FROM account_terminations t
                WHERE t.disposed_at IS NOT NULL AND t.cancelled_at IS NULL
                  AND (t.account_id IN (i.accepted_by, i.invited_by)
                       OR (i.accepted_by IS NULL AND t.account_id = i.recipient_at_issuance))
            );
            IF NOT FOUND THEN
                UPDATE staff_invites SET email = '[redacted]' WHERE id = invite.id AND email <> '[redacted]';
            END IF;
        EXCEPTION WHEN lock_not_available THEN
            -- Retry on a later sweep while allowing other invites to progress.
            NULL;
        END;
    END LOOP;

    -- Older legacy closures could also miss acceptors who changed address.
    FOR invite IN
        SELECT i.id FROM staff_invitations i
        WHERE i.accepted_at IS NOT NULL AND EXISTS (
            SELECT FROM audit_log al JOIN account_terminations t ON t.account_id = al.actor
            WHERE al.action = 'rbac.invitation.accepted' AND al.target = i.id::text
              AND t.disposed_at IS NOT NULL AND t.cancelled_at IS NULL
        )
          AND NOT EXISTS (
              SELECT FROM outbox o
              WHERE o.kind = 'email.staff_invitation' AND o.idempotency_key = i.id::text
                AND o.state = 'running' AND o.leased_until > statement_timestamp()
          )
        ORDER BY i.id LIMIT batch_size FOR UPDATE OF i SKIP LOCKED
    LOOP
        BEGIN
            SELECT o.id, o.state = 'running' AND o.leased_until > clock_timestamp()
            INTO job_id, live_lease
            FROM outbox o
            WHERE o.kind = 'email.staff_invitation' AND o.idempotency_key = invite.id::text
            FOR UPDATE NOWAIT;
            IF live_lease THEN
                CONTINUE;
            END IF;
            DELETE FROM outbox WHERE id = job_id;
            DELETE FROM staff_invitations WHERE id = invite.id;
        EXCEPTION WHEN lock_not_available THEN
            NULL;
        END;
    END LOOP;
END;
$$;

CREATE OR REPLACE FUNCTION platform_redact_expired_staff_invite_recipients(batch_size bigint)
RETURNS void LANGUAGE sql AS $$
    SELECT platform_redact_expired_staff_invite_recipients(batch_size, false);
$$;
