-- Future slots are staged in place, including slots created before this migration.
-- Replacement is delete-and-insert so a new slot always gets a fresh puzzle ID.
CREATE OR REPLACE FUNCTION puzzles_daily_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' AND OLD.day > (clock_timestamp() AT TIME ZONE 'UTC')::date THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION 'published daily puzzles are immutable';
END;
$$;

-- A transaction that deletes staged slots must still be before release at commit.
-- Honor the legacy catalogue rollback's explicit disable before queuing any event.
CREATE FUNCTION puzzles_daily_immutable_enabled(relation oid) RETURNS boolean
LANGUAGE sql STABLE AS $$
    SELECT EXISTS (
        SELECT FROM pg_catalog.pg_trigger
        WHERE tgrelid = relation AND tgname = 'puzzles_daily_immutable'
          AND tgenabled <> 'D'
    );
$$;

CREATE CONSTRAINT TRIGGER puzzles_daily_staged_cutoff
    AFTER DELETE ON puzzles_daily DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW WHEN (puzzles_daily_immutable_enabled(OLD.tableoid))
    EXECUTE FUNCTION puzzles_daily_immutable();
