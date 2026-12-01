-- Bind a retry to the exact consumed key and to the account's security
-- generation after the original signed-out recovery revoked authorizations.
ALTER TABLE account_email_changes
    ADD COLUMN retry_key_fingerprint bytea,
    ADD COLUMN retry_generation bigint,
    ADD COLUMN retry_until timestamptz,
    ADD CHECK ((retry_key_fingerprint IS NULL AND retry_generation IS NULL AND retry_until IS NULL)
        OR (kind = 'primary' AND immediate AND retry_key_fingerprint IS NOT NULL
            AND octet_length(retry_key_fingerprint) = 32
            AND retry_generation IS NOT NULL AND retry_generation > 0 AND retry_until IS NOT NULL));
