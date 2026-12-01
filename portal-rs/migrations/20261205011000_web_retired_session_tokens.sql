-- Retain hashes only while the replacement session exists. These hashes never
-- resolve an identity and are used only to suppress stale form responses.
CREATE TABLE web_retired_session_tokens (
    id_hash bytea PRIMARY KEY,
    session_id uuid NOT NULL REFERENCES web_sessions(session_id) ON DELETE CASCADE
);
CREATE INDEX web_retired_session_tokens_session_id ON web_retired_session_tokens(session_id);

CREATE FUNCTION web_remember_retired_session_token() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO web_retired_session_tokens (id_hash, session_id)
    VALUES (OLD.id_hash, OLD.session_id);
    RETURN NEW;
END;
$$;

CREATE TRIGGER web_remember_retired_session_token
AFTER UPDATE OF id_hash ON web_sessions
FOR EACH ROW WHEN (OLD.id_hash IS DISTINCT FROM NEW.id_hash)
EXECUTE FUNCTION web_remember_retired_session_token();
