-- A surviving inviter keeps earned qualification and reward evidence.
-- Existing campaign and legacy statistics already count by inviter.
ALTER TABLE referral_campaign_invitations ALTER COLUMN invitee_id DROP NOT NULL;
ALTER TABLE referral_invitations ALTER COLUMN invitee_id DROP NOT NULL;

ALTER FUNCTION platform_dispose_account_records(uuid) RENAME TO platform_dispose_account_private_records;

CREATE FUNCTION platform_dispose_account_records(closure_id uuid) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE
    subject_id uuid;
BEGIN
    -- Match the lease-aware entry point's account-then-closure lock order.
    SELECT a.id INTO subject_id
    FROM accounts a JOIN account_terminations t ON t.account_id = a.id
    WHERE t.id = closure_id AND a.status = 'closed'
      AND t.finalized_at <= statement_timestamp() - interval '720 hours'
      AND t.cancelled_at IS NULL AND t.disposed_at IS NULL
    FOR UPDATE OF a SKIP LOCKED;
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    PERFORM 1 FROM account_terminations t
    WHERE t.id = closure_id AND t.cancelled_at IS NULL AND t.disposed_at IS NULL
      AND t.finalized_at <= statement_timestamp() - interval '720 hours'
    FOR UPDATE;
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    -- The legacy claim path locks its invitation before checking account
    -- eligibility. Retry disposal if a claim already holds a referral row.
    PERFORM 1 FROM referral_campaign_invitations
    WHERE inviter_id = subject_id OR invitee_id = subject_id ORDER BY id FOR UPDATE NOWAIT;
    PERFORM 1 FROM referral_invitations
    WHERE inviter_id = subject_id OR invitee_id = subject_id ORDER BY id FOR UPDATE NOWAIT;

    -- Keep the same evidence row through disposal so a concurrent purchase
    -- for another invitee counts it on either side of the transaction.
    UPDATE referral_campaign_invitations i SET
        invitee_id = NULL, premium_points = 0,
        first_paid_at = CASE WHEN i.first_paid_at IS NOT NULL THEN 'epoch'::timestamptz END,
        updated_at = i.created_at
    WHERE i.invitee_id = subject_id AND (
        (i.kind = 'new' AND i.first_paid_at IS NOT NULL)
        OR (i.kind = 'returning' AND EXISTS (
            SELECT FROM referral_campaign_rewards r
            WHERE r.account_id = i.inviter_id AND r.operation_key = 'buddy-premium:' || i.id
        ))
    );

    -- The legacy wallet reward key remains available for reconciliation.
    -- A detached invitation cannot satisfy a claim for any account.
    UPDATE referral_invitations i SET
        invitee_id = NULL, claimed_at = 'epoch', updated_at = i.created_at
    WHERE i.invitee_id = subject_id AND i.claimed_at IS NOT NULL;

    IF NOT platform_dispose_account_private_records(closure_id) THEN
        RAISE EXCEPTION 'Account disposal lost the locked closure';
    END IF;
    RETURN true;
END;
$$;
