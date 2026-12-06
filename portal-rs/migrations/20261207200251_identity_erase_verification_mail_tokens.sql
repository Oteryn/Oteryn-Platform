-- Install the token trigger first to follow issuance lock order.
CREATE FUNCTION erase_pruned_verification_mail_token() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE outbox
    SET state = 'dead', leased_until = NULL, updated_at = statement_timestamp(),
        last_error = 'verification token is no longer available'
    WHERE kind = 'email.verify' AND jsonb_typeof(payload) = 'object' AND payload ? 'token'
      AND sha256(convert_to(payload->>'token', 'UTF8')) = OLD.token_hash
      AND payload->>'account_id' = OLD.account_id::text;
    RETURN OLD;
END;
$$;

CREATE TRIGGER erase_pruned_verification_mail_token
    AFTER DELETE ON account_email_tokens
    FOR EACH ROW EXECUTE FUNCTION erase_pruned_verification_mail_token();

-- A delivery acknowledgement and terminal queue failures erase the bearer
-- atomically with the state transition, including on older workers.
CREATE FUNCTION erase_terminal_verification_mail_token() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.payload := NEW.payload - 'token';
    RETURN NEW;
END;
$$;

CREATE TRIGGER erase_terminal_verification_mail_token
    BEFORE INSERT OR UPDATE ON outbox
    FOR EACH ROW WHEN (NEW.kind = 'email.verify' AND NEW.state IN ('done', 'dead')
        AND jsonb_typeof(NEW.payload) = 'object' AND NEW.payload ? 'token')
    EXECUTE FUNCTION erase_terminal_verification_mail_token();

-- Token cleanup also runs when SMTP delivery is disabled. Find outstanding
-- copies by account and match their digest without scanning delivery history per deletion.
CREATE INDEX outbox_verification_mail_token
    ON outbox ((payload->>'account_id'))
    WHERE kind = 'email.verify' AND jsonb_typeof(payload) = 'object' AND payload ? 'token';

-- Legacy resends copied the same bearer. Keep at most one outstanding copy,
-- and retire all outstanding copies if that link was already delivered.
WITH copies AS (
    SELECT id, row_number() OVER (
        PARTITION BY payload->>'account_id', sha256(convert_to(payload->>'token', 'UTF8'))
        ORDER BY CASE state WHEN 'done' THEN 0 WHEN 'running' THEN 1 ELSE 2 END,
                 created_at DESC, id DESC
    ) AS copy_number
    FROM outbox
    WHERE kind = 'email.verify' AND jsonb_typeof(payload) = 'object' AND payload ? 'token'
      AND state IN ('done', 'running', 'pending')
)
UPDATE outbox o
SET state = 'dead', leased_until = NULL, last_error = 'duplicate verification delivery'
FROM copies
WHERE o.id = copies.id AND copies.copy_number > 1 AND o.state IN ('pending', 'running');

-- Remove historical bearers and retire outstanding mail with no live token.
UPDATE outbox o
SET payload = o.payload - 'token',
    state = CASE WHEN o.state IN ('pending', 'running') THEN 'dead' ELSE o.state END,
    leased_until = NULL
WHERE o.kind = 'email.verify' AND jsonb_typeof(o.payload) = 'object' AND o.payload ? 'token'
  AND (o.state IN ('done', 'dead') OR NOT EXISTS (
      SELECT FROM account_email_tokens t
      WHERE t.token_hash = sha256(convert_to(o.payload->>'token', 'UTF8'))
        AND t.account_id::text = o.payload->>'account_id'
        AND t.used_at IS NULL AND t.expires_at > statement_timestamp()
  ));
