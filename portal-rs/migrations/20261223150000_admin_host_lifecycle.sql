-- ADM-03 host lifecycle: staff commands for the game host, the supervisor's
-- signed receipts and the consumed sequence per host. Additive.
CREATE TABLE admin_host_lifecycle_hosts (
    host_id text PRIMARY KEY CHECK (host_id ~ '^[A-Za-z0-9_-]{1,128}$'),
    consumed_seq bigint NOT NULL DEFAULT 0 CHECK (consumed_seq BETWEEN 0 AND 9007199254740991)
);

CREATE TABLE admin_host_lifecycle_commands (
    command_id text PRIMARY KEY CHECK (command_id ~ '^[A-Za-z0-9_-]{1,128}$'),
    host_id text NOT NULL REFERENCES admin_host_lifecycle_hosts,
    node_id text NOT NULL,
    verb text NOT NULL CHECK (verb IN ('status', 'start')),
    reason text NOT NULL CHECK (octet_length(reason) BETWEEN 1 AND 512),
    requester uuid NOT NULL,
    step_up_at bigint,
    state text NOT NULL DEFAULT 'requested'
        CHECK (state IN ('requested', 'pending', 'final', 'expired', 'withdrawn')),
    requested_at bigint NOT NULL,
    seq bigint CHECK (seq BETWEEN 1 AND 9007199254740991),
    envelope text,
    request_digest text CHECK (request_digest ~ '^[0-9a-f]{64}$'),
    expires_at bigint,
    -- Turn order among expired envelopes that share a sequence.
    offered bigint NOT NULL DEFAULT 0,
    CHECK (verb <> 'start' OR step_up_at IS NOT NULL),
    CHECK (state <> 'pending' OR (seq IS NOT NULL AND envelope IS NOT NULL
        AND request_digest IS NOT NULL AND expires_at IS NOT NULL))
);
-- One open command per host.
CREATE UNIQUE INDEX admin_host_lifecycle_open_command_idx
    ON admin_host_lifecycle_commands (host_id) WHERE state IN ('requested', 'pending');
CREATE INDEX admin_host_lifecycle_commands_history_idx
    ON admin_host_lifecycle_commands (host_id, requested_at DESC, command_id DESC);

CREATE TABLE admin_host_lifecycle_receipts (
    command_id text PRIMARY KEY REFERENCES admin_host_lifecycle_commands,
    host_id text NOT NULL REFERENCES admin_host_lifecycle_hosts,
    receipt text NOT NULL CHECK (octet_length(receipt) BETWEEN 1 AND 65536),
    status text NOT NULL CHECK (status IN ('succeeded', 'failed', 'rejected', 'cancelled')),
    state text NOT NULL CHECK (state IN ('stopped', 'running', 'reconciling', 'unknown')),
    error text,
    recorded_at bigint NOT NULL,
    received_at bigint NOT NULL
);
CREATE INDEX admin_host_lifecycle_receipts_latest_idx
    ON admin_host_lifecycle_receipts (host_id, recorded_at DESC, received_at DESC);

-- Extend the existing capability constraint without removing any grant.
DO $$
DECLARE
    current_check text;
BEGIN
    SELECT pg_get_expr(conbin, conrelid)
    INTO STRICT current_check
    FROM pg_constraint
    WHERE conrelid = 'role_permissions'::regclass
        AND conname = 'role_permissions_permission_check';

    ALTER TABLE role_permissions DROP CONSTRAINT role_permissions_permission_check;
    EXECUTE format(
        $check$
        ALTER TABLE role_permissions ADD CONSTRAINT role_permissions_permission_check
        CHECK ((%s) OR permission IN ('admin.host.lifecycle'))
        $check$,
        current_check
    );
END $$;
INSERT INTO role_permissions (role_id, permission)
SELECT id, 'admin.host.lifecycle' FROM roles
WHERE key='platform_admin' AND built_in ON CONFLICT DO NOTHING;
