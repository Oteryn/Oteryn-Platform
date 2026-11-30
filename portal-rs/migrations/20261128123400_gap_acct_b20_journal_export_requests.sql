-- One rolling limit shared by all journal families and all sessions of the account.
CREATE TABLE journal_export_requests (
    account_id uuid PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    request_id uuid NOT NULL,
    limited_from timestamptz NOT NULL
);
