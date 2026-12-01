-- The original receipt and audit rows are immutable evidence. A restore may
-- leave an operation with both pre-restore evidence and a new decision.
CREATE TABLE plat3_closure_restore_receipts (
    LIKE plat3_closure_receipts INCLUDING DEFAULTS INCLUDING CONSTRAINTS,
    conflicting boolean NOT NULL DEFAULT false,
    PRIMARY KEY (operation_id, receipt_sha256),
    FOREIGN KEY (operation_id) REFERENCES plat3_closure_commands(operation_id)
);
CREATE UNIQUE INDEX plat3_closure_restore_receipts_generation
    ON plat3_closure_restore_receipts(operation_id, recovery_generation) WHERE NOT conflicting;
CREATE TRIGGER plat3_closure_restore_receipt_immutable
    BEFORE UPDATE OR DELETE ON plat3_closure_restore_receipts
    FOR EACH ROW EXECUTE FUNCTION plat3_closure_immutable();

CREATE TABLE plat3_closure_restore_audit_outbox (
    LIKE plat3_closure_audit_outbox INCLUDING DEFAULTS INCLUDING CONSTRAINTS,
    receipt_sha256 bytea NOT NULL,
    PRIMARY KEY (operation_id, receipt_sha256),
    FOREIGN KEY (operation_id, receipt_sha256)
        REFERENCES plat3_closure_restore_receipts(operation_id, receipt_sha256)
);

-- Each acknowledged notice invalidates its own interval. A later restore
-- cannot make a decision lost in an earlier restore current again.
CREATE FUNCTION plat3_closure_receipt_lost(generation numeric) RETURNS boolean
LANGUAGE sql STABLE AS $$
    SELECT EXISTS (
        SELECT 1 FROM character_restore_notices
        WHERE acknowledged_at IS NOT NULL
          AND generation >= (notice_json::jsonb->>'restored_generation')::numeric
          AND generation < new_recovery_generation::numeric
    );
$$;

CREATE VIEW plat3_closure_current_receipts AS
    SELECT operation_id, receipt, signature, receipt_sha256, recovery_generation, received_at
    FROM plat3_closure_receipts
    WHERE NOT plat3_closure_receipt_lost(recovery_generation::numeric)
    UNION ALL
    SELECT operation_id, receipt, signature, receipt_sha256, recovery_generation, received_at
    FROM plat3_closure_restore_receipts
    WHERE NOT conflicting AND NOT plat3_closure_receipt_lost(recovery_generation::numeric);

-- Undo a legacy quarantine only when a single recorded disagreement proves it
-- was between a lost decision and a later retryable refusal. Leave all other
-- receipt and projection quarantines for operator review.
WITH isolated_conflict AS (
    SELECT operation_id
    FROM plat3_closure_receipt_conflicts
    GROUP BY operation_id
    HAVING count(*) = 1
), disputed AS (
    SELECT r.operation_id,
           r.recovery_generation::numeric AS first_generation,
           convert_from(r.receipt,'UTF8')::jsonb AS first_receipt,
           convert_from(c.receipt,'UTF8')::jsonb AS second_receipt
    FROM isolated_conflict i
    JOIN plat3_closure_receipts r USING (operation_id)
    JOIN plat3_closure_receipt_conflicts c USING (operation_id)
), decisions AS (
    SELECT operation_id, first_generation,
           (second_receipt->>'recovery_generation')::numeric AS second_generation,
           first_receipt, second_receipt
    FROM disputed
), reclassified AS (
    UPDATE plat3_closure_work w
    SET invalid=false, receipt_conflict_operation_id=NULL
    FROM decisions d
    JOIN plat3_closure_commands c USING (operation_id)
    WHERE w.invalid AND w.termination_id=c.termination_id AND w.receipt_conflict_operation_id=d.operation_id
      AND (
          (d.first_generation < d.second_generation
           AND plat3_closure_receipt_lost(d.first_generation)
           AND NOT plat3_closure_receipt_lost(d.second_generation)
           AND d.second_receipt->>'outcome'='REJECTED'
           AND d.second_receipt->>'result_code' IN ('CHAR_CMD_INTENT_EXPIRED','CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION'))
          OR
          (d.second_generation < d.first_generation
           AND plat3_closure_receipt_lost(d.second_generation)
           AND NOT plat3_closure_receipt_lost(d.first_generation)
           AND d.first_receipt->>'outcome'='REJECTED'
           AND d.first_receipt->>'result_code' IN ('CHAR_CMD_INTENT_EXPIRED','CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION'))
      )
    RETURNING w.termination_id, d.operation_id, d.first_generation, d.second_generation
)
INSERT INTO audit_log(actor,action,target,before,after,request_id)
SELECT NULL, 'account.closure.restore_quarantine_reclassified', termination_id::text,
       jsonb_build_object('operation_id',operation_id,'receipt_quarantined',true,
                          'first_generation',first_generation,'second_generation',second_generation),
       jsonb_build_object('receipt_quarantined',false), gen_random_uuid()
FROM reclassified;
