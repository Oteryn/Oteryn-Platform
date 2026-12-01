-- Pending ingress events bind the original signed body until a retry can resolve them.
ALTER TABLE payment_provider_webhook_events
    DROP CONSTRAINT payment_provider_webhook_events_outcome_check,
    ADD CHECK (outcome IN ('applied', 'ignored', 'unknown_order', 'rejected',
                          'illegal_transition', 'pending'));

-- Only active waits fence funding. Retain the event IDs when closing the fence.
CREATE TABLE bazaar_closed_reversal_waits (
    order_id uuid NOT NULL REFERENCES coin_purchase_reversals(order_id),
    provider_event_id text NOT NULL,
    created_at timestamptz NOT NULL,
    PRIMARY KEY (order_id, provider_event_id)
);

WITH closed AS (
    DELETE FROM bazaar_reversal_waits w USING coin_purchase_reversals r
    WHERE w.order_id=r.order_id
    RETURNING w.order_id,w.provider_event_id,w.created_at
)
INSERT INTO bazaar_closed_reversal_waits(order_id, provider_event_id, created_at)
SELECT order_id, provider_event_id, created_at FROM closed;
