-- The legacy column mirrors the canonical name during a binary rollback.
-- The canonical column enforces 80 characters for both copies. Both profile
-- handlers still validate their own input at 64 characters.
ALTER TABLE accounts DROP CONSTRAINT accounts_profile_display_name_check;

CREATE FUNCTION sync_account_display_names() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.status = 'closed' THEN
        NEW.display_name := '';
    ELSIF TG_OP = 'INSERT' THEN
        IF NEW.display_name = '' THEN
            NEW.display_name := NEW.profile_display_name;
        END IF;
    ELSIF NEW.display_name IS NOT DISTINCT FROM OLD.display_name
          AND NEW.profile_display_name IS DISTINCT FROM OLD.profile_display_name THEN
        -- Only the older writer changed the name, possibly clearing it.
        NEW.display_name := NEW.profile_display_name;
    END IF;
    NEW.profile_display_name := NEW.display_name;
    RETURN NEW;
END;
$$;

CREATE TRIGGER account_display_names_sync
    BEFORE INSERT OR UPDATE OF display_name, profile_display_name, status ON accounts
    FOR EACH ROW EXECUTE FUNCTION sync_account_display_names();

UPDATE accounts SET profile_display_name = display_name
WHERE profile_display_name IS DISTINCT FROM display_name
   OR (status = 'closed' AND display_name <> '');
