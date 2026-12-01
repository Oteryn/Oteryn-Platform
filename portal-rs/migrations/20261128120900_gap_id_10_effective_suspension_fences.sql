-- Retain a suspension's onset independently of its current status and the
-- stream's publication timestamp. A schedule can be discarded before onset.
CREATE TABLE identity_effective_suspensions (
    sanction_id uuid PRIMARY KEY,
    account_id uuid NOT NULL,
    effective_at timestamptz NOT NULL,
    needs_publication boolean NOT NULL DEFAULT true
);
CREATE INDEX identity_effective_suspensions_account
    ON identity_effective_suspensions(account_id, effective_at DESC);
CREATE INDEX identity_effective_suspensions_pending
    ON identity_effective_suspensions(effective_at, sanction_id) WHERE needs_publication;

CREATE FUNCTION identity_capture_suspension_onset() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    previous_onset timestamptz;
    decision_at timestamptz;
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF NEW.status IS NOT DISTINCT FROM OLD.status
           AND NEW.category IS NOT DISTINCT FROM OLD.category
           AND NEW.effective_at IS NOT DISTINCT FROM OLD.effective_at
           AND NEW.expires_at IS NOT DISTINCT FROM OLD.expires_at THEN
            RETURN NEW;
        END IF;
        -- Serialize cancellation with reconciliation before sampling the clock.
        SELECT effective_at INTO previous_onset FROM identity_effective_suspensions
            WHERE sanction_id=OLD.id FOR NO KEY UPDATE;
    END IF;

    decision_at := clock_timestamp();
    IF previous_onset <= decision_at THEN
        RETURN NEW;
    END IF;
    IF NEW.category = 'suspension' AND NEW.status = 'active'
       AND (NEW.expires_at IS NULL OR NEW.expires_at > decision_at) THEN
        INSERT INTO identity_effective_suspensions(sanction_id, account_id, effective_at)
        VALUES (NEW.id, NEW.account_id, greatest(NEW.effective_at, decision_at))
        ON CONFLICT (sanction_id) DO UPDATE SET effective_at=EXCLUDED.effective_at;
    ELSIF previous_onset IS NOT NULL THEN
        DELETE FROM identity_effective_suspensions WHERE sanction_id=OLD.id;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER identity_capture_suspension_onset
    BEFORE INSERT OR UPDATE OF status, category, effective_at, expires_at ON sanctions
    FOR EACH ROW EXECUTE FUNCTION identity_capture_suspension_onset();

CREATE FUNCTION identity_mark_suspension_published() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE identity_effective_suspensions SET needs_publication=false
        WHERE sanction_id=NEW.sanction_id AND needs_publication;
    RETURN NULL;
END $$;
CREATE TRIGGER identity_mark_suspension_published
    AFTER INSERT ON identity_security_revocation_suspensions
    FOR EACH ROW EXECUTE FUNCTION identity_mark_suspension_published();

-- Seed recorded starts from the existing journal markers and eligible active
-- decisions. Terminal rows without a marker have no reliable onset evidence.
INSERT INTO identity_effective_suspensions(sanction_id, account_id, effective_at, needs_publication)
SELECT s.id, s.account_id, s.effective_at, m.sanction_id IS NULL
FROM sanctions s LEFT JOIN identity_security_revocation_suspensions m ON m.sanction_id=s.id
WHERE s.category='suspension' AND (
    m.sanction_id IS NOT NULL OR (s.status='active'
        AND (s.security_revocation_scheduled OR s.expires_at IS NULL
             OR s.expires_at > statement_timestamp()))
);

-- Batch 5 can compare family creation times with the latest elapsed cutoff
-- under its account lock, including when export is disabled or has yet to poll.
CREATE FUNCTION identity_effective_suspension_cutoff(target uuid)
RETURNS timestamptz LANGUAGE sql STABLE AS $$
    SELECT effective_at FROM identity_effective_suspensions
    WHERE account_id=target AND effective_at <= statement_timestamp()
    ORDER BY effective_at DESC LIMIT 1
$$;

CREATE OR REPLACE FUNCTION identity_security_revocation_reconcile() RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    item record;
    observed_at timestamptz;
BEGIN
    PERFORM 1 FROM identity_security_revocation_counter WHERE singleton FOR UPDATE SKIP LOCKED;
    IF NOT FOUND THEN
        RETURN;
    END IF;
    observed_at := clock_timestamp();
    -- Defer rows with an in-flight change. Writers may hold evidence locks
    -- before taking the publication counter. Readers never lock accounts.
    FOR item IN
        SELECT e.sanction_id, e.account_id, a.native_security_generation AS generation
        FROM identity_effective_suspensions e JOIN accounts a ON a.id=e.account_id
        WHERE e.needs_publication AND e.effective_at <= observed_at
        ORDER BY e.effective_at, e.sanction_id
        LIMIT 500 FOR NO KEY UPDATE OF e SKIP LOCKED
    LOOP
        PERFORM identity_security_revocation_append(item.account_id,item.generation,3::smallint);
        INSERT INTO identity_security_revocation_suspensions(sanction_id) VALUES (item.sanction_id);
    END LOOP;
END $$;
