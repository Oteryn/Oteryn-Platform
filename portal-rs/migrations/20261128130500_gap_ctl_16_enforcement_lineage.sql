-- One immutable receipt for every authorized MUTE/JAIL transition. Local-only
-- decisions have no export revision or operation, even when retried after enable.
CREATE TABLE support_enforcement_lineage (
    decision_id uuid PRIMARY KEY CHECK (uuid_extract_version(decision_id) IS NOT DISTINCT FROM 7),
    sanction_stream_id uuid NOT NULL CHECK (uuid_extract_version(sanction_stream_id) IS NOT DISTINCT FROM 7),
    intent text NOT NULL CHECK (intent IN ('APPLY','REPLACE','REVOKE')),
    decision_revision bigint,
    operation_id uuid UNIQUE REFERENCES support_enforcement_commands(operation_id),
    audit_ref uuid NOT NULL REFERENCES audit_log(id),
    request jsonb NOT NULL,
    CHECK ((decision_revision IS NULL) = (operation_id IS NULL)),
    UNIQUE (sanction_stream_id, decision_revision),
    FOREIGN KEY (sanction_stream_id, decision_revision)
        REFERENCES support_sanction_export_revisions(sanction_stream_id, decision_revision)
);
CREATE UNIQUE INDEX support_enforcement_lineage_endpoints
    ON support_enforcement_lineage(sanction_stream_id, intent)
    WHERE intent IN ('APPLY','REVOKE');
CREATE INDEX support_enforcement_lineage_audit ON support_enforcement_lineage(audit_ref);
CREATE TRIGGER support_enforcement_lineage_immutable
    BEFORE UPDATE OR DELETE ON support_enforcement_lineage
    FOR EACH ROW EXECUTE FUNCTION support_enforcement_immutable();
