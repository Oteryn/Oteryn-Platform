ALTER TABLE admin_sanction_reviews
    ADD COLUMN superseded_at timestamptz,
    ADD COLUMN previous_review_id uuid UNIQUE REFERENCES admin_sanction_reviews(id),
    ADD COLUMN revision integer NOT NULL DEFAULT 1 CHECK (revision > 0),
    ADD CHECK (superseded_at IS NULL OR apply_approved_by IS NULL);

UPDATE admin_sanction_reviews SET revision = CASE
    WHEN lift_approved_by IS NOT NULL THEN 4
    WHEN lift_requested_by IS NOT NULL THEN 3
    WHEN apply_approved_by IS NOT NULL THEN 2
    ELSE 1
END;

ALTER TABLE admin_sanction_reviews
    DROP CONSTRAINT admin_sanction_reviews_target_id_report_id_kind_key;

CREATE UNIQUE INDEX admin_sanction_reviews_current_scope
    ON admin_sanction_reviews(target_id, report_id, kind)
    WHERE superseded_at IS NULL;

CREATE TABLE admin_sanction_review_expired_lifts (
    review_id uuid NOT NULL REFERENCES admin_sanction_reviews(id),
    revision integer NOT NULL CHECK (revision >= 3),
    requested_by uuid NOT NULL REFERENCES accounts(id),
    requested_at timestamptz NOT NULL,
    reason text NOT NULL CHECK (reason IN ('appeal', 'correction', 'review')),
    PRIMARY KEY (review_id, revision)
);
