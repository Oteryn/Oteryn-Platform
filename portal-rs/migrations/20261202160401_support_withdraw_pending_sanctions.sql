ALTER TABLE sanctions
    ADD COLUMN withdrawn boolean NOT NULL DEFAULT false,
    ADD CHECK (NOT withdrawn OR (status = 'revoked' AND approved_by IS NULL AND expires_at IS NULL));

-- No Game revision exists for a pending proposal. A withdrawal must keep it private.
CREATE OR REPLACE TRIGGER support_sanction_export_legacy
    AFTER INSERT OR UPDATE ON sanctions
    FOR EACH ROW WHEN (NOT NEW.withdrawn)
    EXECUTE FUNCTION support_sanction_export_legacy();
