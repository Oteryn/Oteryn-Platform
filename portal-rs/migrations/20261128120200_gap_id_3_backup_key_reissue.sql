-- One pending reissue per reset record, bound to the verified backup witness.
ALTER TABLE account_password_resets
    ADD COLUMN key_reissue_grant_hash bytea,
    ADD COLUMN key_reissue_key_hash text,
    ADD COLUMN key_reissue_expires_at timestamptz,
    ADD CONSTRAINT account_password_resets_key_reissue_complete CHECK (
        (key_reissue_grant_hash IS NULL AND key_reissue_key_hash IS NULL AND key_reissue_expires_at IS NULL)
        OR (key_reissue_grant_hash IS NOT NULL AND octet_length(key_reissue_grant_hash) = 32
            AND key_reissue_key_hash IS NOT NULL AND key_reissue_expires_at IS NOT NULL
            AND recovery_email IS NOT NULL AND backup_verified_at IS NOT NULL AND used_at IS NOT NULL)
    );

CREATE UNIQUE INDEX account_password_resets_key_reissue_grant
    ON account_password_resets (key_reissue_grant_hash)
    WHERE key_reissue_grant_hash IS NOT NULL;
