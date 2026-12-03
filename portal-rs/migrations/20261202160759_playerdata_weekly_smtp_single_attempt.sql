-- Earlier attempts may already have handed the message to SMTP.
-- Keep live claims intact and let the outbox retire them if their lease expires.
-- A job with no previous claim can still retry failures before SMTP.
UPDATE outbox
SET max_attempts = 1,
    state = CASE WHEN state = 'pending' THEN 'dead' ELSE state END,
    last_error = CASE WHEN state = 'pending'
                      THEN 'previous weekly SMTP attempt may have delivered'
                      ELSE last_error END,
    updated_at = clock_timestamp()
WHERE kind = 'journal.weekly-email.deliver'
  AND attempts > 0
  AND state IN ('pending', 'running')
  -- Persisted handoff evidence prevents a repeat SMTP call. A running legacy
  -- claim with that fence can be recovered to record the unknown outcome.
  AND NOT (state = 'running' AND EXISTS (
      SELECT FROM pd_report_deliveries d
      WHERE d.handoff_started_at IS NOT NULL
        AND outbox.idempotency_key = d.account_id::text || ':' || d.week_start::text
  ));
