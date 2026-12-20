-- Serialize the historical alarm repair with receipt admission and the worker.
SELECT id FROM character_restore_locks WHERE id = 1 FOR UPDATE;

-- Finish historical windows reconstructed by the receipt-window upgrade.
-- Leave resultless windows for the overdue worker.
WITH first_receipts AS (
    SELECT operation_id, 0::bigint AS result_epoch, min(received_at) AS received_at
    FROM support_enforcement_results GROUP BY operation_id
    UNION ALL
    SELECT operation_id, result_epoch, min(received_at)
    FROM support_enforcement_replacement_results GROUP BY operation_id, result_epoch
), claimed AS (
    DELETE FROM support_enforcement_result_candidates c
    USING first_receipts r
    WHERE c.operation_id = r.operation_id AND c.result_epoch = r.result_epoch
      AND r.received_at >= c.published_at + interval '5 minutes'
    RETURNING c.operation_id, c.published_at, c.result_epoch, r.received_at
), alarms AS (
    INSERT INTO audit_log (action, target, before, after, request_id)
    SELECT 'support.enforcement_result_overdue', operation_id::text, 'null'::jsonb,
           jsonb_build_object('published_at', published_at, 'result_epoch', result_epoch,
                              'received_at', received_at),
           operation_id
    FROM claimed
    RETURNING id
)
SELECT pg_notify('oteryn_operator_alerts', id::text) FROM alarms;
