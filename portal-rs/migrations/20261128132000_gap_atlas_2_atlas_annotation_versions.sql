-- Existing annotations have no provable publication and keep a NULL version.
ALTER TABLE atlas_private_markers ADD COLUMN world_version_id uuid REFERENCES world_versions(id);
ALTER TABLE atlas_map_reports ADD COLUMN world_version_id uuid REFERENCES world_versions(id);

CREATE INDEX atlas_private_markers_world_version ON atlas_private_markers(world_version_id);
CREATE INDEX atlas_map_reports_world_version ON atlas_map_reports(world_version_id);
