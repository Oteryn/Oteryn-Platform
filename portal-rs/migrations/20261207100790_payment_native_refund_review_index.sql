-- Find all approval generations for an intent without scanning unrelated commerce history.
CREATE INDEX commerce_operations_native_refund_review ON commerce_operations (target_id, id)
    WHERE command->>'kind' IN ('refund','refund_coins');
