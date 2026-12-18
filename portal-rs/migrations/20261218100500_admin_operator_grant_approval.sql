-- A console approval of the initial role-manager grant records operator
-- authority alongside the original, unreviewed request version.
ALTER TABLE privileged_role_grants
    ADD COLUMN operator_approved_at timestamptz,
    ADD CONSTRAINT privileged_operator_approval CHECK (
        operator_approved_at IS NULL
        OR (version = 1 AND approved_by IS NULL AND declined_by IS NULL AND NOT revocation)
    );
