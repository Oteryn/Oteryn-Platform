CREATE TABLE IF NOT EXISTS admin_control_scheduled_commands (
    intent_id uuid PRIMARY KEY REFERENCES admin_control_command_intents(id),
    due_at timestamptz NOT NULL,
    next_check_at timestamptz NOT NULL,
    preview_id uuid UNIQUE REFERENCES admin_control_requests(request_id),
    recheck_id uuid UNIQUE REFERENCES admin_control_requests(request_id),
    approval jsonb,
    approval_expires_at timestamptz,
    state text NOT NULL DEFAULT 'pending' CHECK (state IN
        ('pending', 'scheduled', 'executed', 'cancelled', 'needs-reconfirmation')),
    issue text,
    CHECK (state NOT IN ('scheduled', 'executed') OR (approval IS NOT NULL AND approval_expires_at IS NOT NULL)),
    CHECK (state <> 'needs-reconfirmation' OR issue IS NOT NULL)
);

CREATE INDEX IF NOT EXISTS admin_control_scheduled_due
    ON admin_control_scheduled_commands (next_check_at, intent_id)
    WHERE state = 'scheduled';
