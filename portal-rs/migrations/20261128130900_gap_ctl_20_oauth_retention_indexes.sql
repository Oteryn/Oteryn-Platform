-- Bound expiry-ordered selection of OAuth credentials for worker retention.
CREATE INDEX oauth_codes_expiry ON oauth_authorization_codes(expires_at, code_hash);
CREATE INDEX oauth_families_expiry ON oauth_token_families(expires_at, id);
