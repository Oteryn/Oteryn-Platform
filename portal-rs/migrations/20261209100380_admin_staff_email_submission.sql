-- Older proposals and owner-initiated changes have no staff submission.
ALTER TABLE account_email_changes
    ADD COLUMN staff_submission_id uuid,
    ADD COLUMN staff_submission_actor uuid,
    ADD CONSTRAINT account_email_changes_staff_submission_check CHECK (
        (staff_submission_id IS NULL AND staff_submission_actor IS NULL)
        OR (staff_submission_id IS NOT NULL AND staff_submission_actor IS NOT NULL
            AND initiated_by_staff AND kind = 'primary')
    );

CREATE UNIQUE INDEX account_email_changes_staff_submission
    ON account_email_changes (staff_submission_id) WHERE staff_submission_id IS NOT NULL;
