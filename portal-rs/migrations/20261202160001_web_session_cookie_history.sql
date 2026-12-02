-- Remember superseded bearer hashes so a late form GET cannot create an
-- anonymous cookie over the live successor. Retired sessions can carry only
-- the explicitly selected data needed by the next anonymous form.
CREATE TABLE web_session_cookie_history (
    id_hash bytea PRIMARY KEY CHECK (octet_length(id_hash) = 32),
    successor_id uuid,
    data jsonb,
    expires_at timestamptz NOT NULL,
    CHECK ((successor_id IS NOT NULL) <> (data IS NOT NULL))
);

CREATE INDEX web_session_cookie_history_expiry ON web_session_cookie_history(expires_at);

CREATE FUNCTION remember_web_session_rotation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO web_session_cookie_history (id_hash, successor_id, expires_at)
    VALUES (OLD.id_hash, NEW.session_id, OLD.absolute_expires_at);
    RETURN NEW;
END;
$$;

CREATE TRIGGER remember_web_session_rotation AFTER UPDATE OF id_hash ON web_sessions
    FOR EACH ROW WHEN (OLD.id_hash IS DISTINCT FROM NEW.id_hash)
    EXECUTE FUNCTION remember_web_session_rotation();
