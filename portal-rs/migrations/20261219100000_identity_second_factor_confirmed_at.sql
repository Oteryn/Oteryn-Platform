-- TOTP keeps the time it was confirmed, so an e-mailed reset can tell how long
-- each second factor has been in place. Existing rows use the latest audited
-- enrolment or in-place replacement, as a replacement keeps created_at.
ALTER TABLE account_mfa_totp ADD COLUMN confirmed_at timestamptz;
UPDATE account_mfa_totp t
SET confirmed_at = GREATEST(
    t.created_at,
    (SELECT max(a.created_at) FROM audit_log a
     WHERE a.actor = t.account_id AND a.target = 'mfa'
       AND a.action IN ('mfa.enrolled', 'mfa.replaced')))
WHERE t.confirmed;

ALTER TABLE email_outbox
    DROP CONSTRAINT email_outbox_template_kind_check,
    ADD CONSTRAINT email_outbox_template_kind_check
        CHECK (template_kind IN ('new-device', 'password-changed', 'news', 'support',
            'journal-reminder', 'recovery-key-confirmed', 'totp-confirmed'));
