-- Account-scoped lookups for the active and recent party posting limits.
CREATE INDEX pd_party_posts_account_active ON pd_party_posts (account_id, expires_at)
    WHERE status = 'active';
CREATE INDEX pd_party_posts_account_recent ON pd_party_posts (account_id, created_at);

-- Both league retention queries compare whole Unix seconds.
CREATE INDEX league_audit_retention_seconds ON league_audit ((occurred_at_unix_ms / 1000));
