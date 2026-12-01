-- Keep the worker's recovery scan bounded by expiry history.
CREATE INDEX support_enforcement_expiry_positions ON support_enforcement_commands(position)
    WHERE intent = 'EXPIRE';
