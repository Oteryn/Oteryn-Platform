-- Bind a continuation to the original key consumption and current account fence.
-- Legacy pending changes keep their existing links. They lack this binding.
ALTER TABLE account_email_changes
    ADD COLUMN recovery_key_used_at timestamptz,
    ADD COLUMN recovery_generation bigint,
    ADD CONSTRAINT account_email_change_recovery_binding CHECK (
        (recovery_key_used_at IS NULL) = (recovery_generation IS NULL)
        AND (recovery_generation IS NULL OR (recovery_generation > 0 AND immediate))
    );
