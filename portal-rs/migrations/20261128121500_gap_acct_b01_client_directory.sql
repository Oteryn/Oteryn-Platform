-- A channel is published to the client directory only with explicit display metadata.
ALTER TABLE game_channels
    ADD COLUMN directory_name text,
    ADD COLUMN directory_pvp_type text,
    ADD COLUMN directory_region text,
    ADD CONSTRAINT game_channels_directory_metadata CHECK (
        num_nonnulls(directory_name, directory_pvp_type, directory_region) = 0
        OR (num_nonnulls(directory_name, directory_pvp_type, directory_region) = 3
            AND octet_length(directory_name) BETWEEN 1 AND 96
            AND directory_name !~ U&'[\0001-\001F\007F-\009F]'
            AND directory_pvp_type IN ('OPTIONAL_PVP', 'OPEN_PVP')
            AND octet_length(directory_region) BETWEEN 1 AND 32
            AND directory_region !~ U&'[\0001-\001F\007F-\009F]')
    );

CREATE INDEX game_channels_directory_public
    ON game_channels (world_id, channel_id) WHERE directory_name IS NOT NULL;

CREATE TABLE client_directory_epoch (
    id smallint PRIMARY KEY CHECK (id = 1),
    revision bigint NOT NULL DEFAULT 0 CHECK (revision >= 0),
    modified_in xid8
);
INSERT INTO client_directory_epoch (id) VALUES (1);

CREATE FUNCTION advance_client_directory_epoch() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    writer xid8 := pg_current_xact_id();
BEGIN
    UPDATE client_directory_epoch SET revision = revision + 1, modified_in = writer
    WHERE id = 1 AND modified_in IS DISTINCT FROM writer;
    RETURN NULL;
END;
$$;

CREATE TRIGGER client_directory_world_membership
    AFTER INSERT OR DELETE ON world_status
    FOR EACH ROW EXECUTE FUNCTION advance_client_directory_epoch();
CREATE TRIGGER client_directory_world_display
    AFTER UPDATE OF id, name ON world_status
    FOR EACH ROW WHEN ((OLD.id, OLD.name) IS DISTINCT FROM (NEW.id, NEW.name))
    EXECUTE FUNCTION advance_client_directory_epoch();

CREATE TRIGGER client_directory_channel_added
    AFTER INSERT ON game_channels
    FOR EACH ROW WHEN (NEW.directory_name IS NOT NULL)
    EXECUTE FUNCTION advance_client_directory_epoch();
CREATE TRIGGER client_directory_channel_removed
    AFTER DELETE ON game_channels
    FOR EACH ROW WHEN (OLD.directory_name IS NOT NULL)
    EXECUTE FUNCTION advance_client_directory_epoch();
CREATE TRIGGER client_directory_channel_display
    AFTER UPDATE ON game_channels
    FOR EACH ROW WHEN (
        (OLD.directory_name IS NOT NULL OR NEW.directory_name IS NOT NULL)
        AND (OLD.world_id, OLD.channel_id, OLD.directory_name, OLD.directory_pvp_type, OLD.directory_region)
            IS DISTINCT FROM
            (NEW.world_id, NEW.channel_id, NEW.directory_name, NEW.directory_pvp_type, NEW.directory_region)
    )
    EXECUTE FUNCTION advance_client_directory_epoch();

-- LCFA replaces its snapshot and roster in the same transaction. Count each
-- accepted snapshot change per account so anonymous reads expose only public changes.
ALTER TABLE account_character_snapshots
    ADD COLUMN directory_revision bigint NOT NULL DEFAULT 0 CHECK (directory_revision >= 0);

CREATE FUNCTION advance_client_directory_owner_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        NEW.directory_revision := 1;
    ELSIF (OLD.projection_epoch, OLD.projection_revision, OLD.content_digest)
          IS DISTINCT FROM (NEW.projection_epoch, NEW.projection_revision, NEW.content_digest) THEN
        NEW.directory_revision := OLD.directory_revision + 1;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER client_directory_owner_revision
    BEFORE INSERT OR UPDATE ON account_character_snapshots
    FOR EACH ROW EXECUTE FUNCTION advance_client_directory_owner_revision();
