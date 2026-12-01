-- Keep the terminal publication when the account's current Game snapshot
-- moves to another closure. The status reader still binds it to the receipt
-- and current feed epoch.
CREATE TABLE plat3_closure_terminal_snapshots (
    termination_id uuid PRIMARY KEY REFERENCES plat3_closure_work(termination_id),
    epoch text NOT NULL,
    snapshot bytea NOT NULL CHECK (octet_length(snapshot) BETWEEN 1 AND 2048)
);

ALTER FUNCTION platform_dispose_account(uuid) RENAME TO platform_dispose_account_with_mail;

CREATE FUNCTION platform_dispose_account(closure_id uuid) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    subject_id uuid;
    opened_at timestamptz;
    closed_at timestamptz;
    already_disposed boolean;
    address_digests bytea[];
    referral_ids uuid[];
    staff_ids uuid[];
    staff_jobs uuid[];
    staff_delivery_live boolean;
BEGIN
    SELECT a.id, a.created_at INTO subject_id, opened_at
    FROM accounts a JOIN account_terminations t ON t.account_id = a.id
    WHERE t.id = closure_id AND a.status = 'closed' AND t.cancelled_at IS NULL
      AND t.finalized_at <= statement_timestamp() - interval '720 hours'
    FOR UPDATE OF a SKIP LOCKED;
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    SELECT t.finalized_at, t.disposed_at IS NOT NULL, t.disposal_addresses
    INTO closed_at, already_disposed, address_digests
    FROM account_terminations t
    WHERE t.id = closure_id AND t.cancelled_at IS NULL
      AND t.finalized_at <= statement_timestamp() - interval '720 hours'
    FOR UPDATE;
    IF NOT FOUND THEN
        RETURN false;
    END IF;
    IF already_disposed THEN
        RETURN platform_dispose_account_with_mail(closure_id);
    END IF;

    BEGIN
        -- Reconstruct primary ownership from installations and reverts.
        -- An unconfirmed target or a later owner's use of the mailbox does
        -- not attribute an invitation to this account.
        WITH changes AS (
            SELECT id, old_email, new_email, created_at, applied_at, reverted_at
            FROM account_email_changes
            WHERE account_id = subject_id AND kind = 'primary' AND applied_at <= closed_at
        ), staff_edits AS (
            SELECT id, created_at FROM audit_log
            WHERE action = 'players.account.edited' AND target = subject_id::text
              AND after->>'field' = 'email' AND created_at <= closed_at
        ), initial AS (
            -- A staff replacement bounds the preceding ownership interval.
            -- Only a subsequent change can identify the address it installed.
            SELECT DISTINCT ON (start.at) c.id, start.at, c.old_email
            FROM changes c
            CROSS JOIN LATERAL (
                SELECT greatest(opened_at, max(created_at)) AS at
                FROM staff_edits WHERE created_at <= c.created_at
            ) start
            ORDER BY start.at, c.applied_at, c.id
        ), transitions AS (
            SELECT id, created_at AS at, -1 AS step, NULL::text AS email FROM staff_edits
            UNION ALL
            SELECT id, at, 0, old_email FROM initial
            UNION ALL
            SELECT id, applied_at, 1, new_email FROM changes
            UNION ALL
            SELECT id, greatest(reverted_at, applied_at), 2, old_email FROM changes
            WHERE reverted_at <= closed_at
        ), ownership AS (
            SELECT lower(email) AS email, at,
                lead(at, 1, closed_at) OVER (ORDER BY at, step, id) AS until
            FROM transitions
        )
        SELECT ARRAY(
            SELECT i.id FROM referral_email_invitations i
            WHERE i.inviter_id = subject_id
               OR (i.created_at <= closed_at
                   AND sha256(convert_to(lower(i.recipient), 'UTF8')) = ANY(address_digests))
               OR (i.created_at <= closed_at AND i.kind = 'returning' AND EXISTS (
                   SELECT FROM referral_campaign_invitations c
                   WHERE c.invitee_id = subject_id AND c.inviter_id = i.inviter_id
                     AND c.kind = i.kind AND c.created_at = i.created_at))
               OR EXISTS (SELECT FROM ownership p WHERE p.email = lower(i.recipient)
                          AND i.created_at >= p.at AND i.created_at < p.until)
            ORDER BY i.id FOR UPDATE OF i NOWAIT
        ), ARRAY(
            SELECT i.id FROM staff_invitations i
            WHERE i.inviter = subject_id
               OR (i.created_at <= closed_at
                   AND sha256(convert_to(lower(i.email), 'UTF8')) = ANY(address_digests))
               OR EXISTS (SELECT FROM audit_log a WHERE a.actor = subject_id
                          AND a.action = 'rbac.invitation.accepted' AND a.target = i.id::text)
               OR EXISTS (SELECT FROM ownership p WHERE p.email = lower(i.email)
                          AND coalesce(i.accepted_at, i.created_at) >= p.at
                          AND coalesce(i.accepted_at, i.created_at) < p.until)
            ORDER BY i.id FOR UPDATE OF i NOWAIT
        ) INTO referral_ids, staff_ids;

        -- Referral senders hold the attempt lock through delivery. Staff
        -- senders own an outbox lease instead.
        PERFORM 1 FROM referral_email_attempts
        WHERE inviter_id = subject_id OR invitation_id = ANY(referral_ids)
        ORDER BY id FOR UPDATE NOWAIT;

        SELECT array_agg(id), bool_or(state = 'running' AND leased_until > statement_timestamp())
        INTO staff_jobs, staff_delivery_live
        FROM (
            SELECT id, state, leased_until FROM outbox
            WHERE kind = 'email.staff_invitation'
              AND idempotency_key IN (SELECT id::text FROM unnest(staff_ids) AS ids(id))
            ORDER BY id FOR UPDATE NOWAIT
        ) jobs;
    EXCEPTION WHEN lock_not_available THEN
        staff_delivery_live := true;
    END;

    IF staff_delivery_live THEN
        UPDATE account_terminations SET disposal_attempted_at = clock_timestamp() WHERE id = closure_id;
        RETURN false;
    END IF;
    IF NOT platform_dispose_account_with_mail(closure_id) THEN
        RETURN false;
    END IF;

    -- These IDs were captured before the earlier disposal function removed
    -- the address history. Erasure and the disposal audit commit together.
    DELETE FROM referral_email_attempts WHERE invitation_id = ANY(referral_ids);
    DELETE FROM referral_email_invitations WHERE id = ANY(referral_ids);
    DELETE FROM outbox WHERE id = ANY(staff_jobs);
    DELETE FROM staff_invitations WHERE id = ANY(staff_ids);
    RETURN true;
END;
$$;
