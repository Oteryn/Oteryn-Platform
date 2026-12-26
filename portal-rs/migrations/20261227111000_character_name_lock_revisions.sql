-- Platform name lock decisions, in the order the game reads them
-- (OTERYN_GAME_NAME_LOCK_STREAM_V1). `character_namelocks` keeps the current state;
-- a stream without a row here was decided elsewhere and is never published.
CREATE TABLE character_name_lock_revisions (
    -- Assigned under the name lock advisory lock, so commit order is position order.
    position bigint PRIMARY KEY CHECK (position > 0),
    -- The cursor after this row. Random, so a restored database never takes a
    -- cursor it lost for one it reissued.
    publication_id uuid NOT NULL UNIQUE DEFAULT gen_random_uuid(),
    stream_id uuid NOT NULL CHECK (uuid_extract_version(stream_id) = 7),
    character_id uuid NOT NULL CHECK (uuid_extract_version(character_id) = 7),
    decision_revision bigint NOT NULL CHECK (decision_revision BETWEEN 1 AND 9007199254740991),
    state text NOT NULL CHECK (state IN ('ACTIVE','LIFTED')),
    reason_code integer NOT NULL CHECK (reason_code BETWEEN 0 AND 65535),
    expires_at_ms bigint CHECK (expires_at_ms > 0),
    -- Private: never part of the stream. A rename has neither a note nor an actor.
    locked_name text NOT NULL CHECK (octet_length(locked_name) BETWEEN 1 AND 64),
    note text CHECK (char_length(note) BETWEEN 1 AND 500),
    decided_by uuid REFERENCES accounts(id),
    decided_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    UNIQUE (stream_id, decision_revision),
    FOREIGN KEY (character_id, stream_id) REFERENCES character_namelocks(character_id, stream_id),
    CHECK ((note IS NULL) = (decided_by IS NULL)),
    CHECK (state = 'LIFTED' OR decided_by IS NOT NULL)
);
CREATE INDEX character_name_lock_revisions_character
    ON character_name_lock_revisions(character_id, stream_id);
CREATE INDEX character_name_lock_revisions_decided_by
    ON character_name_lock_revisions(decided_by);

CREATE FUNCTION character_name_lock_revisions_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'name lock revisions are append only' USING ERRCODE = '23514';
END $$;
CREATE TRIGGER character_name_lock_revisions_immutable
    BEFORE UPDATE OR DELETE ON character_name_lock_revisions
    FOR EACH ROW EXECUTE FUNCTION character_name_lock_revisions_immutable();
