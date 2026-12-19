-- Earlier publication audit records have no form ID and remain valid audit history.
CREATE UNIQUE INDEX world_publish_receipts ON audit_log ((after->>'publication_id'))
    WHERE action = 'world.publish' AND after ? 'publication_id';
