CREATE INDEX audit_log_analytics_expiry_idx ON audit_log (created_at, id)
    WHERE action IN ('admin.analytics.read', 'admin.analytics.denied');

-- Keep the statement-level protection for all updates and truncations.
CREATE OR REPLACE TRIGGER audit_log_append_only
    BEFORE UPDATE OR TRUNCATE ON audit_log
    FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_log_mutation();

-- Check the actual deleted rows so mixed deletes roll back atomically.
-- Preserve digest records and seals for historical evidence. A backdated
-- event assigned to a newer evidence day must survive its 90-day export window.
CREATE FUNCTION check_analytics_access_audit_delete() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    IF (SELECT count(*) FROM (SELECT 1 FROM deleted_audit_rows LIMIT 1001) AS batch) > 1000
       OR EXISTS (
           SELECT 1 FROM deleted_audit_rows
           WHERE action NOT IN ('admin.analytics.read', 'admin.analytics.denied')
              OR created_at > statement_timestamp() - interval '9600 hours'
              OR evidence_day >= (statement_timestamp() AT TIME ZONE 'UTC')::date - 90
       ) THEN
        RAISE EXCEPTION 'audit_log is append-only except for expired analytics access batches'
            USING ERRCODE = '42501';
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER audit_log_analytics_expiry_only
    AFTER DELETE ON audit_log
    REFERENCING OLD TABLE AS deleted_audit_rows
    FOR EACH STATEMENT EXECUTE FUNCTION check_analytics_access_audit_delete();

CREATE FUNCTION prune_analytics_access_audit() RETURNS bigint
    LANGUAGE sql AS $$
    WITH expired AS (
        SELECT id FROM audit_log
        WHERE action IN ('admin.analytics.read', 'admin.analytics.denied')
          AND created_at <= statement_timestamp() - interval '9600 hours'
          AND (evidence_day IS NULL OR
               evidence_day < (statement_timestamp() AT TIME ZONE 'UTC')::date - 90)
        ORDER BY created_at, id
        LIMIT 1000
        FOR UPDATE SKIP LOCKED
    ), deleted AS (
        DELETE FROM audit_log
        WHERE id = ANY (ARRAY(SELECT id FROM expired))
        RETURNING id
    )
    SELECT count(*) FROM deleted;
$$;
