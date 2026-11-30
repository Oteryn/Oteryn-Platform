-- Match the Platform audit browser's descending keyset order.
CREATE INDEX audit_log_created_id_idx ON audit_log (created_at DESC, id DESC);
