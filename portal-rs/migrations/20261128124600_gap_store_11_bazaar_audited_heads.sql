-- Serialize the backfill and trigger installation with issuance and evidence writers.
SELECT 1 FROM bazaar_game_issuer WHERE singleton FOR UPDATE;

-- Keep the receipt-only projection available to older readers. A new or
-- quarantined operation has audited generation zero and still counts as pending.
ALTER TABLE bazaar_command_receipt_heads
    ADD COLUMN audited_generation numeric(20,0) NOT NULL DEFAULT 0;

-- The decision writer verifies both exact byte digests before inserting.
-- The decision's foreign key binds it to the receipt and its recovery generation.
UPDATE bazaar_command_receipt_heads h
SET audited_generation = audited.generation
FROM (
    SELECT d.operation_id, max(d.recovery_generation) AS generation
    FROM bazaar_authority_decisions d
    WHERE NOT EXISTS (
        SELECT 1 FROM bazaar_authority_conflicts c WHERE c.operation_id = d.operation_id
    )
    GROUP BY d.operation_id
) audited
WHERE h.operation_id = audited.operation_id;

CREATE INDEX bazaar_command_audited_generation
    ON bazaar_command_receipt_heads(audited_generation);

CREATE FUNCTION bazaar_command_audited_head() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_TABLE_NAME = 'bazaar_authority_conflicts' THEN
        UPDATE bazaar_command_receipt_heads SET audited_generation = 0
        WHERE operation_id = NEW.operation_id AND audited_generation <> 0;
    ELSE
        UPDATE bazaar_command_receipt_heads SET audited_generation = NEW.recovery_generation
        WHERE operation_id = NEW.operation_id AND audited_generation < NEW.recovery_generation
          AND NOT EXISTS (
              SELECT 1 FROM bazaar_authority_conflicts c WHERE c.operation_id = NEW.operation_id
          );
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER bazaar_command_audited_head AFTER INSERT ON bazaar_authority_decisions
    FOR EACH ROW EXECUTE FUNCTION bazaar_command_audited_head();
CREATE TRIGGER bazaar_command_audited_head AFTER INSERT ON bazaar_authority_conflicts
    FOR EACH ROW EXECUTE FUNCTION bazaar_command_audited_head();
