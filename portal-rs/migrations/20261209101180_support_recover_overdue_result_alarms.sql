-- Serialize recovery with A3, restore and the overdue worker. All three
-- acquire this fence before reading or changing the receipt epoch or alarm.
LOCK TABLE character_restore_locks IN EXCLUSIVE MODE;

-- Use the first arrival in each journal sequence, including superseded
-- epochs. Neither receipt revision nor Game's recovery generation orders
-- arrivals or identifies the Platform epoch of an original receipt.
WITH first_receipts AS (
    SELECT operation_id, 0::bigint AS result_epoch, min(received_at) AS received_at
    FROM support_enforcement_results
    GROUP BY operation_id
    UNION ALL
    SELECT operation_id, result_epoch, min(received_at) AS received_at
    FROM support_enforcement_replacement_results
    GROUP BY operation_id, result_epoch
), alarms AS (
    INSERT INTO audit_log (action, target, before, after, request_id, created_at)
    SELECT 'support.enforcement_result_overdue', r.operation_id::text, 'null'::jsonb,
           jsonb_build_object('published_at', c.created_at, 'result_epoch', r.result_epoch),
           r.operation_id, r.received_at
    FROM first_receipts r
    JOIN support_enforcement_commands c USING (operation_id)
    WHERE c.created_at <= r.received_at - interval '5 minutes'
      AND NOT EXISTS (
          SELECT FROM audit_log a
          WHERE a.action = 'support.enforcement_result_overdue'
            AND a.target = r.operation_id::text
            AND coalesce(a.after->>'result_epoch', '0') = r.result_epoch::text
      )
    RETURNING id
)
SELECT pg_notify('oteryn_operator_alerts', id::text) FROM alarms;
