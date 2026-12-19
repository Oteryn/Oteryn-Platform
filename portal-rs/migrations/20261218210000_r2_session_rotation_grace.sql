-- Let a browser whose rotated cookie never arrived recover once, shortly after
-- the rotation, without granting the old token anything it did not already
-- hold. A rotation is recoverable only when its transaction marks it as
-- granting nothing (oteryn.rotation_recoverable) and it keeps the same
-- signed-in account, data and privileges. Earlier rows stay non-recoverable.
ALTER TABLE web_session_cookie_history
    ADD COLUMN rotated_at timestamptz,
    ADD COLUMN successor_hash bytea CHECK (octet_length(successor_hash) = 32),
    ADD COLUMN recoverable boolean NOT NULL DEFAULT false,
    ADD COLUMN recovered_at timestamptz;

CREATE OR REPLACE FUNCTION remember_web_session_rotation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO web_session_cookie_history
        (id_hash, successor_id, expires_at, rotated_at, successor_hash, recoverable)
    VALUES (
        OLD.id_hash, NEW.session_id, OLD.absolute_expires_at, clock_timestamp(), NEW.id_hash,
        current_setting('oteryn.rotation_recoverable', true) IS NOT DISTINCT FROM 'on'
            AND OLD.account_id IS NOT NULL
            AND NEW.account_id IS NOT DISTINCT FROM OLD.account_id
            AND NEW.authorization_generation IS NOT DISTINCT FROM OLD.authorization_generation
            AND (NEW.sudo_until IS NULL OR NEW.sudo_until IS NOT DISTINCT FROM OLD.sudo_until)
            AND NEW.data IS NOT DISTINCT FROM OLD.data
    );
    RETURN NEW;
END;
$$;

CREATE INDEX web_session_cookie_history_recoverable_successor
    ON web_session_cookie_history(successor_id) WHERE recoverable;

-- Recovery returns the successor exactly as the rotation left it. Any later
-- change to its data, sudo deadline, account or authorization generation ends
-- recovery for the rotation that produced it.
CREATE FUNCTION end_web_session_rotation_recovery() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE web_session_cookie_history SET recoverable = false
    WHERE successor_id = NEW.session_id AND recoverable;
    RETURN NEW;
END;
$$;

CREATE TRIGGER end_web_session_rotation_recovery
    AFTER UPDATE OF data, sudo_until, account_id, authorization_generation ON web_sessions
    FOR EACH ROW WHEN (
        OLD.id_hash IS NOT DISTINCT FROM NEW.id_hash
        AND (OLD.data IS DISTINCT FROM NEW.data
            OR OLD.sudo_until IS DISTINCT FROM NEW.sudo_until
            OR OLD.account_id IS DISTINCT FROM NEW.account_id
            OR OLD.authorization_generation IS DISTINCT FROM NEW.authorization_generation)
    )
    EXECUTE FUNCTION end_web_session_rotation_recovery();
