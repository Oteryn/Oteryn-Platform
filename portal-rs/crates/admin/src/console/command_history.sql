WITH history AS (
    SELECT i.id,i.requester AS actor,i.operation,i.target,
        CASE
            WHEN rejection.actor IS NOT NULL THEN 'refused'
            WHEN q.status='succeeded' AND NOT EXISTS (
                SELECT 1 FROM admin_control_results r
                WHERE r.request_id=q.request_id AND r.status='succeeded'
            ) THEN 'timed-out'
            WHEN q.status='succeeded' AND i.operation='player.message' AND EXISTS (
                SELECT 1 FROM admin_control_results r
                WHERE r.request_id=q.request_id AND r.status='succeeded'
                  AND r.payload #> '{result,delivered}' = 'false'::jsonb
            ) THEN 'not-delivered'
            WHEN q.status='succeeded' THEN 'succeeded'
            WHEN q.status IN ('failed','rejected') THEN 'refused'
            WHEN s.state='needs-reconfirmation' THEN s.state
            WHEN q.status='cancelled' THEN 'cancelled'
            WHEN q.status='expired' AND EXISTS (
                SELECT 1 FROM admin_control_results r
                WHERE r.request_id=q.request_id AND r.status='expired'
            ) THEN 'expired'
            WHEN q.status='expired' OR (q.status IN ('queued','delivered','accepted','in_progress') AND q.expires_at<=clock_timestamp())
                THEN 'timed-out'
            WHEN q.status='queued' THEN 'queued'
            WHEN q.status IN ('delivered','accepted','in_progress') THEN 'sent'
            WHEN s.state IN ('cancelled','needs-reconfirmation','scheduled') THEN s.state
            WHEN i.created_at+interval '15 minutes'<=clock_timestamp()
                OR s.due_at<=clock_timestamp() THEN 'expired'
            ELSE 'pending-approval'
        END AS state
    FROM admin_control_command_intents i
    LEFT JOIN admin_control_requests q ON q.request_id=i.dispatched
    LEFT JOIN admin_control_scheduled_commands s ON s.intent_id=i.id
    LEFT JOIN LATERAL (
        SELECT actor FROM audit_log
        WHERE request_id=i.id AND action='console.command.rejected'
    ) rejection ON true
    WHERE i.reason IS NOT NULL AND i.operation=ANY($2)
        AND (i.requester=$1 OR i.approved_by=$1 OR (s.approval->>'approver')::uuid=$1 OR rejection.actor=$1)
        AND ($3='' OR i.operation=$3)
        AND ($4::uuid IS NULL OR i.requester=$4)
        AND ($5='' OR $5 IN (i.target->>'world_id',i.target->>'node_id',
                            i.target->>'character_id',i.target->>'account_ref'))
        AND ($7::uuid IS NULL OR i.id<$7)
)
SELECT * FROM history WHERE $6='' OR state=$6 ORDER BY id DESC LIMIT 51
