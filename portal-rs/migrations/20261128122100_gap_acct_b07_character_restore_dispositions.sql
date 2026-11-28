ALTER TABLE character_restore_queue ADD COLUMN review_revision bigint NOT NULL DEFAULT 1;
CREATE INDEX character_restore_queue_unresolved_page
    ON character_restore_queue (id) WHERE resolved_at IS NULL;
CREATE INDEX character_restore_notice_generation
    ON character_restore_notices (new_recovery_generation);
CREATE INDEX character_restore_reopens_replacement
    ON character_restore_reopens (operation_id, new_receipt_id) WHERE new_receipt_id IS NOT NULL;

-- Existing alarm writers can reopen a previously reviewed queue row.
CREATE FUNCTION character_restore_bump_review_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.review_revision := OLD.review_revision + 1;
    RETURN NEW;
END;
$$;
CREATE TRIGGER character_restore_queue_review_revision BEFORE UPDATE ON character_restore_queue
    FOR EACH ROW EXECUTE FUNCTION character_restore_bump_review_revision();

CREATE TABLE character_restore_dispositions (
    queue_id bigint NOT NULL REFERENCES character_restore_queue(id),
    review_version text NOT NULL CHECK (review_version ~ '^[0-9a-f]{64}$'),
    decision text NOT NULL CHECK (decision IN ('retain', 'resolve')),
    audit_id uuid NOT NULL UNIQUE REFERENCES audit_log(id),
    PRIMARY KEY (queue_id, review_version)
);
CREATE TRIGGER character_restore_dispositions_append_only
    BEFORE UPDATE OR DELETE OR TRUNCATE ON character_restore_dispositions
    FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_log_mutation();
