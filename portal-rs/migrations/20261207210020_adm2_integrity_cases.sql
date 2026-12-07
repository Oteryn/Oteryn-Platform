-- Extend the installed RBAC vocabulary without granting either permission.
DO $$
DECLARE previous_check text;
BEGIN
    SELECT pg_get_expr(conbin, conrelid) INTO STRICT previous_check
    FROM pg_constraint
    WHERE conrelid = 'role_permissions'::regclass
      AND conname = 'role_permissions_permission_check';
    IF strpos(previous_check, quote_literal('admin.integrity.manage')) = 0
        OR strpos(previous_check, quote_literal('admin.integrity.sensitive')) = 0 THEN
        ALTER TABLE role_permissions DROP CONSTRAINT role_permissions_permission_check;
        EXECUTE format(
            'ALTER TABLE role_permissions ADD CONSTRAINT role_permissions_permission_check
             CHECK ((%s) OR permission IN (%L, %L))',
            previous_check, 'admin.integrity.manage', 'admin.integrity.sensitive'
        );
    END IF;
END $$;

CREATE TABLE IF NOT EXISTS admin_integrity_cases (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    subject text NOT NULL,
    summary text NOT NULL CHECK (length(btrim(summary)) BETWEEN 1 AND 2000),
    assignee uuid,
    outcome text CHECK (length(btrim(outcome)) BETWEEN 1 AND 2000),
    opened_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    closed_at timestamptz,
    CHECK ((closed_at IS NULL) = (outcome IS NULL))
);
CREATE INDEX IF NOT EXISTS admin_integrity_case_subject ON admin_integrity_cases(subject, opened_at DESC);
CREATE INDEX IF NOT EXISTS admin_integrity_case_assignee ON admin_integrity_cases(assignee, opened_at DESC);

CREATE TABLE IF NOT EXISTS admin_integrity_case_entries (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    case_id uuid NOT NULL REFERENCES admin_integrity_cases(id),
    actor uuid NOT NULL,
    kind text NOT NULL CHECK (kind IN ('note', 'character', 'account', 'world', 'receipt', 'analytics')),
    value text NOT NULL CHECK (length(btrim(value)) BETWEEN 1 AND 2000),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX IF NOT EXISTS admin_integrity_case_entry_history ON admin_integrity_case_entries(case_id, id);

CREATE TABLE IF NOT EXISTS admin_integrity_watchlist (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    subject text NOT NULL,
    reason text NOT NULL CHECK (length(btrim(reason)) BETWEEN 1 AND 2000),
    started_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    expires_at timestamptz NOT NULL,
    ended_at timestamptz,
    ended_reason text CHECK (length(btrim(ended_reason)) BETWEEN 1 AND 2000),
    renewed_from uuid UNIQUE REFERENCES admin_integrity_watchlist(id),
    CHECK (expires_at > started_at AND expires_at <= started_at + interval '2160 hours'),
    CHECK ((ended_at IS NULL) = (ended_reason IS NULL))
);
CREATE INDEX IF NOT EXISTS admin_integrity_watch_subject
    ON admin_integrity_watchlist(subject, expires_at) WHERE ended_at IS NULL;

-- Disabling the integrity routes retains cases, entries, watch history, grants
-- and mutation receipts. SQLx tracks this migration by version.
CREATE TABLE IF NOT EXISTS admin_integrity_mutation_receipts (
    actor uuid NOT NULL,
    submission uuid NOT NULL,
    fingerprint bytea NOT NULL CHECK (octet_length(fingerprint) = 32),
    location text NOT NULL,
    PRIMARY KEY (actor, submission)
);
