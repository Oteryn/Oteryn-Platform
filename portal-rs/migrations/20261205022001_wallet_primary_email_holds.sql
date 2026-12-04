-- Fence credential writers while correcting both historical and trigger-captured holds.
LOCK TABLE accounts IN EXCLUSIVE MODE;
LOCK TABLE account_email_changes IN SHARE ROW EXCLUSIVE MODE;

CREATE OR REPLACE FUNCTION wallet_capture_credential_hold() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        DELETE FROM wallet_credential_holds
        WHERE account_id=OLD.account_id AND event_key=ANY (
            CASE TG_TABLE_NAME
                WHEN 'account_email_changes' THEN ARRAY['email-applied:' || OLD.id, 'email-reverted:' || OLD.id]
                WHEN 'account_recovery_key_events' THEN ARRAY['recovery-key:' || OLD.id]
                WHEN 'support_mfa_reset_evidence' THEN ARRAY['mfa-reset:' || OLD.id]
            END);
    ELSIF TG_TABLE_NAME = 'account_email_changes' THEN
        IF NEW.kind <> 'primary' THEN
            RETURN NULL;
        END IF;
        IF TG_OP = 'INSERT' OR OLD.applied_at IS NULL THEN
            PERFORM wallet_record_credential_hold(NEW.account_id, 'email-applied:' || NEW.id, NEW.applied_at);
        END IF;
        IF TG_OP = 'INSERT' OR OLD.reverted_at IS NULL THEN
            PERFORM wallet_record_credential_hold(NEW.account_id, 'email-reverted:' || NEW.id, NEW.reverted_at);
        END IF;
    ELSIF TG_TABLE_NAME = 'account_recovery_key_events' THEN
        PERFORM wallet_record_credential_hold(NEW.account_id, 'recovery-key:' || NEW.id, NEW.created_at);
    ELSIF TG_TABLE_NAME = 'audit_log' THEN
        IF NEW.action = 'players.account.edited' THEN
            PERFORM wallet_record_credential_hold(NEW.target::uuid, 'audit:' || NEW.id, NEW.created_at);
        ELSE
            PERFORM wallet_record_credential_hold(NEW.actor, 'audit:' || NEW.id, NEW.created_at);
        END IF;
    ELSIF (TG_OP = 'INSERT' OR OLD.consumed_at IS NULL) AND EXISTS (
        SELECT FROM support_mfa_reset_evidence WHERE id=NEW.id
    ) THEN
        PERFORM wallet_record_credential_hold(NEW.account_id, 'mfa-reset:' || NEW.id, NEW.consumed_at);
    END IF;
    RETURN NULL;
END;
$$;

DELETE FROM wallet_credential_holds h
USING account_email_changes c
WHERE c.kind = 'backup' AND c.account_id = h.account_id
  AND h.event_key IN ('email-applied:' || c.id, 'email-reverted:' || c.id);
