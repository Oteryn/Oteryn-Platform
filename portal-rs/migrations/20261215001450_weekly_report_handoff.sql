-- A confirmed SMTP handoff survives outbox acknowledgement failures.
-- Existing reservations remain valid. Legacy completed jobs stay fenced by the outbox.
ALTER TABLE pd_report_deliveries ADD COLUMN handed_off_at timestamptz;
