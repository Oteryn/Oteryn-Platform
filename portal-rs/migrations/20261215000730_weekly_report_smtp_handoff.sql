-- A durable SMTP handoff is consumed before making the external call.
ALTER TABLE pd_report_deliveries ADD COLUMN send_started_at timestamptz;

-- An old lease might have reached SMTP. Preserve new, untouched jobs, and
-- suppress all legacy deliveries whose attempt history is ambiguous.
UPDATE pd_report_deliveries d
SET send_started_at = statement_timestamp()
WHERE NOT EXISTS (
    SELECT 1 FROM outbox o
    WHERE o.kind = 'journal.weekly-email.deliver'
      AND o.idempotency_key = d.account_id::text || ':' || d.week_start::text
      AND o.state = 'pending' AND o.attempts = 0 AND o.updated_at = o.created_at
);

-- Retire ambiguous leases in the queue too, including for a predecessor worker.
UPDATE outbox o
SET state = 'dead', leased_until = NULL,
    last_error = 'legacy weekly SMTP handoff unknown', updated_at = statement_timestamp()
FROM pd_report_deliveries d
WHERE d.send_started_at IS NOT NULL
  AND o.kind = 'journal.weekly-email.deliver'
  AND o.idempotency_key = d.account_id::text || ':' || d.week_start::text
  AND o.state IN ('pending', 'running');
