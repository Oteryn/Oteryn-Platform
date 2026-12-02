-- Capacity refunds are submitted by the delivery worker using verified
-- pre-credit evidence. Staff operations still require a staff actor.
ALTER TABLE commerce_operations ALTER COLUMN actor_id DROP NOT NULL;
ALTER TABLE commerce_operations ADD CONSTRAINT commerce_operations_system_capacity_refund
    CHECK (actor_id IS NOT NULL OR (
        command = '{"kind":"topup_capacity_refund"}'::jsonb AND NOT requires_approval
        AND approved_by IS NULL AND result IS NOT NULL
    ));
