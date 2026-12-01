CREATE TABLE account_recovery_key_candidates (
    account_id uuid NOT NULL REFERENCES account_recovery_keys(account_id) ON DELETE CASCADE,
    fingerprint bytea NOT NULL CHECK (octet_length(fingerprint) = 32),
    key_hash text NOT NULL CHECK (key_hash LIKE '$argon2id$%'),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    expires_at timestamptz NOT NULL DEFAULT clock_timestamp() + interval '1 hour',
    PRIMARY KEY (account_id, fingerprint)
);

-- Consumption through password recovery, MFA or email change, as well as
-- revocation and replacement, invalidates all as-yet-unconfirmed alternatives.
CREATE FUNCTION clear_recovery_key_candidates() RETURNS trigger
LANGUAGE plpgsql
SET search_path FROM CURRENT
AS $$
BEGIN
    DELETE FROM account_recovery_key_candidates WHERE account_id=NEW.account_id;
    RETURN NEW;
END;
$$;

CREATE TRIGGER clear_recovery_key_candidates
AFTER UPDATE OF key_hash, confirmed_at, used_at, revoked_at ON account_recovery_keys
FOR EACH ROW
WHEN ((OLD.key_hash, OLD.confirmed_at, OLD.used_at, OLD.revoked_at)
      IS DISTINCT FROM (NEW.key_hash, NEW.confirmed_at, NEW.used_at, NEW.revoked_at))
EXECUTE FUNCTION clear_recovery_key_candidates();
