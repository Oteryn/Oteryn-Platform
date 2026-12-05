CREATE OR REPLACE TRIGGER support_sanction_export_legacy
    AFTER INSERT OR UPDATE ON sanctions
    FOR EACH ROW WHEN (NOT NEW.withdrawn AND NEW.enforcement_profile IS NULL)
    EXECUTE FUNCTION support_sanction_export_legacy();
