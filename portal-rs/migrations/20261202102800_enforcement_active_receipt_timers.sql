-- Dossiers use the timestamp of the currently active receipt, including replacements.
CREATE OR REPLACE VIEW support_enforcement_current_results AS
SELECT r.operation_id, r.receipt_revision, r.state, r.terminal, r.result, r.result_digest,
       r.recovery_generation, r.received_at
FROM support_enforcement_results r
WHERE r.superseded_by_restore_event_id IS NULL
  AND NOT EXISTS (
      SELECT 1 FROM support_enforcement_reopens reopen WHERE reopen.operation_id = r.operation_id
  )
UNION ALL
SELECT r.operation_id, r.receipt_revision, r.state, r.terminal, r.result, r.result_digest,
       r.recovery_generation, r.received_at
FROM support_enforcement_replacement_results r
WHERE r.result_epoch = (
    SELECT max(reopen.new_generation)
    FROM support_enforcement_reopens reopen
    WHERE reopen.operation_id = r.operation_id
);

CREATE FUNCTION support_arm_enforcement_timer() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT NEW.terminal THEN
        RETURN NEW;
    END IF;
    IF NEW.state = 'REJECTED' THEN
        -- A refusal in a new restore generation can supersede this very
        -- operation's confirmation. It cannot cancel a predecessor's timer.
        UPDATE support_character_enforcement_decisions
        SET reconcile_at_ms = NULL
        WHERE operation_id = NEW.operation_id AND reconcile_at_ms IS NOT NULL;
        RETURN NEW;
    END IF;
    -- Pending and refused successors leave the confirmed predecessor alone.
    -- Late confirmations cannot replace a newer active confirmation.
    UPDATE support_character_enforcement_decisions d
    SET reconcile_at_ms = CASE
            WHEN d.operation_id = NEW.operation_id AND NEW.state IN ('APPLIED', 'REPLACED')
            THEN d.expires_at_ms END,
        expiry_blocked_by = NULL
    FROM support_enforcement_commands c
    WHERE c.operation_id = NEW.operation_id
      AND d.sanction_id = c.sanction_stream_id
      AND d.decision_revision <= c.decision_revision
      AND NOT EXISTS (
          SELECT 1 FROM support_enforcement_commands successor
          JOIN support_enforcement_current_results r ON r.operation_id = successor.operation_id
          WHERE successor.sanction_stream_id = c.sanction_stream_id AND successor.position > c.position
            AND r.terminal AND r.state IN ('APPLIED', 'REPLACED', 'REVOKED', 'EXPIRED')
      );
    RETURN NEW;
END $$;

CREATE TRIGGER support_arm_enforcement_timer AFTER INSERT ON support_enforcement_results
    FOR EACH ROW EXECUTE FUNCTION support_arm_enforcement_timer();
CREATE TRIGGER support_arm_enforcement_timer AFTER INSERT ON support_enforcement_replacement_results
    FOR EACH ROW EXECUTE FUNCTION support_arm_enforcement_timer();

-- Arm existing confirmations, while retaining recorded expiry attempts and blocks.
WITH confirmed AS (
    SELECT DISTINCT ON (c.sanction_stream_id) c.operation_id, c.sanction_stream_id,
           c.decision_revision, c.position, r.state
    FROM support_enforcement_commands c
    JOIN support_enforcement_current_results r ON r.operation_id = c.operation_id
    WHERE r.terminal AND r.state IN ('APPLIED', 'REPLACED', 'REVOKED', 'EXPIRED')
    ORDER BY c.sanction_stream_id, c.position DESC
)
UPDATE support_character_enforcement_decisions d
SET reconcile_at_ms = d.expires_at_ms
FROM confirmed c
WHERE d.operation_id = c.operation_id AND c.state IN ('APPLIED', 'REPLACED')
  AND d.reconcile_at_ms IS NULL AND d.expiry_blocked_by IS NULL
  AND NOT EXISTS (
      SELECT 1 FROM support_enforcement_commands expiry
      WHERE expiry.sanction_stream_id = c.sanction_stream_id AND expiry.position > c.position
        AND expiry.decision_revision = c.decision_revision AND expiry.intent = 'EXPIRE'
  );
