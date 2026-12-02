ALTER TABLE account_email_changes
    ADD COLUMN previous_backup_email text,
    ADD COLUMN previous_backup_verified_at timestamptz,
    ADD COLUMN recovery_key_used_at timestamptz,
    ADD COLUMN recovery_retry_until timestamptz,
    ADD CONSTRAINT account_email_changes_backup_history CHECK (
        (previous_backup_email IS NULL) = (previous_backup_verified_at IS NULL)
        AND (previous_backup_email IS NULL OR kind = 'backup')
    ),
    ADD CONSTRAINT account_email_changes_recovery_attempt CHECK (
        (recovery_key_used_at IS NULL) = (recovery_retry_until IS NULL)
        AND (recovery_key_used_at IS NULL OR immediate)
    );

CREATE INDEX account_email_changes_backup_installations
    ON account_email_changes(account_id, applied_at) WHERE kind = 'backup';
