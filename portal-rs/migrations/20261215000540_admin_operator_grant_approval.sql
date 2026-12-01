-- A console approval records operator authority alongside the original request version.
ALTER TABLE privileged_role_grants
    ADD COLUMN operator_approved_at timestamptz,
    ADD CHECK (operator_approved_at IS NULL OR (version = 1 AND approved_by IS NULL));
