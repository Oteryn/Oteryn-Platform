ALTER TABLE account_password_resets
    ADD COLUMN delivery_retried boolean NOT NULL DEFAULT false,
    ADD COLUMN key_reissue_email text,
    ADD COLUMN key_reissue_backup_verified_at timestamptz;

UPDATE account_password_resets
SET key_reissue_email = recovery_email, key_reissue_backup_verified_at = backup_verified_at
WHERE key_reissue_grant_hash IS NOT NULL;

ALTER TABLE account_password_resets
    DROP CONSTRAINT account_password_resets_key_reissue_complete,
    ADD CONSTRAINT account_password_resets_key_reissue_bound CHECK (
        (key_reissue_grant_hash IS NULL AND key_reissue_key_hash IS NULL AND key_reissue_expires_at IS NULL
            AND key_reissue_email IS NULL AND key_reissue_backup_verified_at IS NULL)
        OR (key_reissue_grant_hash IS NOT NULL AND octet_length(key_reissue_grant_hash) = 32
            AND key_reissue_key_hash IS NOT NULL AND key_reissue_expires_at IS NOT NULL
            AND key_reissue_email IS NOT NULL AND key_reissue_backup_verified_at IS NOT NULL)
    );

CREATE INDEX outbox_legacy_dead_password_reset
    ON outbox ((payload->>'account_id'), created_at)
    WHERE kind = 'email.password-reset' AND state = 'dead'
        AND mail_cancelled_at IS NULL AND mail_reset_issued_at IS NULL;

CREATE INDEX outbox_running_password_reset_issuance
    ON outbox (mail_reset_issued_at, (payload->>'account_id'))
    WHERE kind = 'email.password-reset' AND state = 'running';
