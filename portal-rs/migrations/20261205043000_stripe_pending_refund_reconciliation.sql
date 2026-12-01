-- Keep the pending refunds collected by the earlier reconciliation migration.
-- The provider's charge ID is the local capture ID used for readback binding.
ALTER TABLE stripe_reconciliation_pending_refunds RENAME COLUMN charge_id TO capture_id;
