-- Match and order delivery witnesses for only the current issuance.
CREATE INDEX outbox_reset_delivery_witness
    ON outbox (mail_reset_issued_at, (payload->>'account_id'), created_at DESC, id DESC)
    WHERE kind = 'email.password-reset';
