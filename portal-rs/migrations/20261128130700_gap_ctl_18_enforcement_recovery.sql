-- A3 accepts canonical ASCII receipt bodies. Derive the generation from the
-- original bytes for both existing and new evidence.
ALTER TABLE support_enforcement_results
    ADD COLUMN recovery_generation bigint GENERATED ALWAYS AS
        ((encode(result, 'escape')::jsonb->>'recovery_generation')::bigint) STORED
        NOT NULL CHECK (recovery_generation > 0),
    ADD COLUMN superseded_by_restore_event_id uuid
        REFERENCES character_restore_notices(restore_event_id);

-- Receipt revision keys remain unique across the lifetime of the operation.
-- Only the terminal uniqueness rule applies to current evidence.
DROP INDEX support_enforcement_results_terminal;
CREATE UNIQUE INDEX support_enforcement_results_terminal
    ON support_enforcement_results(operation_id)
    WHERE terminal AND superseded_by_restore_event_id IS NULL;
CREATE INDEX support_enforcement_results_current
    ON support_enforcement_results(operation_id, receipt_revision DESC)
    WHERE superseded_by_restore_event_id IS NULL;
CREATE INDEX support_enforcement_results_generation
    ON support_enforcement_results(recovery_generation, operation_id)
    WHERE superseded_by_restore_event_id IS NULL;
CREATE INDEX support_enforcement_results_superseded
    ON support_enforcement_results(superseded_by_restore_event_id)
    WHERE superseded_by_restore_event_id IS NOT NULL;

CREATE FUNCTION support_enforcement_preserve_result() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE'
       AND OLD.superseded_by_restore_event_id IS NULL
       AND NEW.superseded_by_restore_event_id IS NOT NULL
       AND (NEW.operation_id, NEW.receipt_revision, NEW.state, NEW.terminal,
            NEW.result, NEW.result_digest, NEW.received_at) IS NOT DISTINCT FROM
           (OLD.operation_id, OLD.receipt_revision, OLD.state, OLD.terminal,
            OLD.result, OLD.result_digest, OLD.received_at)
    THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'enforcement receipt evidence is immutable' USING ERRCODE = '23514';
END;
$$;
DROP TRIGGER support_enforcement_results_immutable ON support_enforcement_results;
CREATE TRIGGER support_enforcement_results_immutable
    BEFORE UPDATE OR DELETE ON support_enforcement_results
    FOR EACH ROW EXECUTE FUNCTION support_enforcement_preserve_result();

CREATE TABLE support_enforcement_restore_reopens (
    restore_event_id uuid NOT NULL REFERENCES character_restore_notices(restore_event_id),
    operation_id uuid NOT NULL REFERENCES support_enforcement_commands(operation_id),
    resolved_receipt_revision integer,
    PRIMARY KEY (restore_event_id, operation_id),
    FOREIGN KEY (operation_id, resolved_receipt_revision)
        REFERENCES support_enforcement_results(operation_id, receipt_revision)
);
CREATE INDEX support_enforcement_restore_reopens_receipt
    ON support_enforcement_restore_reopens(operation_id, resolved_receipt_revision);
CREATE INDEX support_enforcement_restore_reopens_open
    ON support_enforcement_restore_reopens(operation_id)
    WHERE resolved_receipt_revision IS NULL;
