ALTER TABLE atlas_private_markers ADD COLUMN operation_id uuid;
CREATE UNIQUE INDEX atlas_private_markers_operation
    ON atlas_private_markers (account_id, operation_id) WHERE operation_id IS NOT NULL;

ALTER TABLE atlas_map_reports ADD COLUMN operation_id uuid;
CREATE UNIQUE INDEX atlas_map_reports_operation
    ON atlas_map_reports (account_id, operation_id) WHERE operation_id IS NOT NULL;
