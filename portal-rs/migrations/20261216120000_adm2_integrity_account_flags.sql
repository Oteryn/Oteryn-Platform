-- Durable account flags written by active integrity rules (owner decision 2026-12-16:
-- a rule only marks the account). Nothing in login, sessions, store, wallet or game
-- access reads this table. account_id has no foreign key so account deletion keeps
-- working; the subject format matches the watchlist and case records.
CREATE TABLE IF NOT EXISTS admin_integrity_account_flags (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    account_id uuid NOT NULL,
    rule_id uuid NOT NULL,
    version integer NOT NULL,
    window_start timestamptz NOT NULL,
    evaluation_id uuid NOT NULL REFERENCES admin_integrity_evaluations(id),
    flagged_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    cleared_at timestamptz,
    cleared_by uuid,
    cleared_reason text CHECK (length(btrim(cleared_reason)) BETWEEN 1 AND 2000),
    UNIQUE (rule_id, version, account_id, window_start),
    FOREIGN KEY (rule_id, version) REFERENCES admin_integrity_rule_versions(rule_id, version),
    CHECK ((cleared_at IS NULL) = (cleared_by IS NULL)
        AND (cleared_at IS NULL) = (cleared_reason IS NULL))
);
CREATE INDEX IF NOT EXISTS admin_integrity_account_flags_account
    ON admin_integrity_account_flags (account_id, id DESC);
CREATE INDEX IF NOT EXISTS admin_integrity_account_flags_evaluation
    ON admin_integrity_account_flags (evaluation_id);
