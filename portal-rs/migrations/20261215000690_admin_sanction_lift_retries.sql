-- Existing rows keep their original form revisions (the four workflow stages).
ALTER TABLE admin_sanction_reviews
    ADD COLUMN lift_retry_count bigint NOT NULL DEFAULT 0
        CHECK (lift_retry_count BETWEEN 0 AND 9223372036854775803);

CREATE TABLE admin_sanction_expired_lifts (
    review_id uuid NOT NULL REFERENCES admin_sanction_reviews(id),
    revision bigint NOT NULL CHECK (revision >= 3),
    requested_by uuid NOT NULL REFERENCES accounts(id),
    requested_at timestamptz NOT NULL,
    reason text NOT NULL CHECK (reason IN ('appeal', 'correction', 'review')),
    PRIMARY KEY (review_id, revision)
);
