CREATE FUNCTION referral_email_is_shared(invite_id uuid, invite_kind text, recipient_owner uuid)
RETURNS boolean LANGUAGE sql STABLE AS $$
    -- A resend is shared only when address history identifies another mailbox
    -- owner between sends. The supplied owner is bound to the invitation or
    -- established by the verified legacy erasure request.
    WITH send_span AS (
        SELECT min(created_at) AS first_send, max(created_at) AS last_send
        FROM referral_email_attempts WHERE invitation_id=invite_id
    ), owners AS (
        SELECT recipient_owner AS account_id
        UNION
        SELECT e.account_id
        FROM referral_email_invitations i
        CROSS JOIN send_span s
        JOIN account_email_changes e ON lower(e.old_email)=lower(i.recipient)
        WHERE i.id=invite_id AND e.kind='primary'
          AND e.applied_at BETWEEN s.first_send AND s.last_send
    )
    SELECT invite_kind='new' AND count(DISTINCT account_id)>1 FROM owners;
$$;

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
    -- Reissued new invitations may contain delivery history for more than
    -- one mailbox owner. Recheck the attempts after locking the parent rows.
    SELECT ARRAY(
        SELECT i.id FROM referral_email_invitations i
        WHERE i.id=ANY(referral_ids)
          AND (i.inviter_id=subject_id OR NOT referral_email_is_shared(i.id,i.kind,subject_id))
    ) INTO referral_ids;
    DELETE FROM referral_email_attempts WHERE invitation_id=ANY(referral_ids);
    DELETE FROM referral_email_invitations WHERE id=ANY(referral_ids);

    -- A delivery holding a live lease may still read the address. Leave the
    -- whole disposal for a later sweep rather than erase it mid-delivery.
    FOR legacy_invite_id IN
        SELECT i.id FROM staff_invitations i WHERE i.inviter=subject_id OR (
            i.created_at<=closed_at AND (
                i.recipient_account_id=subject_id
                OR (i.accepted_at IS NOT NULL AND EXISTS (
                    SELECT FROM audit_log a WHERE a.actor=subject_id
                      AND a.action='rbac.invitation.accepted' AND a.target=i.id::text
                ))
            )
        )
        ORDER BY i.id FOR UPDATE OF i
    LOOP
        IF EXISTS (
            SELECT FROM staff_invitations i WHERE i.id=legacy_invite_id AND (
                i.inviter=subject_id
                OR (i.accepted_at IS NULL AND i.recipient_account_id=subject_id)
                OR (i.accepted_at IS NOT NULL AND EXISTS (
                    SELECT FROM audit_log a
                    WHERE a.action='rbac.invitation.accepted' AND a.target=i.id::text
                      AND (
                          (a.actor=subject_id AND (i.recipient_account_id IS NULL OR i.recipient_account_id=subject_id))
                          OR (i.recipient_account_id=subject_id AND EXISTS (
                              SELECT FROM account_terminations t
                              WHERE t.account_id=a.actor AND t.disposed_at IS NOT NULL
                          ))
                      )
                ))
            )
        ) THEN
            IF platform_legacy_staff_invitation_has_live_lease(legacy_invite_id) THEN
                RAISE EXCEPTION 'Legacy staff invitation delivery is leased' USING ERRCODE = '55P03';
            END IF;
            DELETE FROM staff_invitations WHERE id=legacy_invite_id;
        ELSE
            UPDATE staff_invitations SET recipient_account_id=NULL
            WHERE id=legacy_invite_id AND recipient_account_id=subject_id;
        END IF;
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

-- Legacy closures lack a retained email-to-account mapping. Erase only
-- invitation IDs that a database operator has independently attributed to
-- the subject. This also works after ordinary disposal has run.
CREATE OR REPLACE FUNCTION platform_erase_legacy_invitations(
    closure_id uuid, referral_targets uuid[], staff_targets uuid[]
) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE
    subject_id uuid;
    closed_at timestamptz;
    referral_ids uuid[];
    removed_referrals bigint;
    removed_staff bigint := 0;
    staff_invite_id uuid;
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
    -- Verified IDs can identify unattributed legacy records. Respect existing
    -- recipient evidence and keep shared delivery history.
    SELECT ARRAY(
        SELECT i.id FROM referral_email_invitations i
        WHERE i.id=ANY(referral_ids) AND (
            i.inviter_id=subject_id OR (
                (i.recipient_account_id IS NULL OR i.recipient_account_id=subject_id)
                AND NOT referral_email_is_shared(i.id,i.kind,subject_id)
            )
        )
    ) INTO referral_ids;
    DELETE FROM referral_email_attempts WHERE invitation_id = ANY(referral_ids);
    DELETE FROM referral_email_invitations WHERE id = ANY(referral_ids);
    GET DIAGNOSTICS removed_referrals = ROW_COUNT;

    FOR staff_invite_id IN
        SELECT id FROM staff_invitations
        WHERE id=ANY(staff_targets) AND created_at<=closed_at
        ORDER BY id FOR UPDATE
    LOOP
        IF EXISTS (
            SELECT FROM staff_invitations i WHERE i.id=staff_invite_id AND (
                i.inviter=subject_id OR (
                    (i.recipient_account_id IS NULL OR i.recipient_account_id=subject_id)
                    AND NOT EXISTS (
                        SELECT FROM audit_log a
                        WHERE a.action='rbac.invitation.accepted' AND a.target=i.id::text AND a.actor<>subject_id
                    )
                )
            )
        ) THEN
            IF platform_legacy_staff_invitation_has_live_lease(staff_invite_id) THEN
                RAISE EXCEPTION 'Legacy staff invitation delivery is leased' USING ERRCODE = '55P03';
            END IF;
            DELETE FROM staff_invitations WHERE id=staff_invite_id;
            removed_staff := removed_staff + 1;
        END IF;
    END LOOP;

    RETURN removed_referrals + removed_staff;
END;
$$;
