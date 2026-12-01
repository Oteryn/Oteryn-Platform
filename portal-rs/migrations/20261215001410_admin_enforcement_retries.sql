-- A kick and its receipt commit together. Keep receipts independently of account
-- lifecycle so an old submission can never become a fresh action.
CREATE TABLE admin_player_kick_receipts (
    id uuid PRIMARY KEY CHECK (uuid_extract_version(id) IS NOT DISTINCT FROM 7),
    actor_id uuid NOT NULL,
    target_id uuid NOT NULL,
    reason_digest bytea NOT NULL CHECK (octet_length(reason_digest) = 32),
    generation bigint NOT NULL CHECK (generation > 0)
);

-- Preserve old proposals for staff history and keep one current review per case.
ALTER TABLE admin_sanction_reviews
    ADD COLUMN superseded_at timestamptz,
    ADD COLUMN lift_retries bigint NOT NULL DEFAULT 0 CHECK (lift_retries >= 0),
    ADD CHECK (superseded_at IS NULL OR apply_approved_by IS NULL),
    ADD CHECK (lift_retries = 0 OR lift_requested_by IS NOT NULL);

CREATE UNIQUE INDEX admin_sanction_reviews_current_case
    ON admin_sanction_reviews (target_id, report_id, kind) WHERE superseded_at IS NULL;
ALTER TABLE admin_sanction_reviews
    DROP CONSTRAINT admin_sanction_reviews_target_id_report_id_kind_key;
