-- Recheck the playable day when the transaction commits its slots and audit.
CREATE FUNCTION puzzles_daily_enforce_publication_cutoff() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.day < (clock_timestamp() AT TIME ZONE 'UTC')::date THEN
        RAISE EXCEPTION 'daily puzzle day has ended'
            USING ERRCODE = 'check_violation', CONSTRAINT = 'puzzles_daily_publication_cutoff';
    END IF;
    RETURN NULL;
END;
$$;

CREATE CONSTRAINT TRIGGER puzzles_daily_publication_cutoff
    AFTER INSERT ON puzzles_daily DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW WHEN (NEW.publication_id IS NOT NULL)
    EXECUTE FUNCTION puzzles_daily_enforce_publication_cutoff();
