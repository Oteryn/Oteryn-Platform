-- Serialize with A3, restore and the alarm worker while recovering old rows.
SELECT id FROM character_restore_locks WHERE id = 1 FOR UPDATE;

-- Keep recovered epochs separate from the live candidate. One operation can
-- have several missed epochs and can still be awaiting its current receipt.
CREATE TABLE support_enforcement_recovered_alarm_candidates (
    operation_id uuid NOT NULL,
    result_epoch bigint NOT NULL,
    published_at timestamptz NOT NULL,
    PRIMARY KEY (operation_id, result_epoch),
    FOREIGN KEY (operation_id, result_epoch)
        REFERENCES support_enforcement_reopens (operation_id, new_generation)
);
CREATE INDEX support_enforcement_recovered_alarm_due
    ON support_enforcement_recovered_alarm_candidates (published_at, operation_id, result_epoch);

WITH replacement_epochs AS (
    SELECT reopen.operation_id, reopen.new_generation AS result_epoch, notice.received_at AS opened_at,
           lead(notice.received_at) OVER (
               PARTITION BY reopen.operation_id ORDER BY reopen.new_generation
           ) AS next_opened_at
    FROM support_enforcement_reopens reopen
    JOIN support_enforcement_restore_events event USING (new_generation)
    JOIN character_restore_notices notice USING (restore_event_id)
), alarm_times AS (
    -- Legacy alarms have no epoch. Their UUID is assigned after the worker
    -- takes the restore lock, whereas created_at can be sampled before it.
    SELECT target, array_agg(greatest(created_at, uuid_extract_timestamp(id))) AS raised_at
    FROM audit_log
    WHERE action = 'support.enforcement_result_overdue' AND actor IS NULL
    GROUP BY target
)
INSERT INTO support_enforcement_recovered_alarm_candidates (operation_id, result_epoch, published_at)
SELECT epoch.operation_id, epoch.result_epoch, command.created_at
FROM replacement_epochs epoch
JOIN support_enforcement_commands command USING (operation_id)
JOIN alarm_times alarms ON alarms.target = epoch.operation_id::text
CROSS JOIN LATERAL (
    SELECT min(received_at) AS received_at
    FROM support_enforcement_replacement_results receipt
    WHERE receipt.operation_id = epoch.operation_id AND receipt.result_epoch = epoch.result_epoch
) first_receipt
WHERE first_receipt.received_at > command.created_at + interval '5 minutes'
  -- Recover only the epochs suppressed by the original operation-wide check.
  AND EXISTS (SELECT 1 FROM unnest(alarms.raised_at) AS alarm(raised_at) WHERE raised_at < epoch.opened_at)
  AND NOT EXISTS (
      SELECT 1 FROM unnest(alarms.raised_at) AS alarm(raised_at)
      WHERE raised_at >= epoch.opened_at AND (epoch.next_opened_at IS NULL OR raised_at < epoch.next_opened_at)
  )
  AND (epoch.next_opened_at IS NOT NULL OR NOT EXISTS (
      SELECT 1 FROM support_enforcement_result_candidates live WHERE live.operation_id = epoch.operation_id
  ));
