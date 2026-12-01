-- Fence approvals and retained selections across repeated rollback cycles.
ALTER TABLE world_catalog_publication
    ADD COLUMN rollback_revision bigint NOT NULL DEFAULT 0;

-- Existing paused selections need a fresh review. Older approvals have no
-- revision and cannot distinguish a current rollback from a prior one.
UPDATE world_catalog_publication SET rollback_revision = 1 WHERE rollback_selected;
