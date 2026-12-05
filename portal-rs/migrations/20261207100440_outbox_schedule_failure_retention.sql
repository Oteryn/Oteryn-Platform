-- Seek past recent failures while pruning old slots in bounded batches.
CREATE INDEX outbox_prunable_effective_slot ON outbox (
    kind,
    (CASE WHEN state = 'dead' THEN updated_at ELSE '-infinity'::timestamptz END),
    coalesce(schedule_slot::numeric, substring(idempotency_key FROM '^schedule:([0-9]+)$')::numeric)
)
WHERE state IN ('done', 'dead') AND (schedule_slot IS NOT NULL OR payload = '{}'::jsonb);
