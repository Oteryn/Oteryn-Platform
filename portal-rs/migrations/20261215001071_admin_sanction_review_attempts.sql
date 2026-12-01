-- Keep the original proposal as history when a new apply attempt replaces it.
ALTER TABLE admin_sanction_reviews
    ADD COLUMN apply_attempt bigint NOT NULL DEFAULT 1 CHECK (apply_attempt > 0),
    ADD COLUMN superseded_at timestamptz CHECK (superseded_at IS NULL OR apply_approved_at IS NULL),
    ADD COLUMN lift_attempt bigint NOT NULL DEFAULT 1 CHECK (lift_attempt > 0),
    ADD UNIQUE (target_id, report_id, kind, apply_attempt);

CREATE UNIQUE INDEX admin_sanction_reviews_current_scope
    ON admin_sanction_reviews(target_id, report_id, kind) WHERE superseded_at IS NULL;

ALTER TABLE admin_sanction_reviews DROP CONSTRAINT admin_sanction_reviews_target_id_report_id_kind_key;

-- Preserve each expired lift attempt on its approved apply review.
CREATE TABLE admin_sanction_lift_history (
    review_id uuid NOT NULL REFERENCES admin_sanction_reviews(id),
    attempt bigint NOT NULL CHECK (attempt > 0),
    requested_by uuid NOT NULL REFERENCES accounts(id),
    requested_at timestamptz NOT NULL,
    reason text NOT NULL CHECK (reason IN ('appeal', 'correction', 'review')),
    PRIMARY KEY (review_id, attempt)
);
