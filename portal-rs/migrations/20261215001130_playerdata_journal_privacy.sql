-- Legacy weekly notes have no reliable last-write time. Pending erasure still
-- applies to those rows. New writes use the database clock under the account lock.
ALTER TABLE pd_weekly_notes ADD COLUMN updated_at timestamptz;
ALTER TABLE pd_weekly_notes ALTER COLUMN updated_at SET DEFAULT clock_timestamp();

ALTER TABLE pd_report_preferences ADD COLUMN consent_revision bigint NOT NULL DEFAULT 1;
ALTER TABLE pd_places_preferences ADD COLUMN consent_revision bigint NOT NULL DEFAULT 1;

-- Commit before invoking SMTP. Any crash or ambiguous SMTP result after this
-- point consumes the handoff for the account/week.
ALTER TABLE pd_report_deliveries ADD COLUMN handoff_started_at timestamptz;
UPDATE pd_report_deliveries d
SET handoff_started_at = clock_timestamp()
FROM outbox o
WHERE o.kind = 'journal.weekly-email.deliver'
  AND o.idempotency_key = d.account_id::text || ':' || d.week_start::text
  AND o.attempts > 0;
