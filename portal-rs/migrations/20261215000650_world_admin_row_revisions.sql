ALTER TABLE world_visibility ADD COLUMN revision uuid NOT NULL DEFAULT uuidv7();
ALTER TABLE world_admin_names ADD COLUMN revision uuid NOT NULL DEFAULT uuidv7();

-- Every writer, including WorldStore and older processes, invalidates reviewed forms.
CREATE FUNCTION world_advance_admin_row_revision() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    NEW.revision := uuidv7();
    RETURN NEW;
END;
$$;

CREATE TRIGGER world_visibility_revision
    BEFORE UPDATE ON world_visibility
    FOR EACH ROW EXECUTE FUNCTION world_advance_admin_row_revision();
CREATE TRIGGER world_admin_names_revision
    BEFORE UPDATE ON world_admin_names
    FOR EACH ROW EXECUTE FUNCTION world_advance_admin_row_revision();
