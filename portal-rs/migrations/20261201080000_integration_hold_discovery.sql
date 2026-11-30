-- Lock accounts before the event sources, matching credential writer lock order.
-- This also keeps the backfill's foreign key locks from waiting on a writer.
LOCK TABLE accounts IN EXCLUSIVE MODE;

-- Persist the policy in force when a credential effect is written.
CREATE TABLE wallet_credential_holds (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    event_key text NOT NULL,
    changed_at timestamptz NOT NULL,
    hold_until timestamptz,
    -- The original generation is unknown for events predating this migration.
    security_generation bigint CHECK (security_generation > 0),
    PRIMARY KEY (account_id, event_key)
);

CREATE FUNCTION wallet_credential_hold_until(changed_at timestamptz) RETURNS timestamptz
LANGUAGE sql STABLE AS $$
    WITH setting AS (
        SELECT coalesce(nullif(current_setting('oteryn.wallet_sensitive_hold_hours', true), '')::bigint, 24) AS hours
    )
    SELECT CASE
        WHEN hours <= 0 THEN NULL
        WHEN hours * 3600 > extract(epoch FROM (timestamptz '9999-12-31 23:59:59.999999+00' - changed_at))
            THEN timestamptz '9999-12-31 23:59:59.999999+00'
        ELSE changed_at + make_interval(hours => hours::integer)
    END
    FROM setting
$$;

-- Fence all original writers while copying existing events and installing triggers.
LOCK TABLE account_email_changes, account_recovery_key_events, audit_log,
    support_mfa_reset_evidence IN SHARE ROW EXCLUSIVE MODE;
INSERT INTO wallet_credential_holds (account_id, event_key, changed_at, hold_until)
SELECT c.account_id, c.event_key, c.changed_at, wallet_credential_hold_until(c.changed_at)
FROM wallet_credential_changes c JOIN accounts a ON a.id=c.account_id;

CREATE FUNCTION wallet_record_credential_hold(subject uuid, event text, changed timestamptz)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE generation bigint;
BEGIN
    IF subject IS NULL OR changed IS NULL THEN
        RETURN;
    END IF;
    SELECT native_security_generation INTO generation FROM accounts WHERE id=subject FOR SHARE;
    IF FOUND THEN
        INSERT INTO wallet_credential_holds (account_id,event_key,changed_at,hold_until,security_generation)
        VALUES (subject,event,changed,wallet_credential_hold_until(changed),generation)
        ON CONFLICT (account_id,event_key) DO NOTHING;
    END IF;
END;
$$;

CREATE FUNCTION wallet_capture_credential_hold() RETURNS trigger LANGUAGE plpgsql AS $$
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

CREATE TRIGGER wallet_credential_email
AFTER INSERT OR UPDATE OF applied_at, reverted_at OR DELETE ON account_email_changes
FOR EACH ROW EXECUTE FUNCTION wallet_capture_credential_hold();

CREATE TRIGGER wallet_credential_recovery_key
AFTER INSERT ON account_recovery_key_events
FOR EACH ROW WHEN (NEW.kind='used') EXECUTE FUNCTION wallet_capture_credential_hold();

CREATE TRIGGER wallet_credential_audit
AFTER INSERT ON audit_log FOR EACH ROW
WHEN ((NEW.target='mfa' AND NEW.action='mfa.disabled_by_recovery')
   OR (NEW.target='password-reset' AND NEW.action='identity.password_reset_completed')
   OR (NEW.action='players.account.edited' AND NEW.after->>'field'='email'))
EXECUTE FUNCTION wallet_capture_credential_hold();

-- Staff consumes the evidence before revoking credentials in the same transaction.
-- Read the generation at commit, after that revocation has advanced it.
CREATE CONSTRAINT TRIGGER wallet_credential_mfa_reset
AFTER INSERT OR UPDATE ON support_mfa_reset_evidence
DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.consumed_at IS NOT NULL)
EXECUTE FUNCTION wallet_capture_credential_hold();

CREATE TRIGGER wallet_credential_mfa_reset_delete
AFTER DELETE ON support_mfa_reset_evidence
FOR EACH ROW EXECUTE FUNCTION wallet_capture_credential_hold();

CREATE TRIGGER wallet_credential_recovery_key_delete
AFTER DELETE ON account_recovery_key_events
FOR EACH ROW WHEN (OLD.kind='used') EXECUTE FUNCTION wallet_capture_credential_hold();

-- Keep the existing columns and event keys for exports and prior staff lifts.
CREATE OR REPLACE VIEW wallet_credential_changes AS
SELECT account_id, event_key, changed_at, hold_until, security_generation FROM wallet_credential_holds;

CREATE FUNCTION wallet_recovery_hold_deadline(subject uuid) RETURNS timestamptz
LANGUAGE sql STABLE AS $$
    SELECT max(c.hold_until) FROM wallet_credential_changes c
    WHERE c.account_id=subject AND NOT EXISTS (
        SELECT FROM wallet_lifted_credential_events lifted
        WHERE lifted.account_id=c.account_id AND lifted.event_key=c.event_key
    )
$$;

CREATE INDEX wallet_recovery_hold_lift_requests ON audit_log (target, request_id)
    WHERE action='wallet.recovery_hold_lifted';

CREATE INDEX bazaar_history_watches_sale ON bazaar_history_watches (sale);
CREATE INDEX bazaar_history_dismissals_sale ON bazaar_history_dismissals (sale);

-- The view uses current listing and consent rows. Custody and publication
-- proofs are verified by the reader before exposing any result.
CREATE VIEW bazaar_discovery_auctions AS
SELECT l.*
FROM bazaar_listings l JOIN bazaar_authority_assets a ON a.listing_id=l.id
WHERE l.state='active' AND l.form='auction' AND l.ends_at>l.created_at
  AND l.price <= 999999999999
  AND a.publication_consent AND a.refusal_code IS NULL AND NOT a.cancel_requested
  AND NOT EXISTS (SELECT FROM bazaar_moderation_holds h WHERE h.listing_id=l.id);

CREATE INDEX bazaar_discovery_ending ON bazaar_listings (ends_at, id)
    WHERE state='active' AND form='auction';
CREATE INDEX bazaar_discovery_ending_desc ON bazaar_listings (ends_at DESC, id)
    WHERE state='active' AND form='auction';
CREATE INDEX bazaar_discovery_newest ON bazaar_listings (created_at DESC, ends_at, id)
    WHERE state='active' AND form='auction';
CREATE INDEX bazaar_discovery_oldest ON bazaar_listings (created_at, ends_at, id)
    WHERE state='active' AND form='auction';
CREATE INDEX bazaar_discovery_price_asc ON bazaar_listings (price, ends_at, id)
    WHERE state='active' AND form='auction';
CREATE INDEX bazaar_discovery_price_desc ON bazaar_listings (price DESC, ends_at, id)
    WHERE state='active' AND form='auction';
CREATE INDEX bazaar_discovery_status_epoch ON bazaar_game_projections
    (source_authority, projection_epoch, subject) WHERE kind='STATUS';
CREATE INDEX bazaar_discovery_quarantine ON bazaar_game_quarantine (source_authority, kind, subject);
