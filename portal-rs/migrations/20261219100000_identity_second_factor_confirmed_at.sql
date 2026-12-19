-- TOTP keeps the time it was confirmed, so an e-mailed reset can tell how long
-- each second factor has been in place. Rows confirmed before this column use
-- their creation time.
ALTER TABLE account_mfa_totp ADD COLUMN confirmed_at timestamptz;
UPDATE account_mfa_totp SET confirmed_at = created_at WHERE confirmed;

ALTER TABLE email_outbox
    DROP CONSTRAINT email_outbox_template_kind_check,
    ADD CONSTRAINT email_outbox_template_kind_check
        CHECK (template_kind IN ('new-device', 'password-changed', 'news', 'support',
            'journal-reminder', 'recovery-key-confirmed', 'totp-confirmed'));
