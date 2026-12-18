-- Preserve the invitation ID and request key as evidence against replay.
-- The marker cannot pass the bare-email validation used for issuance.
CREATE INDEX staff_invites_unattributed_expiry_idx ON staff_invites (expires_at, id)
    WHERE accepted_by IS NULL AND recipient_at_issuance IS NULL AND email <> '[redacted]';

CREATE FUNCTION platform_redact_expired_staff_invite_recipients(batch_size bigint) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE
    invite_id uuid;
    job_id uuid;
    live_lease boolean;
BEGIN
    IF batch_size IS NULL OR batch_size NOT BETWEEN 1 AND 1000 THEN
        RAISE EXCEPTION 'invalid staff invitation retention batch size' USING ERRCODE = '22023';
    END IF;

    -- Keep five weeks of post-expiry history for operator review. This also
    -- covers older invites and closures whose disposal has already completed.
    FOR invite_id IN
        SELECT i.id FROM staff_invites i
        WHERE i.accepted_by IS NULL AND i.recipient_at_issuance IS NULL
          AND i.email <> '[redacted]'
          AND i.expires_at <= statement_timestamp() - interval '840 hours'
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
            SELECT o.id, o.state = 'running' AND o.leased_until > statement_timestamp()
            INTO job_id, live_lease
            FROM outbox o
            WHERE o.kind = 'email.staff-invite' AND o.idempotency_key = invite_id::text
            FOR UPDATE NOWAIT;
            IF live_lease THEN
                CONTINUE;
            END IF;
            DELETE FROM outbox WHERE id = job_id;
            UPDATE staff_invites SET email = '[redacted]' WHERE id = invite_id;
        EXCEPTION WHEN lock_not_available THEN
            -- Retry on a later sweep while allowing other invites to progress.
            NULL;
        END;
    END LOOP;
END;
$$;
