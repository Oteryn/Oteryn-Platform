-- Recover the generation from the exact, already-validated A3 bytes, including
-- existing receipts, without updating the append-only journal.
CREATE FUNCTION support_enforcement_result_generation(raw bytea) RETURNS bigint
LANGUAGE sql IMMUTABLE STRICT AS $$
    SELECT (convert_from(raw, 'UTF8')::jsonb ->> 'recovery_generation')::bigint
$$;

ALTER TABLE support_enforcement_results
    ADD COLUMN recovery_generation bigint GENERATED ALWAYS AS
        (support_enforcement_result_generation(result)) STORED NOT NULL,
    ADD CHECK (recovery_generation > 0);
CREATE INDEX support_enforcement_results_generation
    ON support_enforcement_results(recovery_generation);

CREATE TABLE support_enforcement_restore_events (
    restore_event_id uuid PRIMARY KEY REFERENCES character_restore_notices(restore_event_id),
    restored_generation bigint NOT NULL CHECK (restored_generation > 0),
    new_generation bigint NOT NULL UNIQUE CHECK (new_generation > restored_generation)
);

CREATE TABLE support_enforcement_reopens (
    operation_id uuid NOT NULL REFERENCES support_enforcement_commands(operation_id),
    new_generation bigint NOT NULL REFERENCES support_enforcement_restore_events(new_generation),
    PRIMARY KEY (operation_id, new_generation)
);
CREATE INDEX support_enforcement_reopens_by_notice
    ON support_enforcement_reopens(new_generation);
CREATE INDEX support_enforcement_notice_generation
    ON character_restore_notices(new_recovery_generation);

-- The original revision sequence keeps its existing uniqueness constraints.
-- Each reopen allows a fresh sequence for the same operation.
CREATE TABLE support_enforcement_replacement_results (
    LIKE support_enforcement_results INCLUDING DEFAULTS INCLUDING GENERATED INCLUDING CONSTRAINTS,
    result_epoch bigint NOT NULL CHECK (recovery_generation >= result_epoch),
    PRIMARY KEY (operation_id, result_epoch, receipt_revision),
    FOREIGN KEY (operation_id, result_epoch)
        REFERENCES support_enforcement_reopens(operation_id, new_generation)
);
CREATE UNIQUE INDEX support_enforcement_replacement_terminal
    ON support_enforcement_replacement_results(operation_id, result_epoch) WHERE terminal;
CREATE INDEX support_enforcement_replacement_generation
    ON support_enforcement_replacement_results(recovery_generation);
CREATE TRIGGER support_enforcement_replacement_immutable
    BEFORE UPDATE OR DELETE ON support_enforcement_replacement_results
    FOR EACH ROW EXECUTE FUNCTION support_enforcement_immutable();

CREATE VIEW support_enforcement_current_results AS
SELECT r.operation_id, r.receipt_revision, r.state, r.terminal, r.result, r.result_digest,
       r.recovery_generation
FROM support_enforcement_results r
WHERE NOT EXISTS (
    SELECT 1 FROM support_enforcement_reopens reopen WHERE reopen.operation_id = r.operation_id
)
UNION ALL
SELECT r.operation_id, r.receipt_revision, r.state, r.terminal, r.result, r.result_digest,
       r.recovery_generation
FROM support_enforcement_replacement_results r
WHERE r.result_epoch = (
    SELECT max(reopen.new_generation)
    FROM support_enforcement_reopens reopen
    WHERE reopen.operation_id = r.operation_id
);
