-- Installed before reconciliation when the mirror is pending. The live name
-- follows the existing migration policy. Retain the displaced canonical value
-- when both inputs are populated, since owner audits cannot identify the writer.
ALTER TABLE accounts ADD COLUMN display_name_before_mirroring text;

CREATE FUNCTION retain_rollback_display_name_candidate() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.status = 'closed' THEN
        NEW.display_name_before_mirroring := NULL;
    ELSIF OLD.display_name = OLD.profile_display_name
          AND NEW.display_name IS DISTINCT FROM OLD.display_name THEN
        -- A subsequent effective save resolves the conflict.
        NEW.display_name_before_mirroring := NULL;
    ELSIF OLD.display_name <> '' AND OLD.profile_display_name <> ''
          AND OLD.display_name IS DISTINCT FROM OLD.profile_display_name
          AND NEW.display_name = OLD.profile_display_name THEN
        NEW.display_name_before_mirroring := OLD.display_name;
    END IF;
    RETURN NEW;
END;
$$;

-- PostgreSQL orders triggers by name. After installation this runs after the
-- mirror so a save through either column retires the candidate.
CREATE TRIGGER account_display_names_sync_retain_candidate
    BEFORE UPDATE OF display_name, profile_display_name, status ON accounts
    FOR EACH ROW EXECUTE FUNCTION retain_rollback_display_name_candidate();
