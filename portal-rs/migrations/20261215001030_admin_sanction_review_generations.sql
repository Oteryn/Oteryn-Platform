ALTER TABLE admin_sanction_reviews
    ADD COLUMN lift_generation integer NOT NULL DEFAULT 0 CHECK (lift_generation >= 0);

-- Keep the existing unique proposal slot and store expired generations in full.
CREATE TABLE admin_sanction_expired_apply_reviews (
    id uuid PRIMARY KEY,
    target_id uuid NOT NULL REFERENCES admin_sanction_review_targets(id),
    report_id uuid NOT NULL REFERENCES player_reports(id),
    kind text NOT NULL CHECK (kind IN ('ban', 'mute', 'jail')),
    reason text NOT NULL CHECK (reason IN ('conduct', 'harassment', 'cheating', 'other')),
    expires_at timestamptz,
    requested_by uuid NOT NULL REFERENCES accounts(id),
    created_at timestamptz NOT NULL,
    archived_at timestamptz NOT NULL,
    CHECK (expires_at IS NOT NULL OR kind = 'ban')
);

CREATE INDEX admin_sanction_expired_apply_target_recent
    ON admin_sanction_expired_apply_reviews (target_id, id DESC);

CREATE INDEX admin_sanction_expired_apply_actor_recent
    ON admin_sanction_expired_apply_reviews (requested_by, created_at DESC);

CREATE VIEW admin_sanction_review_history AS
    SELECT r.*, false AS archived FROM admin_sanction_reviews r
    UNION ALL
    SELECT id, target_id, report_id, kind, reason, expires_at, requested_by, created_at,
           NULL::uuid, NULL::timestamptz, NULL::uuid, NULL::timestamptz, NULL::text,
           NULL::uuid, NULL::timestamptz, 0, true
    FROM admin_sanction_expired_apply_reviews;

-- A reopened lift review retains the prior request and its original audit revision.
CREATE TABLE admin_sanction_expired_lift_reviews (
    review_id uuid NOT NULL REFERENCES admin_sanction_reviews(id),
    revision bigint NOT NULL CHECK (revision >= 3),
    requested_by uuid NOT NULL REFERENCES accounts(id),
    requested_at timestamptz NOT NULL,
    reason text NOT NULL CHECK (reason IN ('appeal', 'correction', 'review')),
    PRIMARY KEY (review_id, revision)
);
