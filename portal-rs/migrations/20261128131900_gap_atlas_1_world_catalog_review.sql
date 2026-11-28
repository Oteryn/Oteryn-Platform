-- Review metadata is keyed to exact verified bytes and can outlive an intake
-- cache rebuild. Review reads join it to the matching persisted candidate.
CREATE TABLE world_catalog_review_coverage (
    snapshot_id text NOT NULL CHECK (snapshot_id ~ '^sha256:[0-9a-f]{64}$'),
    artifact_sha256 text NOT NULL CHECK (artifact_sha256 ~ '^[0-9a-f]{64}$'),
    coverage jsonb NOT NULL,
    PRIMARY KEY (snapshot_id, artifact_sha256)
);

-- The append-only staff audit entry doubles as the durable approval receipt.
CREATE INDEX world_catalog_authorizations ON audit_log (target, id DESC)
    WHERE action = 'world.catalog.authorized' AND actor IS NOT NULL;
