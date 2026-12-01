-- Browser reset requests look up the matching unclaimed delivery before replacing a link.
CREATE INDEX outbox_unclaimed_password_reset_issuance
    ON outbox (mail_reset_issued_at, (payload->>'account_id'))
    WHERE kind = 'email.password-reset' AND state = 'pending' AND attempts = 0;
