-- Drain the old weekly worker before upgrading: it does not record SMTP handoffs.
-- A constant default sets the logical value of existing rows without rewriting them.
ALTER TABLE pd_report_deliveries
    ADD COLUMN smtp_state text DEFAULT 'uncertain'
    CHECK (smtp_state IN ('uncertain', 'sent'));
ALTER TABLE pd_report_deliveries ALTER COLUMN smtp_state DROP DEFAULT;

-- Only an old pending job that has never been claimed is safe to send.
UPDATE pd_report_deliveries d SET smtp_state=NULL
FROM outbox j
WHERE j.kind='journal.weekly-email.deliver'
  AND j.idempotency_key=d.account_id::text || ':' || d.week_start::text
  AND j.state='pending' AND j.attempts=0;
