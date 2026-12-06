-- The legacy backfills can mistake a live staff edit for an original seed.
-- Defer these onboarding editions to the history-aware recovery migrations.
CREATE FUNCTION defer_onboarding_seed_baseline() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (
        SELECT FROM _sqlx_migrations WHERE version = 20261204110000 AND success
    ) AND EXISTS (
        SELECT FROM pages p
        JOIN _sqlx_migrations m ON m.version = 20261124120002 AND m.success
                               AND m.installed_on = p.created_at
        WHERE p.slug = NEW.object_key AND NEW.snapshot ->> 'page_id' = p.id::text
    ) THEN
        RETURN NULL;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER editorial_revisions_defer_onboarding_seed
    BEFORE INSERT ON editorial_revisions FOR EACH ROW
    WHEN (NEW.kind = 'page' AND NEW.baseline AND NEW.actor IS NULL)
    EXECUTE FUNCTION defer_onboarding_seed_baseline();
