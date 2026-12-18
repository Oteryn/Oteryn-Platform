-- Capture verified ownership in the invitation's INSERT snapshot. An existing
-- invite, or one with no unique verified recipient, has no issuance evidence.
ALTER TABLE staff_invites ADD COLUMN recipient_at_issuance uuid;

CREATE FUNCTION platform_capture_staff_invite_recipient() RETURNS trigger
LANGUAGE plpgsql STABLE AS $$
BEGIN
    SELECT CASE WHEN count(*) = 1 THEN (array_agg(owner_id))[1] END
    INTO NEW.recipient_at_issuance
    FROM (
        SELECT a.id AS owner_id FROM accounts a
        WHERE lower(a.email) = NEW.email AND a.status <> 'closed'
          AND a.email_verified_at IS NOT NULL
        UNION
        SELECT b.account_id FROM account_backup_emails b
        JOIN accounts a ON a.id = b.account_id
        WHERE lower(b.email) = NEW.email AND a.status <> 'closed'
    ) AS owners;
    RETURN NEW;
END;
$$;

CREATE TRIGGER staff_invite_capture_recipient
BEFORE INSERT ON staff_invites
FOR EACH ROW EXECUTE FUNCTION platform_capture_staff_invite_recipient();

-- Preserve the disposal lock order and outbox lease checks. The existing
-- operator repair can handle rows without issuance evidence after disposal.
CREATE OR REPLACE FUNCTION platform_dispose_account_with_staff_invites(
    closure_id uuid, verified_invite_ids uuid[]
) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    subject_id uuid;
    already_disposed boolean;
    address_digests bytea[];
    closed_at timestamptz;
    invite_ids uuid[] := '{}';
    invite_keys text[] := '{}';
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
                ORDER BY i.id FOR UPDATE NOWAIT
            ) INTO invite_ids;
        ELSIF NOT already_disposed THEN
            -- Acceptance identifies the recipient directly. For an unaccepted
            -- invite, the verified holder at issuance may have since changed.
            SELECT ARRAY(
                SELECT i.id FROM staff_invites i
                WHERE i.invited_by = subject_id OR i.accepted_by = subject_id
                   OR (i.accepted_by IS NULL AND i.created_at <= closed_at
                       AND i.recipient_at_issuance = subject_id)
                ORDER BY i.id FOR UPDATE NOWAIT
            ) INTO invite_ids;
        END IF;
        invite_keys := invite_ids::text[];

        FOR job IN
            SELECT o.id, o.state, o.leased_until
            FROM outbox o
            WHERE (o.kind = 'email.staff-invite' AND o.idempotency_key = ANY(invite_keys))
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
    IF verified_invite_ids IS NOT NULL THEN
        DELETE FROM staff_invites WHERE id = ANY(invite_ids);
        RETURN FOUND;
    END IF;

    -- Explicit cleanup of a closure disposed by the old function only removes
    -- the residual mail. Retain the prior closure marker and audit event.
    IF already_disposed THEN
        RETURN FOUND;
    END IF;
    DELETE FROM staff_invites WHERE id = ANY(invite_ids);
    IF NOT platform_dispose_account_records(closure_id) THEN
        RAISE EXCEPTION 'Account disposal lost the locked closure';
    END IF;
    RETURN true;
END;
$$;
