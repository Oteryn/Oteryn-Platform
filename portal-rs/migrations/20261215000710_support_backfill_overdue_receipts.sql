-- Serialize with restore, A3 ingress and the overdue worker. Those paths
-- take the restore fence before locking the command and retiring its candidate.
LOCK TABLE character_restore_locks IN EXCLUSIVE MODE;
LOCK TABLE support_enforcement_commands IN EXCLUSIVE MODE;
LOCK TABLE support_enforcement_results, support_enforcement_replacement_results
    IN SHARE ROW EXCLUSIVE MODE;

-- Before the late-receipt trigger, A3 could retire a candidate without raising
-- its alarm. Include superseded epochs, and use receipt arrival order (not
-- receipt revision or the Game decision clock). Reopens reuse the command's
-- publication timestamp, as do the live worker and receipt trigger.
WITH first_receipts AS (
    SELECT operation_id, 0::bigint AS result_epoch, min(received_at) AS received_at
    FROM support_enforcement_results
    GROUP BY operation_id
    UNION ALL
    SELECT operation_id, result_epoch, min(received_at)
    FROM support_enforcement_replacement_results
    GROUP BY operation_id, result_epoch
), alarms AS (
    -- Record when the alarm was raised so it appears in current audit history.
    INSERT INTO audit_log (action, target, before, after, request_id)
    SELECT 'support.enforcement_result_overdue', c.operation_id::text, 'null'::jsonb,
           jsonb_build_object('published_at', c.created_at, 'result_epoch', r.result_epoch,
                              'received_at', r.received_at),
           c.operation_id
    FROM first_receipts r
    JOIN support_enforcement_commands c USING (operation_id)
    WHERE c.created_at <= r.received_at - interval '5 minutes'
      AND NOT EXISTS (
          SELECT FROM audit_log a
          WHERE a.target = c.operation_id::text
            AND a.action = 'support.enforcement_result_overdue'
            AND coalesce(a.after->>'result_epoch', '0') = r.result_epoch::text
      )
    RETURNING id
)
SELECT pg_notify('oteryn_operator_alerts', id::text) FROM alarms;
