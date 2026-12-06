ALTER TABLE account_email_changes
    DROP CONSTRAINT account_email_changes_recovery_attempt,
    ADD CONSTRAINT account_email_changes_recovery_attempt CHECK (
        (recovery_key_used_at IS NULL) = (recovery_retry_until IS NULL)
        AND (
            recovery_key_used_at IS NULL
            OR immediate
            OR (kind = 'primary' AND initiated_by_staff AND owner_approved_at IS NOT NULL)
        )
    );
