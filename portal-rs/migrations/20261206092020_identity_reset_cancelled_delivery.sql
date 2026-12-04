-- Keep the exact-issuance lookup bounded when an unattempted reset email was cancelled.
CREATE INDEX outbox_cancelled_password_reset_issuance
    ON outbox (mail_reset_issued_at, (payload->>'account_id'))
    WHERE kind = 'email.password-reset' AND state = 'dead'
      AND mail_cancelled_at IS NOT NULL AND attempts = 0;
