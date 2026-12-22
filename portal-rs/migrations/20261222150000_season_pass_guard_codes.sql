-- A refused change to a published season is a broken rule of the data, not an
-- internal error, so both guards report it as a check violation.
CREATE OR REPLACE FUNCTION pass_season_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'published pass seasons are immutable'
        USING ERRCODE = '23514';
END;
$$;

CREATE OR REPLACE FUNCTION pass_season_published() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pass_seasons
        WHERE id = NEW.season_id AND xmin = pg_current_xact_id()::xid) THEN
        RAISE EXCEPTION 'challenges and rewards are added only when a season is published'
            USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;
