-- Bound the cancelled, never-claimed delivery lookup to the exact reset issuance.
CREATE INDEX outbox_cancelled_unclaimed_password_reset_issuance
    ON outbox ((payload->>'account_id'), mail_reset_issued_at)
    WHERE kind = 'email.password-reset' AND state = 'dead'
        AND mail_cancelled_at IS NOT NULL AND attempts = 0;
