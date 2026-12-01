-- Keep the digest after expiry so reloading the original authorization cannot
-- start a new listener lease. Retention clears the browser URL after expiry.
CREATE TABLE oauth_browser_attempts (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    request_hash bytea NOT NULL UNIQUE CHECK (octet_length(request_hash) = 32),
    target text CHECK (octet_length(target) <= 8192),
    challenge boolean NOT NULL,
    expires_at timestamptz NOT NULL,
    finished_at timestamptz,
    signup_bound boolean NOT NULL DEFAULT false,
    signup_account uuid UNIQUE REFERENCES accounts(id) ON DELETE SET NULL
);

CREATE INDEX oauth_browser_attempts_retention ON oauth_browser_attempts (expires_at, id)
    WHERE target IS NOT NULL;
