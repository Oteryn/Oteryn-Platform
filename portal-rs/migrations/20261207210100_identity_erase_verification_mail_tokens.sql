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
    NEW.payload := (NEW.payload - 'token') || jsonb_build_object(
        'token_sha256', encode(sha256(convert_to(NEW.payload->>'token', 'UTF8')), 'hex')
    );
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
SET state = CASE WHEN o.state IN ('pending', 'running') THEN 'dead' ELSE o.state END,
    leased_until = NULL
WHERE o.kind = 'email.verify' AND jsonb_typeof(o.payload) = 'object' AND o.payload ? 'token'
  AND (o.state IN ('done', 'dead') OR NOT EXISTS (
      SELECT FROM account_email_tokens t
      WHERE t.token_hash = sha256(convert_to(o.payload->>'token', 'UTF8'))
        AND t.account_id::text = o.payload->>'account_id'
        AND t.used_at IS NULL AND t.expires_at > statement_timestamp()
  ));

-- Keep recipient resolution tied to the verification token and account.
CREATE OR REPLACE VIEW admin_mail_outbox AS
SELECT o.id, o.kind AS queue_kind,
    CASE WHEN o.kind = 'notify.email' THEN 'notify.' || coalesce(e.template_kind, e.category, 'email')
         ELSE o.kind END AS kind,
    CASE WHEN o.mail_cancelled_at IS NOT NULL THEN 'cancelled'
         WHEN o.state = 'done' THEN 'sent'
         WHEN o.state = 'pending' AND o.last_error IS NOT NULL THEN 'failed'
         ELSE o.state END AS state,
    CASE o.kind
        WHEN 'notify.email' THEN e.recipient
        WHEN 'email.account_exists' THEN coalesce(o.payload->>'email',
             CASE WHEN a.email_change_blocked_until = '-infinity' THEN a.email END)
        WHEN 'email.verify' THEN
            CASE WHEN a.status <> 'closed' AND EXISTS (
                SELECT 1 FROM account_email_tokens t
                WHERE t.token_hash = CASE
                    WHEN o.payload ? 'token' THEN sha256(convert_to(o.payload->>'token', 'UTF8'))
                    WHEN o.payload->>'token_sha256' ~ '^[0-9a-f]{64}$'
                    THEN decode(o.payload->>'token_sha256', 'hex')
                END
                  AND t.account_id = a.id AND t.purpose = 'verify_email'
            ) AND a.email_change_blocked_until = '-infinity' THEN a.email END
        WHEN 'email.password-reset' THEN
            CASE WHEN a.status <> 'closed' AND r.account_id IS NOT NULL THEN coalesce(r.recovery_email, a.email) END
    END AS recipient,
    o.attempts, o.last_error, o.created_at
FROM outbox o
LEFT JOIN email_outbox e ON e.id = CASE
    WHEN o.kind = 'notify.email' AND pg_input_is_valid(o.payload #>> '{}', 'uuid')
    THEN (o.payload #>> '{}')::uuid END
LEFT JOIN accounts a ON a.id = CASE
    WHEN o.kind <> 'notify.email' AND pg_input_is_valid(o.payload->>'account_id', 'uuid')
    THEN (o.payload->>'account_id')::uuid END
LEFT JOIN account_password_resets r ON o.kind = 'email.password-reset'
    AND r.account_id = a.id AND r.created_at = o.mail_reset_issued_at
WHERE o.kind IN ('email.account_exists', 'email.verify', 'email.password-reset', 'notify.email');
