-- What each world's server last declared it runs, from the catalogue publication
-- route (testing and pre-production). The sequence orders declarations per world.
CREATE TABLE world_content_deployments (
    world_id uuid PRIMARY KEY,
    publisher_id text NOT NULL CHECK (length(publisher_id) BETWEEN 1 AND 128),
    snapshot_id text NOT NULL REFERENCES world_catalog_candidates(snapshot_id),
    source_revision text NOT NULL CHECK (source_revision ~ '^[0-9a-f]{40}$'),
    sequence bigint NOT NULL CHECK (sequence > 0),
    declared_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX world_content_deployments_snapshot_idx ON world_content_deployments (snapshot_id);
