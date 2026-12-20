-- A suspension's cutoff is its recorded onset, even if publication is later.
-- The existing three-argument callers still sample the clock under the
-- publication lock. Previously published records remain immutable.
SELECT position FROM identity_security_revocation_counter WHERE singleton FOR UPDATE;

CREATE FUNCTION identity_security_revocation_append(
    account uuid, generation bigint, wire_cause smallint, cutoff timestamptz
) RETURNS void LANGUAGE plpgsql AS $$
DECLARE next_position bigint;
BEGIN
    IF uuid_extract_version(account) IS DISTINCT FROM 7 THEN
        RETURN;
    END IF;
    UPDATE identity_security_revocation_counter SET position = position + 1
        WHERE singleton RETURNING position INTO next_position;
    INSERT INTO identity_security_revocations
        (position, revocation_id, account_id, native_security_generation, cause, effective_at_ms)
    VALUES (next_position, uuidv7(), account, generation, wire_cause,
        floor(extract(epoch FROM coalesce(cutoff, clock_timestamp())) * 1000)::bigint);
END $$;

CREATE OR REPLACE FUNCTION identity_security_revocation_append(
    account uuid, generation bigint, wire_cause smallint
) RETURNS void LANGUAGE sql AS $$
    SELECT identity_security_revocation_append(account, generation, wire_cause, NULL::timestamptz)
$$;

CREATE OR REPLACE FUNCTION identity_security_revocation_suspension_publish(sanction uuid, account uuid)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    generation bigint;
    onset timestamptz;
BEGIN
    SELECT native_security_generation INTO generation FROM accounts WHERE id=account FOR UPDATE;
    PERFORM 1 FROM identity_security_revocation_counter WHERE singleton FOR UPDATE;
    IF NOT FOUND OR EXISTS (SELECT 1 FROM identity_security_revocation_suspensions
        WHERE sanction_id=sanction) THEN
        RETURN;
    END IF;
    -- The BEFORE trigger captures the actual onset for immediate decisions
    -- and retains it when a later edit reaches the synchronous publisher.
    SELECT effective_at INTO onset FROM identity_effective_suspensions WHERE sanction_id=sanction;
    PERFORM identity_security_revocation_append(account, generation, 3::smallint, onset);
    INSERT INTO identity_security_revocation_suspensions(sanction_id) VALUES (sanction);
END $$;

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
    -- Writers may hold evidence locks while waiting for the counter.
    FOR item IN
        SELECT e.sanction_id, e.account_id, e.effective_at, a.native_security_generation AS generation
        FROM identity_effective_suspensions e JOIN accounts a ON a.id=e.account_id
        WHERE e.needs_publication AND e.effective_at <= observed_at
        ORDER BY e.effective_at, e.sanction_id
        LIMIT 500 FOR NO KEY UPDATE OF e SKIP LOCKED
    LOOP
        PERFORM identity_security_revocation_append(item.account_id, item.generation, 3::smallint, item.effective_at);
        INSERT INTO identity_security_revocation_suspensions(sanction_id) VALUES (item.sanction_id);
    END LOOP;
END $$;
