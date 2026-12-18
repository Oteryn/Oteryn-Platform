-- A native Store listener holds the shared form of this lock on a dedicated
-- PostgreSQL session. Every writer of the active revision takes the exclusive
-- form before changing it, including the staff panel and the operator CLI.
CREATE FUNCTION store_guard_native_catalog_activation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.catalog_revision IS DISTINCT FROM OLD.catalog_revision
        AND NOT pg_try_advisory_xact_lock(29, TG_RELID::integer)
    THEN
        RAISE EXCEPTION 'A native Store listener still selects the active revision'
            USING ERRCODE = '55006', CONSTRAINT = 'store_native_catalog_pin';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER store_guard_native_catalog_activation
    BEFORE UPDATE OF catalog_revision ON store_active_catalog
    FOR EACH ROW EXECUTE FUNCTION store_guard_native_catalog_activation();
