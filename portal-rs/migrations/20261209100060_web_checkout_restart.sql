-- Keep the anonymous checkout handoff at the rotation that retires its cookie.
-- The retired token still resolves no identity, credentials, or live session data.
ALTER TABLE web_retired_session_tokens ADD COLUMN checkout_return text;

CREATE OR REPLACE FUNCTION web_remember_retired_session_token() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO web_retired_session_tokens (id_hash, session_id, checkout_return)
    VALUES (OLD.id_hash, OLD.session_id,
        CASE WHEN OLD.account_id IS NULL
            AND jsonb_typeof(OLD.data->'oauth_return') = 'string'
            AND starts_with(OLD.data->>'oauth_return', '/native-account/coin-checkout/')
            AND octet_length(OLD.data->>'oauth_return') <= 128
        THEN OLD.data->>'oauth_return' END);
    RETURN NEW;
END;
$$;
