-- Keep the request key when disposition is based on recovered legacy
-- evidence. Issuance-time attribution and the existing 35-day fallback stay
-- available through their original entry points.
ALTER TABLE staff_invites
    ADD COLUMN legacy_recipient_verified boolean NOT NULL DEFAULT false,
    ADD CONSTRAINT staff_invites_legacy_recipient_verified CHECK (
        NOT legacy_recipient_verified OR (recipient_at_issuance IS NOT NULL AND email <> '[redacted]')
    );

-- For pre-attribution rows a continuously verified primary address predates
-- issuance, and the primary address is unique. Decline competing backup
-- evidence, which by itself is not unique. An address verified later, including
-- one reused by a different account, cannot establish ownership at issuance.
UPDATE staff_invites i
SET recipient_at_issuance = a.id, legacy_recipient_verified = true
FROM accounts a
WHERE i.accepted_by IS NULL AND i.recipient_at_issuance IS NULL
  AND i.email <> '[redacted]'
  AND i.created_at < (SELECT installed_on FROM _sqlx_migrations WHERE version = 20261218100200)
  AND lower(a.email) = i.email AND a.status <> 'closed'
  AND a.email_verified_at <= i.created_at
  AND NOT EXISTS (
      SELECT 1 FROM account_backup_emails b
      JOIN accounts owner ON owner.id = b.account_id
      WHERE lower(b.email) = i.email AND b.account_id <> a.id AND owner.status <> 'closed'
  );

CREATE INDEX staff_invites_legacy_expiry_idx ON staff_invites (expires_at, id)
    WHERE accepted_by IS NULL AND email <> '[redacted]' AND legacy_recipient_verified;

-- For closures already finalized at upgrade, the remaining address digests
-- establish ownership at closure but say nothing about issuance. A database
-- operator with independent issuance evidence can record the exact IDs before
-- the disposal sweep. The same closure and invitation locks serialize with
-- disposal, and the sweep still owns the mail lease and the erasure.
CREATE FUNCTION platform_attribute_legacy_staff_invites(
    closure_id uuid, verified_invite_ids uuid[]
) RETURNS integer
LANGUAGE plpgsql AS $$
DECLARE
    subject_id uuid;
    address_digests bytea[];
    closed_at timestamptz;
    changed integer;
BEGIN
    IF verified_invite_ids IS NULL OR cardinality(verified_invite_ids) NOT BETWEEN 1 AND 100
       OR EXISTS (SELECT 1 FROM unnest(verified_invite_ids) AS target(id) WHERE target.id IS NULL) THEN
        RAISE EXCEPTION 'Expected 1 to 100 verified staff invitation IDs' USING ERRCODE = '22023';
    END IF;

    SELECT a.id INTO subject_id
    FROM accounts a JOIN account_terminations t ON t.account_id = a.id
    WHERE t.id = closure_id AND a.status = 'closed'
      AND t.finalized_at IS NOT NULL AND t.cancelled_at IS NULL AND t.disposed_at IS NULL
    FOR UPDATE OF a SKIP LOCKED;
    IF NOT FOUND THEN
        RETURN 0;
    END IF;

    SELECT t.disposal_addresses, t.finalized_at INTO address_digests, closed_at
    FROM account_terminations t
    WHERE t.id = closure_id AND t.disposed_at IS NULL AND t.cancelled_at IS NULL
    FOR UPDATE;
    IF address_digests IS NULL THEN
        RETURN 0;
    END IF;

    WITH verified AS (
        SELECT i.id FROM staff_invites i
        WHERE i.id = ANY(verified_invite_ids) AND i.created_at <= closed_at
          AND i.accepted_by IS NULL AND i.recipient_at_issuance IS NULL
          AND i.email <> '[redacted]'
          AND sha256(convert_to(i.email, 'UTF8')) = ANY(address_digests)
        ORDER BY i.id FOR UPDATE NOWAIT
    )
    UPDATE staff_invites i
    SET recipient_at_issuance = subject_id, legacy_recipient_verified = true
    FROM verified v WHERE i.id = v.id;
    GET DIAGNOSTICS changed = ROW_COUNT;
    RETURN changed;
EXCEPTION WHEN lock_not_available THEN
    RETURN 0;
END;
$$;

REVOKE EXECUTE ON FUNCTION platform_attribute_legacy_staff_invites(uuid, uuid[]) FROM PUBLIC;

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
                  AND i.recipient_at_issuance IS NULL AND i.email <> '[redacted]'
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
        DELETE FROM staff_invites
        WHERE id = ANY(invite_ids) AND (accepted_by IS NOT NULL OR request_key IS NULL);
        -- A repaired invite with a request key still fences the issuer's replay.
        UPDATE staff_invites SET email = '[redacted]' WHERE id = ANY(invite_ids);
        RETURN cardinality(invite_ids) > 0;
    END IF;

    -- Explicit cleanup of a closure disposed by the old function only removes
    -- the residual mail. Retain the prior closure marker and audit event.
    IF already_disposed THEN
        RETURN FOUND;
    END IF;
    DELETE FROM staff_invites
    WHERE id = ANY(invite_ids)
      AND (NOT legacy_recipient_verified OR invited_by = subject_id OR accepted_by = subject_id);
    -- The remaining invites were selected using recovered evidence. Strip
    -- the address and attribution but retain the issuer's request fence.
    UPDATE staff_invites
    SET email = '[redacted]', recipient_at_issuance = NULL, legacy_recipient_verified = false
    WHERE id = ANY(invite_ids);
    IF NOT platform_dispose_account_records(closure_id) THEN
        RAISE EXCEPTION 'Account disposal lost the locked closure';
    END IF;
    RETURN true;
