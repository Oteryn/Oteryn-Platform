CREATE INDEX coin_purchase_orders_checkout_review
    ON coin_purchase_orders (created_at DESC, id DESC) WHERE review_required;
CREATE INDEX stripe_checkout_review_evidence
    ON audit_log (target, created_at DESC, id DESC)
    WHERE action='stripe.payment_review' AND actor IS NULL;
CREATE INDEX commerce_operations_checkout_review
    ON commerce_operations (target_id, updated_at DESC, id DESC)
    WHERE command->>'kind'='reconcile' AND result->>'resolution_code'='checkout_evidence_reviewed';
