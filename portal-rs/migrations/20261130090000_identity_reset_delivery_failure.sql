-- Bound the failed-delivery lookup to the exact reset issuance.
CREATE INDEX outbox_failed_password_reset_issuance
    ON outbox (mail_reset_issued_at, (payload->>'account_id'))
    WHERE kind = 'email.password-reset' AND state = 'dead' AND mail_cancelled_at IS NULL;
