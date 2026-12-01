-- Only a consecutive prefix of explicit SMTP rejections certifies non-delivery.
-- Existing attempts have no such evidence and start at zero.
ALTER TABLE outbox
    ADD COLUMN mail_reset_rejected_attempts integer NOT NULL DEFAULT 0,
    ADD CHECK (mail_reset_rejected_attempts BETWEEN 0 AND attempts);
