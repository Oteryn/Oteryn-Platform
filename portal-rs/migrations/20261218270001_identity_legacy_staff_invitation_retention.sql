-- Legacy invitation mail stores only an invitation ID and reads the address at
-- delivery. Coordinate with a delivery lease before erasing the address.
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

-- The marker is outside the valid address space and keeps invitation history.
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

    -- Keep the same five weeks of post-expiry history as current invites.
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

-- Same disposal as 20261202160008, with the legacy step made lease-aware.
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
