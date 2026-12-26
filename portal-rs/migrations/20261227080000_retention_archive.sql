-- An encrypted copy is stored here before a scheduled cleanup removes personal
-- data. The worker writes the copy and changes the source in one transaction.
CREATE TABLE retention_archive (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    source_table text NOT NULL CHECK (length(source_table) BETWEEN 1 AND 63),
    source_key uuid NOT NULL,
    policy text NOT NULL CHECK (length(policy) BETWEEN 1 AND 64),
    -- Every account whose personal data the copy may contain.
    account_ids uuid[] NOT NULL CHECK (cardinality(account_ids) > 0),
    nonce bytea NOT NULL CHECK (octet_length(nonce) = 12),
    payload bytea NOT NULL CHECK (octet_length(payload) > 16),
    archived_at timestamptz NOT NULL DEFAULT now(),
    purge_after timestamptz NOT NULL,
    restored_at timestamptz,
    UNIQUE (source_table, source_key),
    CHECK (purge_after > archived_at)
);
CREATE INDEX retention_archive_purge ON retention_archive (purge_after, id);
CREATE INDEX retention_archive_accounts ON retention_archive USING gin (account_ids);

-- Replaced addresses stay while a referral invitation still needs them.
CREATE INDEX referral_email_invitations_recipient_lower
    ON referral_email_invitations (lower(recipient));

-- Account disposal also removes every copy that concerns the account.
CREATE FUNCTION retention_archive_dispose() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM retention_archive WHERE account_ids @> ARRAY[NEW.account_id];
    RETURN NULL;
END;
$$;
CREATE TRIGGER retention_archive_dispose
    AFTER UPDATE OF disposed_at ON account_terminations FOR EACH ROW
    WHEN (OLD.disposed_at IS NULL AND NEW.disposed_at IS NOT NULL)
    EXECUTE FUNCTION retention_archive_dispose();
