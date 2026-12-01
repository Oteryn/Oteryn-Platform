-- Bound retention scans for both successful and exhausted recurring slots.
-- Keep legacy schedule keys eligible while excluding ordinary outbox jobs.
CREATE INDEX outbox_terminal_effective_slot ON outbox
    (kind, coalesce(schedule_slot::numeric, substring(idempotency_key FROM '^schedule:([0-9]+)$')::numeric))
    WHERE state IN ('done', 'dead') AND (schedule_slot IS NOT NULL OR payload = '{}'::jsonb);
