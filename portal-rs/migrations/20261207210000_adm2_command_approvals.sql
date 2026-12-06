CREATE TABLE IF NOT EXISTS admin_control_command_intents (
    id uuid PRIMARY KEY,
    requester uuid NOT NULL,
    operation text NOT NULL,
    target jsonb NOT NULL,
    params jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    reason jsonb,
    requester_evidence jsonb,
    approved_by uuid,
    dispatched uuid UNIQUE REFERENCES admin_control_requests(request_id),
    CHECK ((reason IS NULL) = (requester_evidence IS NULL)),
    CHECK (approved_by IS NULL OR (approved_by <> requester AND dispatched IS NOT NULL)),
    CHECK (dispatched IS NULL OR (dispatched = id AND reason IS NOT NULL))
);

CREATE INDEX IF NOT EXISTS admin_control_command_intent_operation_key
    ON admin_control_command_intents ((params->>'operation_id'))
    WHERE params ? 'operation_id';
