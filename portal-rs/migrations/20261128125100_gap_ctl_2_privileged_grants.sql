CREATE TABLE privileged_role_grants (
    id uuid PRIMARY KEY,
    target uuid NOT NULL,
    role uuid NOT NULL REFERENCES roles(id) ON DELETE CASCADE,
    requester uuid NOT NULL CHECK (requester <> target),
    role_key text NOT NULL,
    permissions text[] NOT NULL,
    version integer NOT NULL DEFAULT 1,
    approved_by uuid CHECK (approved_by <> requester AND approved_by <> target),
    expires_at timestamptz NOT NULL DEFAULT (clock_timestamp() + interval '24 hours'),
    CHECK ((version = 1 AND approved_by IS NULL) OR (version = 2 AND approved_by IS NOT NULL))
);
CREATE INDEX privileged_role_grants_role_target_idx ON privileged_role_grants (role, target);
CREATE INDEX privileged_role_grants_pending_idx ON privileged_role_grants (id) WHERE approved_by IS NULL;
