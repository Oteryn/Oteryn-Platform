-- Keep the established disposal steps behind the same entry point. Lease
-- coordination precedes deletion of either queue rows or their delivery data.
ALTER FUNCTION platform_dispose_account(uuid) RENAME TO platform_dispose_account_records;

CREATE FUNCTION platform_dispose_account(closure_id uuid) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    subject_id uuid;
    already_disposed boolean;
    job record;
    locked_jobs uuid[] := '{}';
    defer_disposal boolean := false;
BEGIN
    SELECT a.id INTO subject_id
    FROM accounts a JOIN account_terminations t ON t.account_id = a.id
    WHERE t.id = closure_id AND a.status = 'closed'
      AND t.finalized_at <= statement_timestamp() - interval '720 hours'
      AND t.cancelled_at IS NULL
    FOR UPDATE OF a SKIP LOCKED;
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    SELECT t.disposed_at IS NOT NULL INTO already_disposed FROM account_terminations t
    WHERE t.id = closure_id AND t.cancelled_at IS NULL
      AND t.finalized_at <= statement_timestamp() - interval '720 hours'
    FOR UPDATE;
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    -- A worker claims, renews and finishes by updating the same outbox row.
    -- If a worker owns a row lock or a live lease, leave every payload intact.
    -- Otherwise the locks keep SKIP LOCKED claimers out through deletion.
    BEGIN
        FOR job IN
            SELECT o.id, o.state, o.leased_until
            FROM outbox o
            WHERE (o.kind IN ('email.verify', 'email.password-reset', 'email.account_exists')
                   AND o.payload->>'account_id' = subject_id::text)
               OR (o.kind = 'notify.email' AND EXISTS (
                    SELECT FROM email_outbox e WHERE e.account_id = subject_id
                      AND (e.id::text = o.idempotency_key OR e.id::text = o.payload #>> '{}')))
               OR EXISTS (
                    SELECT FROM operational_mail_recipients r
                    WHERE r.job_id = o.id AND (r.account_id = subject_id OR r.mail_id IN (
                        SELECT id FROM email_outbox WHERE account_id = subject_id)))
            ORDER BY o.id FOR UPDATE OF o NOWAIT
        LOOP
            IF job.state = 'running' AND job.leased_until > statement_timestamp() THEN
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
    -- Explicit cleanup of a closure disposed by the old function only removes
    -- the residual mail. Retain the prior closure marker and audit event.
    IF already_disposed THEN
        RETURN FOUND;
    END IF;
    IF NOT platform_dispose_account_records(closure_id) THEN
        RAISE EXCEPTION 'Account disposal lost the locked closure';
    END IF;
    RETURN true;
END;
$$;

-- Legacy closures lack a retained email-to-account mapping. Erase only
-- invitation IDs that a database operator has independently attributed to
-- the subject. This also works after ordinary disposal has run.
CREATE FUNCTION platform_erase_legacy_invitations(
    closure_id uuid, referral_targets uuid[], staff_targets uuid[]
) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE
    closed_at timestamptz;
    referral_ids uuid[];
    removed_referrals bigint;
    removed_staff bigint;
BEGIN
    IF referral_targets IS NULL OR staff_targets IS NULL
        OR cardinality(referral_targets) + cardinality(staff_targets) NOT BETWEEN 1 AND 100 THEN
        RAISE EXCEPTION 'Expected 1 to 100 verified invitation IDs' USING ERRCODE = '22023';
    END IF;

    PERFORM 1 FROM accounts a JOIN account_terminations t ON t.account_id = a.id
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

    DELETE FROM staff_invitations WHERE id = ANY(staff_targets) AND created_at <= closed_at;
    GET DIAGNOSTICS removed_staff = ROW_COUNT;

    RETURN removed_referrals + removed_staff;
END;
$$;
