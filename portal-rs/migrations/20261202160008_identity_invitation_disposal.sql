ALTER TABLE referral_email_invitations ADD COLUMN recipient_account_id uuid REFERENCES accounts(id);
ALTER TABLE staff_invitations ADD COLUMN recipient_account_id uuid REFERENCES accounts(id);
CREATE INDEX referral_email_invitation_recipient_account ON referral_email_invitations(recipient_account_id)
    WHERE recipient_account_id IS NOT NULL;
CREATE INDEX staff_invitation_recipient_account ON staff_invitations(recipient_account_id)
    WHERE recipient_account_id IS NOT NULL;

-- A verified primary or backup address identifies the recipient at issuance.
-- Ambiguous older address records must never be assigned to either account.
CREATE FUNCTION platform_invitation_mailbox_owner(mailbox text, issued_at timestamptz)
RETURNS uuid LANGUAGE sql STABLE AS $$
    WITH owners AS (
        SELECT a.id FROM accounts a
        WHERE lower(a.email)=mailbox AND a.email_verified_at<=issued_at
        UNION
        SELECT b.account_id FROM account_backup_emails b JOIN accounts a ON a.id=b.account_id
        WHERE lower(b.email)=mailbox AND b.verified_at<=issued_at AND a.status<>'closed'
    )
    SELECT id FROM owners WHERE (SELECT count(*) FROM owners)=1
$$;

-- Backfill only where a verified address was held at issuance and is still
-- held. Accepted rows use the audit log and take precedence over issuance.
WITH attribution AS MATERIALIZED (
    SELECT i.id,platform_invitation_mailbox_owner(i.email,i.created_at) AS account_id
    FROM staff_invitations i WHERE i.accepted_at IS NULL
)
UPDATE staff_invitations i SET recipient_account_id=a.account_id
FROM attribution a WHERE i.id=a.id AND a.account_id IS NOT NULL;

-- Bind a new email invitation when its exact code successfully attributes a
-- signup. Link codes and existing campaign bindings carry no such provenance.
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
            FROM referral_email_invitations WHERE id=token AND kind='new' AND (recipient_account_id IS NULL OR recipient_account_id=a)
              AND referral_email_code_open(id,created_at);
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
    IF emailed THEN
        UPDATE referral_email_invitations SET recipient_account_id=a
        WHERE id=token AND recipient_account_id IS NULL;
    END IF;
    PERFORM referral_campaign_reward('starter:'||i.id,a,'starter',3,NULL,b.created_at+interval '7 days')
        FROM referral_campaign_invitations i JOIN accounts b ON b.id=i.invitee_id WHERE i.invitee_id=a;
    RETURN true;
END $$;

ALTER FUNCTION platform_dispose_account_records(uuid) RENAME TO platform_dispose_account_referral_records;

CREATE FUNCTION platform_dispose_account_records(closure_id uuid) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    subject_id uuid;
    closed_at timestamptz;
    old_digests bytea[];
    referral_ids uuid[];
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

    DELETE FROM staff_invitations i WHERE i.inviter=subject_id OR (
        i.created_at<=closed_at AND (
            (i.accepted_at IS NULL AND i.recipient_account_id=subject_id)
            OR (i.accepted_at IS NOT NULL AND EXISTS (
                SELECT FROM audit_log a WHERE a.actor=subject_id
                  AND a.action='rbac.invitation.accepted' AND a.target=i.id::text
            ))
        )
    );

    -- Disable the address-only predicate in the original disposal function
    -- while preserving its other private-record and reward handling.
    UPDATE account_terminations SET disposal_addresses=NULL WHERE id=closure_id;
    IF NOT platform_dispose_account_referral_records(closure_id) THEN
        RAISE EXCEPTION 'Account disposal lost the locked closure';
    END IF;
    RETURN true;
END;
$$;
