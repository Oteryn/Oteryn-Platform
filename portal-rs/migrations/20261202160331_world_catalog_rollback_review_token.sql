-- Bind a review to a particular rollback, even if the same pair is selected again.
ALTER TABLE world_catalog_publication ADD COLUMN rollback_token uuid;

UPDATE world_catalog_publication
SET rollback_token = uuidv7()
WHERE singleton AND rollback_selected AND snapshot_id IS NOT NULL;