END;
$$;

CREATE OR REPLACE FUNCTION platform_redact_expired_staff_invite_recipients(batch_size bigint) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE
    invite_id uuid;
    job_id uuid;
    live_lease boolean;
BEGIN
    IF batch_size IS NULL OR batch_size NOT BETWEEN 1 AND 1000 THEN
        RAISE EXCEPTION 'invalid staff invitation retention batch size' USING ERRCODE = '22023';
    END IF;

    -- Recovered legacy invites still have the same expiry backstop even when
    -- the recipient account stays open or its disposal has already completed.
    FOR invite_id IN
        SELECT i.id FROM staff_invites i
        WHERE i.accepted_by IS NULL AND i.email <> '[redacted]'
          AND (i.recipient_at_issuance IS NULL OR i.legacy_recipient_verified)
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
            UPDATE staff_invites
            SET email = '[redacted]', recipient_at_issuance = NULL, legacy_recipient_verified = false
            WHERE id = invite_id;
        EXCEPTION WHEN lock_not_available THEN
            -- Retry on a later sweep while allowing other invites to progress.
            NULL;
        END;
    END LOOP;
END;
$$;

-- Erase each legacy invitation delivery under the lock acquired during disposal.
CREATE OR REPLACE FUNCTION platform_dispose_account_records(closure_id uuid) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    subject_id uuid;
    closed_at timestamptz;
    old_digests bytea[];
    referral_ids uuid[];
    legacy_invite_id uuid;
BEGIN
    SELECT a.id INTO subject_id
    FROM accounts a JOIN account_terminations t ON t.account_id=a.id
    WHERE t.id=closure_id AND a.status='closed' AND t.cancelled_at IS NULL
      AND t.disposed_at IS NULL AND t.finalized_at<=statement_timestamp()-interval '720 hours'
    FOR UPDATE OF a SKIP LOCKED;
    IF NOT FOUND THEN RETURN false; END IF;

    SELECT finalized_at, disposal_addresses INTO closed_at, old_digests
    FROM account_terminations WHERE id=closure_id AND cancelled_at IS NULL
      AND disposed_at IS NULL AND finalized_at<=statement_timestamp()-interval '720 hours'
    FOR UPDATE;
    IF NOT FOUND THEN RETURN false; END IF;

    -- Old returning rows and their newly inserted campaign binding share the
    -- issuing transaction's timestamp. Require the same inviter, kind and a
    -- corroborating address as well. An address digest alone proves nothing
    -- about the recipient of an earlier invitation.
    SELECT ARRAY(
        SELECT i.id FROM referral_email_invitations i
        WHERE i.inviter_id=subject_id OR (i.created_at<=closed_at AND (
            i.recipient_account_id=subject_id OR (
                i.recipient_account_id IS NULL AND i.kind='returning'
                AND EXISTS (
                    SELECT FROM referral_campaign_invitations c
                    WHERE c.invitee_id=subject_id AND c.inviter_id=i.inviter_id
                      AND c.kind=i.kind AND c.created_at=i.created_at
                ) AND (
                    sha256(convert_to(lower(i.recipient),'UTF8'))=ANY(old_digests)
                    OR EXISTS (
                        SELECT FROM account_email_changes e
                        WHERE e.account_id=subject_id AND e.kind='primary' AND e.applied_at IS NOT NULL
                          AND lower(i.recipient) IN (lower(e.old_email),lower(e.new_email))
                    )
                )
            )
        ))
        ORDER BY i.id FOR UPDATE
    ) INTO referral_ids;
    DELETE FROM referral_email_attempts WHERE invitation_id=ANY(referral_ids);
    DELETE FROM referral_email_invitations WHERE id=ANY(referral_ids);

    -- A delivery holding a live lease may still read the address. Leave the
    -- whole disposal for a later sweep rather than erase it mid-delivery.
    FOR legacy_invite_id IN
        SELECT i.id FROM staff_invitations i WHERE i.inviter=subject_id OR (
            i.created_at<=closed_at AND (
                (i.accepted_at IS NULL AND i.recipient_account_id=subject_id)
                OR (i.accepted_at IS NOT NULL AND EXISTS (
                    SELECT FROM audit_log a WHERE a.actor=subject_id
                      AND a.action='rbac.invitation.accepted' AND a.target=i.id::text
                ))
            )
        )
        ORDER BY i.id FOR UPDATE OF i
    LOOP
        IF platform_legacy_staff_invitation_has_live_lease(legacy_invite_id) THEN
            RAISE EXCEPTION 'Legacy staff invitation delivery is leased' USING ERRCODE = '55P03';
        END IF;
        DELETE FROM outbox WHERE kind='email.staff_invitation'
            AND idempotency_key=legacy_invite_id::text;
        DELETE FROM staff_invitations WHERE id=legacy_invite_id;
    END LOOP;

    -- Disable the address-only predicate in the original disposal function
    -- while preserving its other private-record and reward handling.
    UPDATE account_terminations SET disposal_addresses=NULL WHERE id=closure_id;
    IF NOT platform_dispose_account_referral_records(closure_id) THEN
        RAISE EXCEPTION 'Account disposal lost the locked closure';
    END IF;
    RETURN true;
END;
$$;
