-- Operator adjudication identifies the usable receipt without changing either
-- the first authenticated publication or the immutable conflicting bytes.
ALTER TABLE plat3_closure_work
    ADD COLUMN reconciled_operation_id uuid REFERENCES plat3_closure_commands(operation_id),
    ADD COLUMN reconciled_receipt_sha256 bytea,
    ADD CHECK (
        (reconciled_operation_id IS NULL AND reconciled_receipt_sha256 IS NULL)
        OR (reconciled_operation_id IS NOT NULL AND reconciled_receipt_sha256 IS NOT NULL
            AND octet_length(reconciled_receipt_sha256)=32)
    );

CREATE VIEW plat3_closure_current_evidence AS
SELECT w.termination_id,c.operation_id,c.intent,c.intent_sha256,
       CASE WHEN x.operation_id IS NOT NULL THEN x.receipt
            WHEN w.reconciled_operation_id IS NULL OR r.receipt_sha256=w.reconciled_receipt_sha256
                THEN r.receipt END AS receipt,
       CASE WHEN x.operation_id IS NOT NULL THEN NULL ELSE r.signature END AS signature,
       COALESCE(w.reconciled_receipt_sha256,r.receipt_sha256) AS receipt_sha256
FROM plat3_closure_work w
LEFT JOIN plat3_closure_commands c ON c.termination_id=w.termination_id
    AND c.operation_id=COALESCE(w.reconciled_operation_id,
        CASE WHEN w.resolution IS NULL THEN w.close_operation_id ELSE (
            SELECT latest.operation_id FROM plat3_closure_commands latest
            WHERE latest.termination_id=w.termination_id AND latest.command='ResolveAccountClosure'
            ORDER BY latest.source_revision DESC LIMIT 1
        ) END)
LEFT JOIN plat3_closure_receipts r ON r.operation_id=c.operation_id
LEFT JOIN plat3_closure_receipt_conflicts x ON x.operation_id=c.operation_id
    AND x.receipt_sha256=w.reconciled_receipt_sha256 AND x.receipt_sha256<>r.receipt_sha256;

-- Intake and its form use the same generation fence.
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
