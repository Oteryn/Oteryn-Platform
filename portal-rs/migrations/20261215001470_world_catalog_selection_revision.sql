-- Fence review receipts and operator forms across repeated rollback selections.
-- NULL preserves the original cut for ordinary approvals on existing rows.
ALTER TABLE world_catalog_publication ADD COLUMN selection_revision uuid;
