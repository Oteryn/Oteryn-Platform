-- Bind publication approvals to the exact rollback selection, including round trips.
ALTER TABLE world_catalog_publication ADD COLUMN rollback_generation bigint NOT NULL DEFAULT 0;

-- Existing operator selections require fresh review. Keep pre-rollback receipts
-- valid for installations that have never selected a rollback.
UPDATE world_catalog_publication SET rollback_generation=1 WHERE rollback_selected;
