-- Existing cookies keep their legacy format until the next rotation.
-- Time-ordered UUIDs remain ahead of cookies issued after a restored snapshot.
ALTER TABLE web_sessions ADD COLUMN cookie_order uuid;

CREATE FUNCTION web_assign_session_cookie_order() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    NEW.cookie_order := uuidv7();
    RETURN NEW;
END;
$$;

CREATE TRIGGER web_assign_session_cookie_order
BEFORE UPDATE OF id_hash ON web_sessions
FOR EACH ROW WHEN (OLD.id_hash IS DISTINCT FROM NEW.id_hash)
EXECUTE FUNCTION web_assign_session_cookie_order();

-- Retain only the authorization request and a digest of its browser proof.
-- This row grants neither a browser session nor an OAuth authorization code.
CREATE TABLE web_native_signup_continuations (
    account_id uuid PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    selector uuid NOT NULL,
    proof_hash bytea NOT NULL,
    target text NOT NULL,
    expires_at timestamptz NOT NULL,
    verification_hash bytea UNIQUE
);
CREATE INDEX web_native_signup_selector ON web_native_signup_continuations(selector, proof_hash);
CREATE INDEX web_native_signup_expiry ON web_native_signup_continuations(expires_at);
