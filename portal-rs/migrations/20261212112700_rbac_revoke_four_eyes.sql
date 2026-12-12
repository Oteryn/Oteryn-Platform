ALTER TABLE privileged_role_grants
    ADD COLUMN revocation boolean NOT NULL DEFAULT false,
    ADD COLUMN declined_by uuid,
    ADD COLUMN assignment_created_at timestamptz,
    ADD CONSTRAINT privileged_revocation_assignment CHECK (
        NOT revocation OR assignment_created_at IS NOT NULL
    ),
    ADD CONSTRAINT privileged_revocation_decline CHECK (
        declined_by IS NULL OR (revocation AND approved_by IS NULL
            AND declined_by <> requester AND declined_by <> target)
    );
