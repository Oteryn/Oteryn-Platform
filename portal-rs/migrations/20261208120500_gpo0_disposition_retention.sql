ALTER TABLE admin_control_dispositions
    ADD COLUMN acknowledgement bytea CHECK (octet_length(acknowledgement) BETWEEN 1 AND 512);

CREATE INDEX admin_control_disposition_retention_idx
    ON admin_control_dispositions (accepted_at, environment, dispatch_ref)
    WHERE substring(frame FOR 1) <> decode('00','hex');

ALTER TABLE admin_control_bare_receipts
    ADD COLUMN recorded_at timestamptz NOT NULL DEFAULT clock_timestamp();

CREATE INDEX admin_control_bare_receipt_retention_idx
    ON admin_control_bare_receipts (recorded_at, environment, dispatch_ref)
    WHERE substring(receipt FOR 1) <> decode('00','hex');
