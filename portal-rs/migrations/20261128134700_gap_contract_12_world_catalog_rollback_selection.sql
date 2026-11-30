-- A retained operator selection changes the Wiki pointer while the configured
-- source remains at its high-water mark. A cleared pointer leaves refresh free
-- to complete the separately audited authority recovery.
ALTER TABLE world_catalog_publication
    ADD COLUMN rollback_selected boolean NOT NULL DEFAULT false;
