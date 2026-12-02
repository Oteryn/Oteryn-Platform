-- Preserve the exact, zero-debit reversal that a verified Stripe win retired.
CREATE TABLE stripe_dispute_reinstatements (
    environment text NOT NULL,
    merchant text NOT NULL,
    event_id text NOT NULL,
    order_id uuid NOT NULL REFERENCES coin_purchase_orders(id),
    reversal_id uuid NOT NULL UNIQUE,
    loss_record jsonb NOT NULL,
    PRIMARY KEY (environment, merchant, event_id),
    FOREIGN KEY (environment, merchant, event_id) REFERENCES stripe_dispute_revisions
);

-- Existing ignored wins are safe to re-evaluate when they match a booked loss.
-- The inbox still tests current capture, order and settlement state on retry.
UPDATE stripe_verified_events e
SET outcome='pending', retry_at=clock_timestamp()
FROM stripe_dispute_revisions won
JOIN stripe_dispute_revisions lost
  ON lost.environment=won.environment AND lost.merchant=won.merchant
 AND lost.dispute_id=won.dispute_id AND lost.order_id=won.order_id
 AND lost.capture_id=won.capture_id AND lost.minor_units=won.minor_units
 AND lost.currency=won.currency AND lost.status='lost' AND lost.provider_time<won.provider_time
JOIN coin_purchase_orders o ON o.id=won.order_id
CROSS JOIN LATERAL (
    SELECT 'stripe:' || encode(sha256(convert_to(format('[%s,%s,%s]',
        to_json(lost.environment), to_json(lost.merchant), to_json(lost.event_id)), 'UTF8')), 'hex') AS event_key
) scoped
WHERE e.environment=won.environment AND e.merchant=won.merchant AND e.event_id=won.event_id
  AND e.outcome='ignored' AND won.status='won' AND o.state='processing' AND o.receipt_id IS NULL
  AND (EXISTS (
      SELECT FROM coin_purchase_reversals r WHERE r.order_id=won.order_id
        AND r.provider='stripe' AND r.provider_event_id=scoped.event_key
        AND r.kind='chargeback' AND r.outcome='fenced' AND r.debited=0
  ) OR EXISTS (
      SELECT FROM coin_capture_reversals r WHERE r.order_id=won.order_id
        AND r.event_id=scoped.event_key AND r.phase='lost' AND r.coins=0 AND r.debited=0
  ));
