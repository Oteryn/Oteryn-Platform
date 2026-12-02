-- Earlier attempts may already have handed the message to SMTP.
-- Keep live claims intact and let the outbox retire them if their lease expires.
UPDATE outbox
SET max_attempts = 1,
    state = CASE WHEN state = 'pending' AND attempts > 0 THEN 'dead' ELSE state END,
    last_error = CASE WHEN state = 'pending' AND attempts > 0
                      THEN 'previous weekly SMTP attempt may have delivered'
                      ELSE last_error END,
    updated_at = clock_timestamp()
WHERE kind = 'journal.weekly-email.deliver'
  AND state IN ('pending', 'running');
