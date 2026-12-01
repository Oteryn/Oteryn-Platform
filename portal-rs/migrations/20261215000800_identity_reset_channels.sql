-- Existing proofs retain their token, binding, expiry and reissue grant.
ALTER TABLE account_password_resets
    ADD COLUMN is_backup boolean GENERATED ALWAYS AS (backup_verified_at IS NOT NULL) STORED,
    ADD COLUMN redelivered_at timestamptz,
    ADD COLUMN redelivery_token_hash bytea CHECK (
        redelivery_token_hash IS NULL OR
        (octet_length(redelivery_token_hash) = 32 AND redelivered_at IS NOT NULL));

ALTER TABLE account_password_resets
    DROP CONSTRAINT account_password_resets_pkey,
    ADD PRIMARY KEY (account_id, is_backup),
    ADD UNIQUE (account_id, created_at);

-- Each new job names its channel. Legacy jobs keep their existing witnesses,
-- including NULL where the issue could not be identified at insertion time.
CREATE OR REPLACE FUNCTION capture_mail_reset_issuance() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF pg_input_is_valid(NEW.payload->>'account_id', 'uuid') THEN
        SELECT created_at INTO NEW.mail_reset_issued_at FROM account_password_resets
        WHERE account_id = (NEW.payload->>'account_id')::uuid
          AND (NEW.payload->'backup' IS NULL OR to_jsonb(is_backup) = NEW.payload->'backup')
        ORDER BY created_at DESC LIMIT 1;
    END IF;
    RETURN NEW;
END;
$$;

CREATE INDEX outbox_legacy_reset_delivery
    ON outbox ((payload->>'account_id'), created_at DESC, id DESC)
    WHERE kind='email.password-reset' AND mail_reset_issued_at IS NULL;

CREATE INDEX outbox_reset_delivery
    ON outbox ((payload->>'account_id'), mail_reset_issued_at, created_at DESC, id DESC)
    WHERE kind='email.password-reset' AND mail_reset_issued_at IS NOT NULL;
