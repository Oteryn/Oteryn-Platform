-- Let a browser whose rotated cookie never arrived recover once, shortly after
-- the rotation, without granting the old token anything it did not already
-- hold. Only rotations that keep the same signed-in account and do not grant
-- new privileges are recoverable. Earlier rows stay non-recoverable.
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
        OLD.account_id IS NOT NULL
            AND NEW.account_id IS NOT DISTINCT FROM OLD.account_id
            AND NEW.authorization_generation IS NOT DISTINCT FROM OLD.authorization_generation
            AND (NEW.sudo_until IS NULL OR NEW.sudo_until IS NOT DISTINCT FROM OLD.sudo_until)
    );
    RETURN NEW;
END;
$$;
