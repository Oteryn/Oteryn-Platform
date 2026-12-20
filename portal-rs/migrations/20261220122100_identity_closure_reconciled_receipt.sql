-- Retain the operator's selection separately from the immutable publications.
ALTER TABLE plat3_closure_work
    ADD COLUMN reconciled_operation_id uuid REFERENCES plat3_closure_commands(operation_id),
    ADD COLUMN reconciled_receipt_sha256 bytea,
    ADD CHECK (
        (reconciled_operation_id IS NULL AND reconciled_receipt_sha256 IS NULL)
        OR (reconciled_operation_id IS NOT NULL AND reconciled_receipt_sha256 IS NOT NULL
            AND octet_length(reconciled_receipt_sha256)=32)
    );

CREATE VIEW plat3_closure_archived_receipts AS
SELECT operation_id, receipt, NULL::bytea AS signature, receipt_sha256,
       convert_from(receipt,'UTF8')::jsonb->>'recovery_generation' AS recovery_generation
FROM plat3_closure_receipt_conflicts
UNION ALL
SELECT operation_id, receipt, signature, receipt_sha256, recovery_generation
FROM plat3_closure_restore_receipts WHERE conflicting;

CREATE VIEW plat3_closure_eligible_receipts AS
SELECT operation_id, receipt, signature, receipt_sha256, recovery_generation
FROM plat3_closure_current_receipts
UNION ALL
SELECT operation_id, receipt, signature, receipt_sha256, recovery_generation
FROM plat3_closure_archived_receipts
WHERE NOT plat3_closure_receipt_lost(recovery_generation::numeric);

CREATE VIEW plat3_closure_current_evidence AS
SELECT w.termination_id,c.operation_id,c.intent,c.intent_sha256,
       r.receipt,r.signature,r.receipt_sha256,r.recovery_generation
FROM plat3_closure_work w
LEFT JOIN plat3_closure_commands c ON c.termination_id=w.termination_id
    AND c.operation_id=COALESCE(w.reconciled_operation_id,
        CASE WHEN w.resolution IS NULL THEN w.close_operation_id ELSE (
            SELECT latest.operation_id FROM plat3_closure_commands latest
            WHERE latest.termination_id=w.termination_id AND latest.command='ResolveAccountClosure'
            ORDER BY latest.source_revision DESC LIMIT 1
        ) END)
LEFT JOIN LATERAL (
    SELECT receipt,signature,receipt_sha256,recovery_generation
    FROM plat3_closure_current_receipts
    WHERE w.reconciled_operation_id IS NULL AND operation_id=c.operation_id
    UNION ALL
    SELECT receipt,signature,receipt_sha256,recovery_generation
    FROM plat3_closure_eligible_receipts
    WHERE operation_id=c.operation_id AND receipt_sha256=w.reconciled_receipt_sha256
    LIMIT 1
) r ON true;

CREATE VIEW plat3_closure_restoration_pending AS
SELECT w.termination_id,w.account_id
FROM plat3_closure_work w
JOIN plat3_closure_lifecycle l USING(account_id)
LEFT JOIN plat3_closure_current_evidence r USING(termination_id)
LEFT JOIN plat3_closure_snapshots s USING(account_id)
WHERE w.resolution='CANCEL' AND w.close_operation_id IS NOT NULL
  AND w.generation=l.generation-1
  AND (w.invalid OR coalesce(s.invalid,false) OR r.receipt IS NULL
       OR (convert_from(r.receipt,'UTF8')::jsonb->>'outcome'='REJECTED'
           AND convert_from(r.receipt,'UTF8')::jsonb->>'result_code' IN
               ('CHAR_CMD_INTENT_EXPIRED','CHAR_CMD_ACCOUNT_CLOSE_STALE_GENERATION')));
